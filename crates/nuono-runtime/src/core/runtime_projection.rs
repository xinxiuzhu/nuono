//! 入站统一事件到运行时消息 JSON（OneBot 结构）的投影转换。
//!
//! 见各函数文档：这是有损投影，平台原生 ID 只在 `raw` 等字段中完整保留。

use crate::core::platform::{MessageType, UnifiedEvent, UnifiedMessage, UnifiedSegment};
use nuono_domain::{NoticeKind, Platform};

/// 顶层身份字段在运行时 JSON 中的投影策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityProjection {
    /// 传统整型 ID 平台（OneBot / Telegram）：顶层身份沿用 `i64` 数字以保持既有插件兼容性。
    Numeric,
    /// 原生字符串 ID 平台（默认策略）：除老的纯整型平台外，所有平台一律保留原生字符串身份。
    NativeString,
}

fn identity_projection(platform: &Platform) -> IdentityProjection {
    match platform {
        Platform::OneBot | Platform::Telegram => IdentityProjection::Numeric,
        _ => IdentityProjection::NativeString,
    }
}

fn raw_non_empty_str<'a>(raw: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    raw.get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn project_self_id(
    parsed_platform: &Platform,
    numeric_self_id: i64,
    raw: &serde_json::Value,
    route: Option<&super::RuntimeBotRoute>,
) -> serde_json::Value {
    if matches!(parsed_platform, Platform::Feishu) {
        let app_id = raw_non_empty_str(raw, "app_id")
            .or_else(|| route.map(|r| r.bot_self_id.as_str()))
            .unwrap_or_default();
        return serde_json::json!(app_id);
    }
    if numeric_self_id == 0
        && identity_projection(parsed_platform) == IdentityProjection::NativeString
        && let Some(bot_self_id) = route
            .map(|r| r.bot_self_id.trim())
            .filter(|id| !id.is_empty())
    {
        return serde_json::json!(bot_self_id);
    }
    serde_json::json!(numeric_self_id)
}

fn resolve_native_user_id(parsed_platform: &Platform, msg: &UnifiedMessage) -> Option<String> {
    let sender_id = || (!msg.sender.user_id.trim().is_empty()).then(|| msg.sender.user_id.clone());
    let numeric_fallback = || (msg.user_id != 0).then(|| msg.user_id.to_string());
    match parsed_platform {
        Platform::Discord => Some(msg.sender.user_id.clone()),
        Platform::QqOfficial => ["openid", "native_user_openid", "author_user_openid"]
            .iter()
            .find_map(|key| raw_non_empty_str(&msg.raw, key).map(str::to_owned))
            .or_else(sender_id)
            .or_else(numeric_fallback),
        Platform::Feishu => raw_non_empty_str(&msg.raw, "open_id")
            .map(str::to_owned)
            .or_else(sender_id)
            .or_else(numeric_fallback),
        _ => sender_id()
            .or_else(|| raw_id(&msg.raw, "user_id"))
            .or_else(numeric_fallback),
    }
}

fn resolve_native_group_id(
    parsed_platform: &Platform,
    msg: &UnifiedMessage,
    raw_chat_id: Option<&str>,
    raw_channel_id: Option<&str>,
) -> Option<String> {
    match parsed_platform {
        Platform::QqOfficial => ["group_openid", "native_group_openid"]
            .iter()
            .find_map(|key| raw_non_empty_str(&msg.raw, key).map(str::to_owned))
            .or_else(|| raw_channel_id.map(str::to_owned)),
        Platform::Discord => raw_channel_id
            .map(str::to_owned)
            .or_else(|| raw_chat_id.map(str::to_owned))
            .or_else(|| raw_id(&msg.raw, "group_id")),
        Platform::Feishu => raw_chat_id
            .map(str::to_owned)
            .or_else(|| raw_channel_id.map(str::to_owned)),
        _ => raw_id(&msg.raw, "group_id")
            .or_else(|| raw_chat_id.map(str::to_owned))
            .or_else(|| raw_channel_id.map(str::to_owned))
            .or_else(|| msg.group_id.filter(|&id| id != 0).map(|id| id.to_string())),
    }
}

