//! 纯聊天跨平台账号绑定、Web 控制台绑定认领与账号查看/解绑核心指令实现。

use nuono_domain::{IdentityRef, Platform};
use nuono_storage::db::{
    ACCOUNT_KIND_REGISTERED, CHAT_BIND_CODE_LEN, CHAT_CONFIRM_CODE_LEN, ChatAccountOverview,
    ChatBindDirection, ChatBindingClaimed, ChatBindingConfirmed, ChatBindingIssued,
    PlatformIdentityView, normalize_chat_code,
};

use super::{CoreCommands, record_outcome};
use crate::core::event_kernel::RuntimeEventContext;
use crate::error::NuonoError;

/// 将存储层错误转换为适合聊天回复的用户可见原因，并对非预期内部错误记录告警日志。
fn reply_storage_error<'a>(action: &'static str, error: &'a NuonoError) -> &'a str {
    match error {
        NuonoError::Validation(msg)
        | NuonoError::Conflict(msg)
        | NuonoError::NotFound(msg)
        | NuonoError::PermissionDenied(msg) => msg.as_str(),
        _ => {
            tracing::warn!(
                target: "core_commands",
                action,
                error_kind = error.kind(),
                error = %error,
                "纯聊天账号指令存储操作失败"
            );
            "服务暂时不可用，请稍后重试"
        }
    }
}