/// 将协议无关事件投影为运行时消息处理器使用的统一结构 JSON。
///
/// 仅 OneBot 与 Telegram 这两类传统整型 ID 平台将顶层身份投影为 `i64`，
/// 其余现有及未来接入的平台默认全部保留原生字符串身份。
/// 这是有损投影而非无损序列化，平台完整原始字段始终保留在 `raw` 中。
#[must_use]
pub fn unified_event_to_runtime_json(platform: &str, event: &UnifiedEvent) -> serde_json::Value {
    unified_event_to_runtime_json_with_route(platform, event, None)
}

#[must_use]
pub fn unified_event_to_runtime_json_with_route(
    platform: &str,
    event: &UnifiedEvent,
    route: Option<&super::RuntimeBotRoute>,
) -> serde_json::Value {
    let parsed_platform = Platform::parse(platform);
    let projection = identity_projection(&parsed_platform);
    let is_qq = matches!(parsed_platform, Platform::QqOfficial);
    let mut value = match event {
        UnifiedEvent::Message(msg) => {
            let message_type = match msg.message_type {
                MessageType::Private => "private",
                MessageType::Group => "group",
                MessageType::Channel => "channel",
            };
            let message = unified_segments_to_onebot_json(&msg.segments);
            let raw_channel_id = msg.raw.get("channel_id").and_then(|v| v.as_str());
            let raw_guild_id = msg.raw.get("guild_id").and_then(|v| v.as_str());
            let raw_chat_id = msg
                .raw
                .get("message")
                .and_then(|v| v.get("chat_id"))
                .and_then(|v| v.as_str())
                .or_else(|| msg.raw.get("chat_id").and_then(|v| v.as_str()));
            let native_user_id = (projection == IdentityProjection::NativeString)
                .then(|| resolve_native_user_id(&parsed_platform, msg))
                .flatten();
            let native_group_id = (projection == IdentityProjection::NativeString)
                .then(|| {
                    resolve_native_group_id(&parsed_platform, msg, raw_chat_id, raw_channel_id)
                })
                .flatten();
            let mut value = serde_json::json!({
                "post_type": "message",
                "platform": platform,
                "message_type": message_type,
                "sub_type": msg.sub_type,
                "message_id": msg.message_id,
                "self_id": project_self_id(&parsed_platform, msg.self_id, &msg.raw, route),
                "user_id": match projection {
                    IdentityProjection::NativeString => {
                        serde_json::json!(native_user_id.as_deref().unwrap_or_default())
                    }
                    IdentityProjection::Numeric => serde_json::json!(msg.user_id),
                },
                "time": msg.time,
                "message": message,
                "raw_message": msg.content,
                "sender": {
                    "user_id": msg.sender.user_id,
                    "nickname": msg.sender.nickname,
                    "card": msg.sender.card,
                    "role": msg.sender.role,
                },
                "raw": msg.raw,
            });
            match projection {
                IdentityProjection::NativeString => {
                    if message_type != "private"
                        && let Some(group_id) = native_group_id.as_deref()
                    {
                        value["group_id"] = serde_json::json!(group_id);
                    }
                }
                IdentityProjection::Numeric => {
                    if let Some(group_id) = msg.group_id {
                        value["group_id"] = serde_json::json!(group_id);
                    }
                }
            }
            if let Some(channel_id) = raw_channel_id {
                value["channel_id"] = serde_json::json!(channel_id);
            }
            if let Some(chat_id) = raw_chat_id {
                value["chat_id"] = serde_json::json!(chat_id);
            }
            if let Some(guild_id) = raw_guild_id {
                value["guild_id"] = serde_json::json!(guild_id);
            }

            let raw_object = msg.raw.as_object();
            for key in [
                "openid",
                "group_openid",
                "event_id",
                "qq_target_type",
                // 网页对话的请求键需要真实网页会话 ID，避免不同会话复用从 -1 开始的消息序号而碰撞。
                "web_chat_session_id",
            ] {
                if let Some(native_value) = raw_object.and_then(|raw| raw.get(key)) {
                    value[key] = native_value.clone();
                }
            }
            if is_qq {
                if let Some(user_id) = native_user_id.as_deref() {
                    value["openid"] = serde_json::json!(user_id);
                }
                if let Some(group_id) = native_group_id.as_deref() {
                    value["group_openid"] = serde_json::json!(group_id);
                }
                value["qq_target_type"] = serde_json::json!(if message_type == "group" {
                    "group"
                } else {
                    "c2c"
                });
            }
            let mut reply_context = serde_json::Map::new();
            for key in [
                "platform",
                "message_type",
                "message_id",
                "user_id",
                "group_id",
                "channel_id",
                "guild_id",
                "chat_id",
                "openid",
                "group_openid",
                "event_id",
                "qq_target_type",
            ] {
                if let Some(context_value) = value.get(key) {
                    reply_context.insert(key.to_string(), context_value.clone());
                }
            }
            value["reply_context"] = serde_json::Value::Object(reply_context);
            value
        }
        UnifiedEvent::Notice(notice) if notice.notice_type == "interaction" => {
            let mut value = notice.raw.clone();
            if !value.is_object() {
                value = serde_json::json!({});
            }
            value["post_type"] = serde_json::json!("interaction");
            value["platform"] = serde_json::json!(platform);
            value["self_id"] =
                project_self_id(&parsed_platform, notice.self_id, &notice.raw, route);
            value
        }
        UnifiedEvent::Notice(notice) => {
            let mut value = serde_json::json!({
                "post_type": "notice",
                "platform": platform,
                "self_id": project_self_id(&parsed_platform, notice.self_id, &notice.raw, route),
                "notice_type": if notice.notice_type.is_empty() {
                    notice.kind.as_str()
                } else {
                    notice.notice_type.as_str()
                },
                "notice_kind": notice.kind,
                "sub_type": notice.sub_type,
                "time": notice.time,
                "raw": notice.raw,
            });
            if let Some(actor_id) = notice.actor_id.as_deref() {
                value["operator_id"] = project_notice_id(projection, actor_id);
            }
            if let Some(target_id) = notice.target_id.as_deref() {
                value["target_id"] = project_notice_id(projection, target_id);
            }
            let is_group_or_channel = notice.group_id.is_some() || notice.channel_id.is_some();
            let raw_user_id = raw_id(&notice.raw, "user_id");
            let projected_user_id = match &notice.kind {
                // 群/频道成员变动及群内机器人进退事件中，actor 是审批/踢人的管理员，target 才是当事成员或机器人。
                NoticeKind::MemberJoined | NoticeKind::MemberLeft => notice
                    .target_id
                    .as_deref()
                    .or(raw_user_id.as_deref())
                    .or(notice.actor_id.as_deref()),
                NoticeKind::BotJoined | NoticeKind::BotLeft if is_group_or_channel => notice
                    .target_id
                    .as_deref()
                    .or(raw_user_id.as_deref())
                    .or(notice.actor_id.as_deref()),
                // 戳一戳与私聊好友变动以触发方（actor）作为顶层 user_id。
                NoticeKind::Poke | NoticeKind::BotJoined | NoticeKind::BotLeft => notice
                    .actor_id
                    .as_deref()
                    .or(raw_user_id.as_deref())
                    .or(notice.target_id.as_deref()),
                // 长尾自定义通知（如 group_recall）优先透传原始 raw["user_id"]，避免被 operator_id 覆盖。
                _ => raw_user_id
                    .as_deref()
                    .or(notice.actor_id.as_deref())
                    .or(notice.target_id.as_deref()),
            };
            if let Some(user_id) = projected_user_id {
                value["user_id"] = project_notice_id(projection, user_id);
            }
            if let Some(group_id) = notice.group_id.as_deref() {
                value["group_id"] = project_notice_id(projection, group_id);
                if is_qq {
                    value["group_openid"] = serde_json::json!(group_id);
                }
            }
            if let Some(channel_id) = notice.channel_id.as_deref() {
                value["channel_id"] = serde_json::json!(channel_id);
            }
            if let Some(guild_id) = notice.guild_id.as_deref() {
                value["guild_id"] = serde_json::json!(guild_id);
            }
            if let Some(event_id) = notice.raw.get("event_id") {
                value["event_id"] = event_id.clone();
            }
            if is_qq && let Some(actor_id) = notice.actor_id.as_deref() {
                value["openid"] = serde_json::json!(actor_id);
            }
            value
        }
        UnifiedEvent::Request(request) => serde_json::json!({
            "post_type": "request",
            "platform": platform,
            "self_id": request.self_id,
            "request_type": request.request_type,
            "sub_type": request.sub_type,
            "raw": request.raw,
        }),
        UnifiedEvent::Meta(meta) => serde_json::json!({
            "post_type": "meta_event",
            "platform": platform,
            "self_id": meta.self_id,
            "meta_event_type": meta.meta_event_type,
            "sub_type": meta.sub_type,
            "raw": meta.raw,
        }),
    };
    inject_runtime_route(&mut value, route);
    value
}