/// 判断绑定参数是否为 Web 控制台签发的 32 位十六进制一次性口令。
pub(crate) fn is_webui_binding_token(arg: &str) -> bool {
    let token = arg.trim();
    token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// 处理 `nuono 绑定` / `nuono bind` 指令：
/// - 无参数：在当前平台发起绑定并签发 8 位绑定码；
/// - `取消` / `cancel`：作废当前发起平台尚未完成的绑定请求；
/// - `确认 <6位码>` / `confirm <6位码>`：发起端二次确认并原子完成绑定/合并；
/// - `<32位十六进制码>`：统一承接 Web 控制台签发的登录绑定/注册验证口令；
/// - `<8位绑定码>`：在另一平台认领绑定码，展示发起端信息与合并预览并下发 6 位确认码。
pub(super) async fn handle_bind(
    commands: &CoreCommands,
    prefix: &str,
    raw_args: &str,
    ctx: &RuntimeEventContext<'_>,
) {
    if ctx.web_chat_account_id.is_some() {
        record_outcome(ctx, "bind", "web_chat_unsupported");
        ctx.send_reply_text(
            "网页端请直接在控制台账号设置中管理平台绑定。".into(),
            "CoreCommands",
        )
        .await;
        return;
    }
    let Some(db) = commands.database() else {
        record_outcome(ctx, "bind", "unavailable");
        ctx.send_reply_text(
            "账号绑定服务当前不可用，请稍后再试。".into(),
            "CoreCommands",
        )
        .await;
        return;
    };
    let Some((event, sender, nickname)) = extract_sender_context(ctx) else {
        record_outcome(ctx, "bind", "missing_identity");
        ctx.send_reply_text(
            "当前事件缺少完整平台用户身份，无法执行绑定操作。".into(),
            "CoreCommands",
        )
        .await;
        return;
    };

    let args = raw_args.trim();
    if args.is_empty() {
        match db.begin_chat_binding(&sender, nickname.as_deref()).await {
            Ok(issued) => {
                record_outcome(ctx, "bind", "started");
                let is_public_chat = !matches!(
                    event.conversation,
                    Some(nuono_domain::ConversationRef::Direct { .. })
                );
                ctx.send_reply_text(
                    render_issued(prefix, &issued, is_public_chat),
                    "CoreCommands",
                )
                .await;
            }
            Err(error) => {
                record_outcome(ctx, "bind", "start_failed");
                ctx.send_reply_text(
                    format!(
                        "发起绑定失败：{}",
                        reply_storage_error("bind.start", &error)
                    ),
                    "CoreCommands",
                )
                .await;
            }
        }
        return;
    }

    if is_cancel_keyword(args) {
        match db.cancel_chat_binding(&sender).await {
            Ok(0) => {
                record_outcome(ctx, "bind", "cancel_empty");
                ctx.send_reply_text("当前平台没有待处理的绑定请求。".into(), "CoreCommands")
                    .await;
            }
            Ok(_) => {
                record_outcome(ctx, "bind", "cancelled");
                ctx.send_reply_text("已作废当前平台待处理的绑定请求。".into(), "CoreCommands")
                    .await;
            }
            Err(error) => {
                record_outcome(ctx, "bind", "cancel_failed");
                ctx.send_reply_text(
                    format!(
                        "取消绑定失败：{}",
                        reply_storage_error("bind.cancel", &error)
                    ),
                    "CoreCommands",
                )
                .await;
            }
        }
        return;
    }

    if let Some(confirm_arg) = strip_confirm_subcommand(args) {
        if confirm_arg.is_empty() {
            record_outcome(ctx, "bind", "confirm_missing_code");
            ctx.send_reply_text(
                format!("请提供另一平台收到的 6 位确认码，例如：{prefix} 绑定 确认 ABCDEF"),
                "CoreCommands",
            )
            .await;
            return;
        }
        match db.confirm_chat_binding(confirm_arg, &sender).await {
            Ok(confirmed) => {
                record_outcome(ctx, "bind", "confirmed");
                ctx.send_reply_text(render_confirmed(prefix, &confirmed), "CoreCommands")
                    .await;
            }
            Err(error) => {
                record_outcome(ctx, "bind", "confirm_failed");
                ctx.send_reply_text(
                    format!(
                        "确认绑定失败：{}",
                        reply_storage_error("bind.confirm", &error)
                    ),
                    "CoreCommands",
                )
                .await;
            }
        }
        return;
    }

    // 统一承接 Web 控制台签发的 32 位十六进制一次性绑定/注册口令。
    if is_webui_binding_token(args) {
        if !(-60..=300).contains(&(chrono::Utc::now() - event.occurred_at).num_seconds()) {
            record_outcome(ctx, "bind", "webui_stale_event");
            return;
        }
        let reply = match db.observe_platform_binding(args, &event.bot, &sender).await {
            Ok(true) => {
                record_outcome(ctx, "bind", "webui_observed");
                "已收到身份验证，请回到发起绑定的控制台核对并确认。"
            }
            Ok(false) => {
                record_outcome(ctx, "bind", "webui_rejected");
                "绑定请求无效、已被领取或平台范围不匹配，请回控制台查看。"
            }
            Err(error) => {
                record_outcome(ctx, "bind", "webui_error");
                tracing::warn!(error_kind = error.kind(), "平台绑定验证失败");
                "绑定暂时不可用，请稍后重试。"
            }
        };
        ctx.send_reply_text(reply.into(), "CoreCommands").await;
        return;
    }

    if normalize_chat_code(args, CHAT_BIND_CODE_LEN).is_some() {
        match db
            .claim_chat_binding(args, &sender, nickname.as_deref())
            .await
        {
            Ok(claimed) => {
                record_outcome(ctx, "bind", "claimed");
                ctx.send_reply_text(render_claimed(prefix, &claimed), "CoreCommands")
                    .await;
            }
            Err(error) => {
                record_outcome(ctx, "bind", "claim_failed");
                ctx.send_reply_text(
                    format!(
                        "认领绑定码失败：{}",
                        reply_storage_error("bind.claim", &error)
                    ),
                    "CoreCommands",
                )
                .await;
            }
        }
        return;
    }

    // 如果用户把 6 位确认码直接贴成了 `nuono 绑定 <6位码>`，给出明确纠正提示。
    if normalize_chat_code(args, CHAT_CONFIRM_CODE_LEN).is_some() {
        record_outcome(ctx, "bind", "hint_confirm");
        ctx.send_reply_text(
            format!(
                "这看起来像是 6 位确认码，请回到原发起平台发送：\n{prefix} 绑定 确认 {}",
                args.trim().to_ascii_uppercase()
            ),
            "CoreCommands",
        )
        .await;
        return;
    }

    record_outcome(ctx, "bind", "usage");
    ctx.send_reply_text(render_bind_usage(prefix), "CoreCommands")
        .await;
}

/// 处理 `nuono 账号` / `nuono account` 指令：
/// - 无参数：展示当前账号类型、已绑定平台身份列表与序号；
/// - `解绑 <序号>` / `unbind <序号>`：安全解绑指定序号的平台身份。
pub(super) async fn handle_account(
    commands: &CoreCommands,
    prefix: &str,
    raw_args: &str,
    ctx: &RuntimeEventContext<'_>,
) {
    if ctx.web_chat_account_id.is_some() {
        record_outcome(ctx, "account", "web_chat_unsupported");
        ctx.send_reply_text(
            "网页端请直接在控制台账号设置中查看与管理平台绑定。".into(),
            "CoreCommands",
        )
        .await;
        return;
    }
    let Some(db) = commands.database() else {
        record_outcome(ctx, "account", "unavailable");
        ctx.send_reply_text("账号服务当前不可用，请稍后再试。".into(), "CoreCommands")
            .await;
        return;
    };
    let Some((_event, sender, nickname)) = extract_sender_context(ctx) else {
        record_outcome(ctx, "account", "missing_identity");
        ctx.send_reply_text(
            "当前事件缺少完整平台用户身份，无法查询账号信息。".into(),
            "CoreCommands",
        )
        .await;
        return;
    };

    let args = raw_args.trim();
    if args.is_empty() {
        match db.chat_account_overview(&sender, nickname.as_deref()).await {
            Ok(overview) => {
                record_outcome(ctx, "account", "overview");
                ctx.send_reply_text(render_overview(prefix, &overview), "CoreCommands")
                    .await;
            }
            Err(error) => {
                record_outcome(ctx, "account", "overview_failed");
                ctx.send_reply_text(
                    format!(
                        "查询账号信息失败：{}",
                        reply_storage_error("account.overview", &error)
                    ),
                    "CoreCommands",
                )
                .await;
            }
        }
        return;
    }

    if let Some(index_arg) = strip_unbind_subcommand(args) {
        let Ok(index) = index_arg.parse::<usize>() else {
            record_outcome(ctx, "account", "unbind_invalid_index");
            ctx.send_reply_text(
                format!(
                    "请指定要解绑的平台序号（正整数），可先发送「{prefix} 账号」查看序号，例如：{prefix} 账号 解绑 2"
                ),
                "CoreCommands",
            )
            .await;
            return;
        };
        match db.chat_unbind_identity(&sender, index).await {
            Ok(result) => {
                record_outcome(ctx, "account", "unbound");
                ctx.send_reply_text(
                    format!(
                        "已解除绑定：{} · {}\n原账号保留其他数据，当前剩余 {} 个已绑定平台。",
                        platform_label(&result.unbound.platform),
                        mask_native_id(&result.unbound.native_user_id),
                        result.remaining_count,
                    ),
                    "CoreCommands",
                )
                .await;
            }
            Err(error) => {
                record_outcome(ctx, "account", "unbind_failed");
                ctx.send_reply_text(
                    format!(
                        "解绑失败：{}",
                        reply_storage_error("account.unbind", &error)
                    ),
                    "CoreCommands",
                )
                .await;
            }
        }
        return;
    }

    record_outcome(ctx, "account", "usage");
    ctx.send_reply_text(
        format!(
            "账号指令用法：\n· {prefix} 账号 — 查看当前账号与已绑定平台列表\n· {prefix} 账号 解绑 <序号> — 解绑指定平台身份\n· {prefix} 绑定 — 发起跨平台账号绑定"
        ),
        "CoreCommands",
    )
    .await;
}

fn extract_sender_context<'a>(
    ctx: &'a RuntimeEventContext<'_>,
) -> Option<(&'a nuono_domain::DomainEvent, IdentityRef, Option<String>)> {
    let event = ctx.domain_event.as_ref()?;
    let message = event.message()?;
    if event.actor.as_ref() != Some(&message.sender) || event.conversation.is_none() {
        return None;
    }
    let nickname = ctx
        .event
        .get("sender")
        .and_then(|sender| {
            sender
                .get("card")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .or_else(|| sender.get("nickname").and_then(serde_json::Value::as_str))
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Some((event, message.sender.clone(), nickname))
}

fn is_cancel_keyword(args: &str) -> bool {
    let trimmed = args.trim();
    trimmed == "取消" || trimmed.eq_ignore_ascii_case("cancel")
}

fn strip_confirm_subcommand(args: &str) -> Option<&str> {
    let trimmed = args.trim();
    if let Some(rest) = trimmed.strip_prefix("确认") {
        return (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest.trim());
    }
    let head = trimmed.get(..7)?;
    if head.eq_ignore_ascii_case("confirm") {
        let rest = &trimmed[7..];
        return (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest.trim());
    }
    None
}

fn strip_unbind_subcommand(args: &str) -> Option<&str> {
    let trimmed = args.trim();
    if let Some(rest) = trimmed.strip_prefix("解绑") {
        return (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest.trim());
    }
    let head = trimmed.get(..6)?;
    if head.eq_ignore_ascii_case("unbind") {
        let rest = &trimmed[6..];
        return (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest.trim());
    }
    None
}

fn render_bind_usage(prefix: &str) -> String {
    format!(
        "绑定指令用法：\n\
         · {prefix} 绑定 — 在当前平台生成一次性绑定码\n\
         · {prefix} 绑定 <绑定码> — 在另一平台认领绑定码（或提交 Web 控制台绑定口令）\n\
         · {prefix} 绑定 确认 <确认码> — 回到原发起平台确认完成绑定\n\
         · {prefix} 绑定 取消 — 取消当前平台待处理的绑定请求"
    )
}

fn render_issued(prefix: &str, issued: &ChatBindingIssued, is_group: bool) -> String {
    let minutes = (issued.expires_in_secs / 60).max(1);
    let mut lines = vec![
        format!(
            "已生成跨平台绑定码（{minutes} 分钟内有效），请复制下方指令发送到你要关联的另一个平台："
        ),
        format!("{prefix} 绑定 {}", issued.bind_code),
    ];
    if is_group {
        lines.push(format!(
            "安全提示：群聊也可放心使用，另一平台提交后仍需由你本人回到本平台确认才会生效；如需作废请发「{prefix} 绑定 取消」。"
        ));
    } else {
        lines.push(format!(
            "另一平台提交后，请按提示回到本平台发送确认指令完成绑定；如需作废请发「{prefix} 绑定 取消」。"
        ));
    }
    lines.join("\n")
}

fn render_claimed(prefix: &str, claimed: &ChatBindingClaimed) -> String {
    let initiator_label = format_identity_summary(
        claimed.initiator_identity.platform(),
        claimed.initiator_identity.value().as_str(),
        claimed.initiator_nickname.as_deref(),
        claimed.initiator_username.as_deref(),
        &claimed.initiator_account_kind,
    );
    let direction_line = match claimed.direction {
        ChatBindDirection::MergeCandidateIntoInitiator => {
            "合并方向：双方均为游客账号，将保留发起方账号并自动合并当前账号的历史数据。"
        }
        ChatBindDirection::MergeShadowIntoInitiatorRegistered => {
            "合并方向：发起方为正式账号，将把当前游客账号的身份与数据并入该正式账号。"
        }
        ChatBindDirection::MergeInitiatorShadowIntoCandidateRegistered => {
            "合并方向：当前为正式账号，将保留当前正式账号并自动合并发起方游客账号的数据。"
        }
    };
    let minutes = (claimed.expires_in_secs / 60).max(1);
    let mut lines = vec![
        "已核验绑定码，即将关联以下账号（尚未生效，需原发起端确认）：".to_owned(),
        format!(
            "· 发起方：{initiator_label}（已绑 {} 个平台）",
            claimed.initiator_identity_count
        ),
        format!("· {direction_line}"),
    ];
    if !claimed.affected_plugins.is_empty() {
        lines.push(format!(
            "· 涉及插件数据迁移：{}",
            claimed.affected_plugins.join("、")
        ));
    }
    lines.push(format!(
        "请确认信息无误后，在 {minutes} 分钟内回到原发起平台发送下方指令完成绑定："
    ));
    lines.push(format!("{prefix} 绑定 确认 {}", claimed.confirm_code));
    lines.join("\n")
}

fn render_confirmed(prefix: &str, confirmed: &ChatBindingConfirmed) -> String {
    let account_label = account_kind_label(
        &confirmed.kept_account_kind,
        confirmed.kept_username.as_deref(),
    );
    let direction_hint = match confirmed.direction {
        ChatBindDirection::MergeCandidateIntoInitiator => "已将对端游客账号合并至本账号",
        ChatBindDirection::MergeShadowIntoInitiatorRegistered => {
            "已将对端游客账号合并至你的正式账号"
        }
        ChatBindDirection::MergeInitiatorShadowIntoCandidateRegistered => {
            "已将当前游客账号合并至对端正式账号"
        }
    };
    format!(
        "跨平台账号绑定完成！\n· 当前生效账号：{account_label}\n· 合并结果：{direction_hint}，当前共绑定 {} 个平台身份\n· 可随时发送「{prefix} 账号」查看全部绑定或解绑",
        confirmed.bound_identities.len()
    )
}

fn render_overview(prefix: &str, overview: &ChatAccountOverview) -> String {
    let account_label = account_kind_label(&overview.account_kind, overview.username.as_deref());
    let mut lines = vec![
        format!("当前账号：{account_label}"),
        format!("已绑定平台（共 {} 个）：", overview.identities.len()),
    ];
    for (idx, item) in overview.identities.iter().enumerate() {
        lines.push(format_identity_row(
            idx + 1,
            item,
            item.id == overview.current_identity_id.to_string(),
        ));
    }
    if overview.has_pending_binding {
        lines.push(format!(
            "提示：当前平台有一个待处理的绑定请求，可发送「{prefix} 绑定 取消」作废。"
        ));
    }
    lines.push(format!(
        "发送「{prefix} 绑定」关联新平台，或「{prefix} 账号 解绑 <序号>」解除绑定。"
    ));
    lines.join("\n")
}

fn format_identity_row(index: usize, item: &PlatformIdentityView, is_current: bool) -> String {
    let current_tag = if is_current { "（当前）" } else { "" };
    format!(
        "{index}. {} · {}{current_tag}",
        platform_label(&item.platform),
        mask_native_id(&item.native_user_id)
    )
}

fn format_identity_summary(
    platform: &Platform,
    native_id: &str,
    nickname: Option<&str>,
    username: Option<&str>,
    account_kind: &str,
) -> String {
    let kind = account_kind_label(account_kind, username);
    let masked = mask_native_id(native_id);
    match nickname {
        Some(name) if !name.is_empty() => {
            format!(
                "{} · {name}（{masked}，{kind}）",
                platform_label(platform.as_str())
            )
        }
        _ => format!("{} · {masked}（{kind}）", platform_label(platform.as_str())),
    }
}

fn account_kind_label(account_kind: &str, username: Option<&str>) -> String {
    if account_kind == ACCOUNT_KIND_REGISTERED {
        match username {
            Some(name) if !name.is_empty() => format!("正式账号（{name}）"),
            _ => "正式账号".to_owned(),
        }
    } else {
        "游客账号（未注册 Web）".to_owned()
    }
}

fn platform_label(platform: &str) -> &str {
    match platform {
        "onebot" => "OneBot (QQ)",
        "qq_official" => "QQ 官方",
        "telegram" => "Telegram",
        "discord" => "Discord",
        "feishu" => "飞书",
        other => other,
    }
}

/// 在聊天输出中对原生平台 ID 做适度脱敏，群聊场景下既便于本人辨认又避免暴露完整原值。
fn mask_native_id(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() >= 8 {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}****{tail}")
    } else if chars.len() >= 5 {
        let head: String = chars[..2].iter().collect();
        let tail: String = chars[chars.len() - 2..].iter().collect();
        format!("{head}***{tail}")
    } else {
        raw.to_owned()
    }
}