pub fn inject_runtime_route(event: &mut serde_json::Value, route: Option<&super::RuntimeBotRoute>) {
    let Some(route) = route else {
        return;
    };
    event["platform"] = serde_json::json!(route.platform);
    event["route"] = serde_json::json!(route);
    if let Some(reply_context) = event
        .get_mut("reply_context")
        .and_then(serde_json::Value::as_object_mut)
    {
        reply_context.insert("platform".to_string(), serde_json::json!(route.platform));
        reply_context.insert("route".to_string(), serde_json::json!(route));
    }
}

/// 与 `UnifiedEvent::Message` 保持一致：仅 OneBot / Telegram 将无损整数 ID 投影为 `i64`，
/// 确保既有插件的 `Event::user_id()` / `Event::group_id()` 与 `*_id_str()` 同时生效；
/// 其余所有原生字符串平台（以及带前导零或超范围的 ID）一律保留字符串。
fn project_notice_id(projection: IdentityProjection, id: &str) -> serde_json::Value {
    if projection == IdentityProjection::Numeric
        && let Ok(num) = id.parse::<i64>()
        && num.to_string() == id
    {
        return serde_json::json!(num);
    }
    serde_json::json!(id)
}

fn raw_id(raw: &serde_json::Value, key: &str) -> Option<String> {
    match raw.get(key) {
        Some(serde_json::Value::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty() && trimmed != "0").then(|| trimmed.to_owned())
        }
        Some(serde_json::Value::Number(num)) => {
            let text = num.to_string();
            (text != "0").then_some(text)
        }
        _ => None,
    }
}

/// 将统一消息段编码为运行时消费的 OneBot 消息段 JSON。
///
/// `Custom` 只透传类型名和 JSON 数据，平台特有实体、富文本范围、附件元数据等不会
/// 被重建；需要这些信息的消费者应读取事件的 `raw`。
fn unified_segments_to_onebot_json(segments: &[UnifiedSegment]) -> serde_json::Value {
    nuono_app::platform::outbound::compatibility_segments(segments)
}

#[cfg(test)]
mod tests {
    use super::inject_runtime_route;
    use crate::core::RuntimeBotRoute;
    use crate::core::platform::{MessageType, SenderInfo, UnifiedEvent, UnifiedMessage};
    use serde_json::json;

    #[test]
    fn discord_native_projection_preserves_large_snowflakes() {
        let user_id = "4358232439484032348234234";
        let channel_id = "9358232439484032348234234";
        let guild_id = "7358232439484032348234234";
        let event = UnifiedEvent::Message(UnifiedMessage {
            message_id: "message-1".to_string(),
            self_id: 42,
            user_id: 0,
            group_id: None,
            content: "/ping".to_string(),
            message_type: MessageType::Group,
            sub_type: String::new(),
            sender: SenderInfo {
                user_id: user_id.to_string(),
                nickname: Some("tester".to_string()),
                card: None,
                role: None,
            },
            time: 0,
            raw: json!({
                "user": {"id": user_id},
                "channel_id": channel_id,
                "guild_id": guild_id,
            }),
            segments: vec![],
        });

        let projected = super::unified_event_to_runtime_json("discord", &event);
        assert_eq!(projected["user_id"], user_id);
        assert_eq!(projected["group_id"], channel_id);
        assert_eq!(projected["channel_id"], channel_id);
        assert_eq!(projected["guild_id"], guild_id);
        assert_eq!(projected["reply_context"]["user_id"], user_id);
    }

    #[test]
    fn web_chat_session_id_survives_unified_projection() {
        let session_id = "30a47a90-04ef-42ce-9f69-fe25412f7447";
        let event = UnifiedEvent::Message(UnifiedMessage {
            message_id: "-1".to_string(),
            self_id: 0,
            user_id: 0,
            group_id: None,
            content: "你好".to_string(),
            message_type: MessageType::Private,
            sub_type: "friend".to_string(),
            sender: SenderInfo {
                user_id: "0".to_string(),
                nickname: Some("tester".to_string()),
                card: None,
                role: None,
            },
            time: 0,
            raw: json!({"web_chat_session_id": session_id}),
            segments: vec![],
        });

        let projected = super::unified_event_to_runtime_json("onebot", &event);
        assert_eq!(projected["web_chat_session_id"], session_id);
    }

    #[test]
    fn route_metadata_preserves_exact_strings() {
        let route = RuntimeBotRoute::new("qq_official", "instance:primary", "app:not-numeric");
        let mut event = json!({
            "platform": "legacy",
            "reply_context": {"platform": "legacy"}
        });
        inject_runtime_route(&mut event, Some(&route));

        assert_eq!(event["platform"], "qq_official");
        assert_eq!(event["route"]["instance_id"], "instance:primary");
        assert_eq!(event["route"]["bot_self_id"], "app:not-numeric");
        assert_eq!(
            event["reply_context"]["route"]["bot_self_id"],
            "app:not-numeric"
        );
    }

    #[test]
    fn notice_projection_uses_event_specific_user_id_and_platform_id_types() {
        use crate::core::platform::UnifiedNotice;
        use crate::plugin::Event as PluginEvent;
        use nuono_domain::NoticeKind;

        // 1. 群成员进群：actor 是审批管理员，target 才是进群成员；OneBot 顶层 ID 与消息一致投影为 i64。
        let member_join = UnifiedEvent::Notice(
            UnifiedNotice::new(
                10000,
                NoticeKind::MemberJoined,
                "group_increase",
                "approve",
                json!({
                    "post_type": "notice",
                    "notice_type": "group_increase",
                    "sub_type": "approve",
                    "group_id": 30001,
                    "operator_id": 20001,
                    "user_id": 20002,
                }),
            )
            .with_actor(Some("20001".into()))
            .with_target(Some("20002".into()))
            .with_group(Some("30001".into())),
        );
        let projected = super::unified_event_to_runtime_json("onebot", &member_join);
        assert_eq!(projected["user_id"], json!(20002));
        assert_eq!(projected["operator_id"], json!(20001));
        assert_eq!(projected["target_id"], json!(20002));
        assert_eq!(projected["group_id"], json!(30001));
        let sdk_event = PluginEvent::new(&projected);
        assert_eq!(sdk_event.user_id(), 20002);
        assert_eq!(sdk_event.user_id_str().as_deref(), Some("20002"));
        assert_eq!(sdk_event.group_id(), Some(30001));
        assert_eq!(sdk_event.group_id_str().as_deref(), Some("30001"));

        // 2. 群内 Bot 退群（QQ 官方）：优先用 target_id，且原生字符串平台保持字符串类型。
        let qq_bot_left = UnifiedEvent::Notice(
            UnifiedNotice::new(
                0,
                NoticeKind::BotLeft,
                "group_del_robot",
                "",
                json!({
                    "group_openid": "GROUP_OPENID",
                    "op_member_openid": "ADMIN_OPENID",
                }),
            )
            .with_actor(Some("ADMIN_OPENID".into()))
            .with_target(Some("102000001".into()))
            .with_group(Some("GROUP_OPENID".into())),
        );
        let projected = super::unified_event_to_runtime_json("qq_official", &qq_bot_left);
        assert_eq!(projected["user_id"], json!("102000001"));
        assert_eq!(projected["operator_id"], json!("ADMIN_OPENID"));
        assert_eq!(projected["target_id"], json!("102000001"));
        assert_eq!(projected["group_id"], json!("GROUP_OPENID"));
        assert_eq!(projected["group_openid"], json!("GROUP_OPENID"));
        assert_eq!(projected["openid"], json!("ADMIN_OPENID"));

        // 3. 私聊好友添加：无 group_id，优先用 actor_id（好友）。
        let friend_add = UnifiedEvent::Notice(
            UnifiedNotice::new(
                10000,
                NoticeKind::BotJoined,
                "friend_add",
                "",
                json!({
                    "post_type": "notice",
                    "notice_type": "friend_add",
                    "user_id": 20009,
                }),
            )
            .with_actor(Some("20009".into()))
            .with_target(Some("10000".into())),
        );
        let projected = super::unified_event_to_runtime_json("onebot", &friend_add);
        assert_eq!(projected["user_id"], json!(20009));
        assert_eq!(projected["target_id"], json!(10000));

        // 4. 戳一戳：优先用 actor_id（戳人者），target_id 保持被戳者。
        let poke = UnifiedEvent::Notice(
            UnifiedNotice::new(
                10000,
                NoticeKind::Poke,
                "notify",
                "poke",
                json!({
                    "post_type": "notice",
                    "notice_type": "notify",
                    "sub_type": "poke",
                    "group_id": 30001,
                    "user_id": 20001,
                    "target_id": 10000,
                }),
            )
            .with_actor(Some("20001".into()))
            .with_target(Some("10000".into()))
            .with_group(Some("30001".into())),
        );
        let projected = super::unified_event_to_runtime_json("onebot", &poke);
        assert_eq!(projected["user_id"], json!(20001));
        assert_eq!(projected["target_id"], json!(10000));
        assert_eq!(projected["group_id"], json!(30001));

        // 5. Custom（如 group_recall）：优先透传 raw["user_id"]（原消息作者），不被 operator_id 覆盖。
        let recall_raw = json!({
            "post_type": "notice",
            "notice_type": "group_recall",
            "group_id": 30001,
            "operator_id": 20001,
            "user_id": 20002,
            "message_id": 999,
        });
        let recall = UnifiedEvent::Notice(
            UnifiedNotice::custom(10000, "group_recall", "", recall_raw)
                .with_actor(Some("20001".into()))
                .with_group(Some("30001".into())),
        );
        let projected = super::unified_event_to_runtime_json("onebot", &recall);
        assert_eq!(projected["user_id"], json!(20002));
        assert_eq!(projected["operator_id"], json!(20001));
        assert_eq!(projected["group_id"], json!(30001));
    }

    #[test]
    fn reply_snapshot_projects_text_sender_and_images_into_runtime_message() {
        use crate::core::platform::UnifiedSegment;

        let event = UnifiedEvent::Message(UnifiedMessage {
            message_id: "msg-1".to_string(),
            self_id: 0,
            user_id: 0,
            group_id: None,
            content: "看看这个".to_string(),
            message_type: MessageType::Group,
            sub_type: "group_at_message_create".to_string(),
            sender: SenderInfo {
                user_id: "member-1".to_string(),
                nickname: None,
                card: None,
                role: None,
            },
            time: 1700000000,
            raw: json!({
                "group_openid": "group-open-1",
                "native_user_openid": "member-1",
            }),
            segments: vec![
                UnifiedSegment::Reply {
                    message_id: "REFIDX_QUOTED==".to_string(),
                    text: Some("原消息内容".to_string()),
                    sender_id: Some("member-0".to_string()),
                    images: vec!["https://cdn.example/quoted.jpg".to_string()],
                },
                UnifiedSegment::Text {
                    text: "看看这个".to_string(),
                },
            ],
        });

        let projected = super::unified_event_to_runtime_json("qq_official", &event);
        assert_eq!(
            projected["message"][0],
            json!({
                "type": "reply",
                "data": {
                    "id": "REFIDX_QUOTED==",
                    "text": "原消息内容",
                    "sender_id": "member-0",
                    "images": ["https://cdn.example/quoted.jpg"],
                }
            })
        );
    }

    #[test]
    fn custom_platforms_default_to_native_string_identities_without_whitelist() {
        use crate::core::platform::UnifiedNotice;
        use nuono_domain::NoticeKind;

        // 1. Milky 等新接入平台：即便是数字 QQ 号，默认也保留原生字符串身份；群 ID 可从 msg.group_id 无损回退。
        let milky_msg = UnifiedEvent::Message(UnifiedMessage {
            message_id: "group:90001:42".to_string(),
            self_id: 10001,
            user_id: 20001,
            group_id: Some(90001),
            content: "hello milky".to_string(),
            message_type: MessageType::Group,
            sub_type: "group".to_string(),
            sender: SenderInfo {
                user_id: "20001".to_string(),
                nickname: Some("测试员".to_string()),
                card: None,
                role: None,
            },
            time: 1700000000,
            raw: json!({
                "message_scene": "group",
                "peer_id": 90001,
                "message_seq": 42,
            }),
            segments: vec![],
        });
        let milky_route = RuntimeBotRoute::new("milky", "milky-main", "10001");
        let projected = super::unified_event_to_runtime_json_with_route(
            "milky",
            &milky_msg,
            Some(&milky_route),
        );
        assert_eq!(projected["self_id"], json!(10001));
        assert_eq!(projected["user_id"], json!("20001"));
        assert_eq!(projected["group_id"], json!("90001"));
        assert_eq!(projected["message_id"], json!("group:90001:42"));
        assert_eq!(projected["reply_context"]["user_id"], json!("20001"));
        assert_eq!(projected["reply_context"]["group_id"], json!("90001"));

        // 2. Slack / Satori 等非数字身份平台：无需修改白名单即可保留字符串 self_id / user_id / group_id。
        let slack_msg = UnifiedEvent::Message(UnifiedMessage {
            message_id: "1700000000.000100".to_string(),
            self_id: 0,
            user_id: 0,
            group_id: None,
            content: "ping".to_string(),
            message_type: MessageType::Channel,
            sub_type: "channel".to_string(),
            sender: SenderInfo {
                user_id: "U0123456".to_string(),
                nickname: None,
                card: None,
                role: None,
            },
            time: 1700000000,
            raw: json!({
                "channel_id": "C0987654",
                "guild_id": "T000001",
            }),
            segments: vec![],
        });
        let slack_route = RuntimeBotRoute::new("slack", "workspace-a", "B012345");
        let projected = super::unified_event_to_runtime_json_with_route(
            "slack",
            &slack_msg,
            Some(&slack_route),
        );
        assert_eq!(projected["self_id"], json!("B012345"));
        assert_eq!(projected["user_id"], json!("U0123456"));
        assert_eq!(projected["group_id"], json!("C0987654"));
        assert_eq!(projected["channel_id"], json!("C0987654"));
        assert_eq!(projected["guild_id"], json!("T000001"));

        // 3. 新平台通知事件同样保留字符串身份，不强转数字。
        let milky_notice = UnifiedEvent::Notice(
            UnifiedNotice::new(
                10001,
                NoticeKind::MemberJoined,
                "group_member_increase",
                "",
                json!({"peer_id": 90001}),
            )
            .with_actor(Some("20000".into()))
            .with_target(Some("20001".into()))
            .with_group(Some("90001".into())),
        );
        let projected = super::unified_event_to_runtime_json("milky", &milky_notice);
        assert_eq!(projected["operator_id"], json!("20000"));
        assert_eq!(projected["target_id"], json!("20001"));
        assert_eq!(projected["user_id"], json!("20001"));
        assert_eq!(projected["group_id"], json!("90001"));

        // 4. Telegram 仍保留传统整型 ID 投影，避免破坏现有整型契约。
        let tg_msg = UnifiedEvent::Message(UnifiedMessage {
            message_id: "1".to_string(),
            self_id: 42,
            user_id: 7,
            group_id: Some(-1001234567890),
            content: "/start".to_string(),
            message_type: MessageType::Group,
            sub_type: String::new(),
            sender: SenderInfo {
                user_id: "7".to_string(),
                nickname: None,
                card: None,
                role: None,
            },
            time: 1,
            raw: json!({}),
            segments: vec![],
        });
        let projected = super::unified_event_to_runtime_json("telegram", &tg_msg);
        assert_eq!(projected["user_id"], json!(7));
        assert_eq!(projected["group_id"], json!(-1001234567890_i64));
    }
}
