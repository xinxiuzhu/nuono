use super::*;
use crate::core::event_kernel::RuntimeActionSink;
use crate::error::Result;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

#[test]
fn large_frames_are_never_parsed_and_keep_the_message_shape() {
    let file = format!("base64://{}", "A".repeat(OUTBOUND_PARSE_LIMIT * 2));
    let frame = json!({
        "action": "send_msg",
        "echo": "outbound-video-request",
        "params": {
            "group_id": "100001",
            "message": [{"type": "video", "data": {"file": file}}]
        }
    })
    .to_string();
    assert!(frame.len() > OUTBOUND_PARSE_LIMIT);
    assert!(
        outbound_action_from_ws_message(&TransportFrame::Text(frame.clone())).is_none(),
        "oversized frames must not build a JSON tree"
    );

    let summary = oversized_outbound_summary("onebot", &frame, 400).unwrap();
    assert_eq!(summary.scene, "group");
    assert_eq!(summary.conversation_id, "100001");
    assert_eq!(summary.line, "[发送][onebot] 群(100001) => [视频]");
    assert_eq!(
        summary.request_id.as_deref(),
        Some("outbound-video-request")
    );
    assert_eq!(summary.platform, "onebot");
}

#[test]
fn large_frame_summaries_cover_text_and_private_targets() {
    let text = "长文本".repeat(OUTBOUND_PARSE_LIMIT);
    let frame = json!({
        "action": "send_private_msg",
        "params": {"user_id": 42, "message": [{"type": "text", "data": {"text": text}}]}
    })
    .to_string();
    let summary = oversized_outbound_summary("onebot", &frame, 20).unwrap();
    assert_eq!(summary.scene, "private");
    assert_eq!(summary.conversation_id, "42");
    assert!(!summary.line.contains("长文本"));
    assert!(summary.line.contains(PRIVATE_CONTENT));
}

#[test]
fn large_frames_for_non_message_actions_produce_no_summary() {
    let frame =
        json!({"action":"get_group_list","params":{"pad":"A".repeat(OUTBOUND_PARSE_LIMIT)}})
            .to_string();
    assert!(oversized_outbound_summary("onebot", &frame, 400).is_none());
}

struct RecordingSink {
    calls: Arc<AtomicUsize>,
    fail: bool,
}

#[async_trait]
impl RuntimeActionSink for RecordingSink {
    async fn send_action(&self, _action: Value) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(crate::error::NuonoError::MessageSend(
                "expected failure".to_string(),
            ));
        }
        Ok(())
    }

    async fn call_action(&self, _action: Value) -> Result<Value> {
        unreachable!("delivery boundary test uses send_action")
    }
}

struct MessageFlowCounter(Arc<AtomicUsize>);

impl<S> Layer<S> for MessageFlowCounter
where
    S: tracing::Subscriber,
{
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() == "message_flow" {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn logging_action_transport_reports_success_and_failure_without_retry() {
    let root = std::env::temp_dir().join(format!("nuono-message-log-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let config = Arc::new(ConfigManager::for_test(
        crate::config::NuonoConfig::default(),
        root.join("runtime.json"),
    ));
    let log_count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(MessageFlowCounter(log_count.clone()));
    let _guard = tracing::subscriber::set_default(subscriber);
    let route = crate::core::RuntimeBotRoute::new("telegram", "tg-1", "42");
    let bot = crate::core::runtime_transport::route_identity(&route).unwrap();
    let target = crate::domain::DeliveryTarget::conversation(
        crate::domain::ConversationRef::group(
            crate::domain::IdentityRef::new(
                crate::domain::Platform::Telegram,
                crate::domain::IdentityKind::Group,
                crate::domain::IdentityScheme::Numeric,
                "-100",
                None::<String>,
            )
            .unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    let action = TransportAction::new(
        bot,
        crate::domain::OutboundAction::SendMessage {
            target,
            segments: vec![crate::domain::MessageSegment::text("hello")],
            reply_to: None,
        },
    );

    let success_calls = Arc::new(AtomicUsize::new(0));
    let success_inner = Arc::new(
        crate::core::runtime_transport::SinkTransport::new(
            &route,
            0,
            Arc::new(RecordingSink {
                calls: success_calls.clone(),
                fail: false,
            }),
        )
        .unwrap(),
    );
    let success = LoggingActionTransport::new(success_inner, config.clone());
    success.notify(action.clone()).await.unwrap();
    assert_eq!(success_calls.load(Ordering::SeqCst), 1);
    assert_eq!(log_count.load(Ordering::SeqCst), 1);

    let failure_calls = Arc::new(AtomicUsize::new(0));
    let failure_inner = Arc::new(
        crate::core::runtime_transport::SinkTransport::new(
            &route,
            0,
            Arc::new(RecordingSink {
                calls: failure_calls.clone(),
                fail: true,
            }),
        )
        .unwrap(),
    );
    let failure = LoggingActionTransport::new(failure_inner, config);
    assert!(failure.notify(action).await.is_err());
    assert_eq!(failure_calls.load(Ordering::SeqCst), 1);
    assert_eq!(log_count.load(Ordering::SeqCst), 2);

    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[test]
fn safe_preview_preserves_adjacent_chinese_characters() {
    assert_eq!(
        safe_content_preview("ww卡片 参数错误", 400),
        "ww卡片 参数错误"
    );
}

#[test]
fn group_receive_is_single_line_and_prefers_card() {
    let event = json!({
        "post_type": "message",
        "platform": "onebot",
        "message_type": "group",
        "self_id": 42,
        "group_id": 100,
        "user_id": 7,
        "message_id": 9,
        "sender": {"user_id": 7, "card": "群名片", "nickname": "昵称"},
        "message": [{"type": "text", "data": {"text": "第一行\n第二行"}}]
    });

    let summary = inbound_summary(&event, 400).unwrap();
    assert_eq!(
        summary.line,
        "[接收][onebot] 群(100) <= 群名片(7): 第一行\\n第二行"
    );
    assert!(!summary.line.contains('\n'));
}

#[test]
fn string_identities_are_preserved() {
    let event = json!({
        "post_type": "message",
        "platform": "discord",
        "message_type": "channel",
        "self_id": "bot-open-id",
        "channel_id": "18446744073709551615",
        "user_id": "user-open-id",
        "sender": {"user_id": "user-open-id"},
        "raw_message": "hello"
    });

    let summary = inbound_summary(&event, 400).unwrap();
    assert_eq!(summary.conversation_id, "18446744073709551615");
    assert!(summary.line.contains("user-open-id"));
}

#[test]
fn private_scene_prefers_real_conversation_identity() {
    let event = json!({
        "post_type": "message",
        "platform": "discord",
        "message_type": "private",
        "channel_id": "dm-channel",
        "user_id": "author",
        "sender": {"user_id": "author"},
        "raw_message": "hello"
    });

    let summary = inbound_summary(&event, 400).unwrap();
    assert_eq!(summary.conversation_id, "dm-channel");
    assert_eq!(
        summary.line,
        "[接收][discord] 私聊(dm-channel) <= author: [私人消息正文已隐藏]"
    );
}

#[test]
fn media_resources_and_unknown_data_are_not_logged() {
    let event = json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 42,
        "self_id": 42,
        "user_id": 7,
        "sender": {"user_id": 7},
        "message": [
            {"type": "image", "data": {"file": "base64://secret", "url": "https://example.test/?token=secret"}},
            {"type": "file", "data": {"file": "/Users/private/report.pdf", "name": "report.pdf"}},
            {"type": "mystery", "data": {"token": "secret"}},
            {"type": "https://malicious.test", "data": {"token": "secret"}},
            {"type": "file", "data": {"name": "https://malicious.test/report.pdf"}}
        ]
    });

    let summary = inbound_summary(&event, 400).unwrap();
    assert!(
        summary
            .line
            .contains("[图片][文件:report.pdf][消息段:mystery][未知消息段][文件]")
    );
    for secret in ["base64", "https://", "/Users", "token", "secret"] {
        assert!(!summary.line.contains(secret));
    }
}

#[test]
fn outgoing_classifier_ignores_non_message_actions() {
    assert!(outbound_summary("onebot", &json!({"action": "delete_msg"}), 400).is_none());
    assert!(outbound_summary("onebot", &json!({"action": "get_group_list"}), 400).is_none());
}

#[test]
fn outgoing_group_message_includes_target_and_safe_segments() {
    let action = json!({
        "action": "send_group_msg",
        "params": {
            "group_id": 100,
            "message": [
                {"type": "text", "data": {"text": "结果"}},
                {"type": "at", "data": {"qq": "all"}},
                {"type": "image", "data": {"file": "https://secret.test/image.png"}}
            ]
        }
    });

    let summary = outbound_summary("onebot", &action, 400).unwrap();
    assert_eq!(
        summary.line,
        "[发送][onebot] 群(100) => 结果@全体成员[图片]"
    );
    assert!(!summary.line.contains("https://"));
}

#[test]
fn native_outbound_actions_only_preview_confirmed_group_content() {
    let telegram = json!({
        "method": "sendPhoto",
        "params": {
            "chat_id": -100123,
            "photo": "https://secret.test/photo.jpg"
        }
    });
    let summary = outbound_summary("telegram", &telegram, 400).unwrap();
    assert_eq!(
        summary.line,
        "[发送][telegram] 会话(-100123) => [私人消息正文已隐藏]"
    );
    assert!(!summary.line.contains("secret.test"));

    let feishu = json!({
        "action": "reply_message",
        "params": {"message_id": "om_123", "content": "回复内容"}
    });
    let summary = outbound_summary("feishu", &feishu, 400).unwrap();
    assert_eq!(
        summary.line,
        "[发送][feishu] 消息(om_123) => [私人消息正文已隐藏]"
    );

    let qq = json!({
        "action": "send_message",
        "params": {
            "qq_target_type": "group",
            "group_openid": "group-openid",
            "message": "QQ 回复"
        }
    });
    let summary = outbound_summary("qq", &qq, 400).unwrap();
    assert_eq!(
        summary.line,
        "[发送][qq_official] 群(group-openid) => QQ 回复"
    );
}

#[test]
fn text_preview_strips_ansi_and_redacts_sensitive_resources() {
    let base64 = "A".repeat(128);
    let event = json!({
        "post_type": "message",
        "platform": "onebot",
        "message_type": "group",
        "group_id": 42,
        "user_id": 7,
        "sender": {"user_id": 7},
        "raw_message": format!(
            "正常 \u{1b}[31m红色\u{1b}[0m \u{1b}]8;;https://hidden.test\u{1b}\\链接名\u{1b}]8;;\u{1b}\\ https://secret.test /Users/private/key config/secrets.json {base64}"
        )
    });

    let summary = inbound_summary(&event, 400).unwrap();
    assert_eq!(summary.platform, "onebot");
    assert!(
        summary
            .line
            .contains("正常 红色 链接名 [链接] [路径] [路径] [数据]")
    );
    for secret in ["\u{1b}", "hidden.test", "secret.test", "/Users", &base64] {
        assert!(!summary.line.contains(secret));
    }
}

#[test]
fn preview_is_unicode_safe_and_reports_omitted_chars() {
    let event = json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 42,
        "user_id": 7,
        "sender": {"user_id": 7},
        "raw_message": "天气很好"
    });

    let summary = inbound_summary(&event, 2).unwrap();
    assert!(summary.line.ends_with("天气... (+2 字符)"));
    assert!(summary.truncated);
}

#[test]
fn preview_redacts_relative_paths_and_unpadded_encoded_payloads() {
    let event = json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 42,
        "user_id": 7,
        "sender": {"user_id": 7},
        "raw_message": "./secrets config/private abcdefghijklmnopqrstuvwxyz0123456789_-AB"
    });

    let summary = inbound_summary(&event, 400).unwrap();
    assert!(summary.line.ends_with("[路径] [路径] [数据]"));
    for secret in ["./secrets", "config/private", "abcdefghijklmnopqrstuvwxyz"] {
        assert!(!summary.line.contains(secret));
    }
}

#[test]
fn inbound_summary_marks_at_bot_and_renders_bot_and_member_mentions() {
    // 1. QQ 官方 GROUP_AT_MESSAGE_CREATE（补齐 bot At 段，正文已有前导空格）
    let qq_at_bot = json!({
        "post_type": "message",
        "platform": "qq_official",
        "message_type": "group",
        "sub_type": "group_at_message_create",
        "self_id": 8447102277510368683_i64,
        "group_id": "GROUP_1",
        "user_id": "USER_1",
        "sender": {"user_id": "USER_1"},
        "route": {"platform": "qq_official", "instance_id": "qq-1", "bot_self_id": "102030"},
        "raw_message": " 你好",
        "message": [
            {"type": "at", "data": {"qq": "102030"}},
            {"type": "text", "data": {"text": " 你好"}}
        ]
    });
    let qq_summary = inbound_summary(&qq_at_bot, 400).unwrap();
    assert!(qq_summary.at_bot);
    assert_eq!(
        qq_summary.line,
        "[接收][qq_official] 群(GROUP_1) <= USER_1: @机器人 你好"
    );

    // 2. QQ 官方 GROUP_MESSAGE_CREATE 群内 @ 其他群员
    let qq_at_member = json!({
        "post_type": "message",
        "platform": "qq_official",
        "message_type": "group",
        "sub_type": "group_message_create",
        "self_id": 8447102277510368683_i64,
        "group_id": "GROUP_1",
        "user_id": "USER_1",
        "sender": {"user_id": "USER_1"},
        "route": {"platform": "qq_official", "instance_id": "qq-1", "bot_self_id": "102030"},
        "raw_message": "<@B7E7DF> 看看",
        "message": [
            {"type": "at", "data": {"qq": "B7E7DF"}},
            {"type": "text", "data": {"text": " 看看"}}
        ]
    });
    let member_summary = inbound_summary(&qq_at_member, 400).unwrap();
    assert!(!member_summary.at_bot);
    assert_eq!(
        member_summary.line,
        "[接收][qq_official] 群(GROUP_1) <= USER_1: @B7E7DF 看看"
    );

    // 3. OneBot 群内 @ 机器人且正文紧贴无空格时自动补一个空格
    let onebot_at_bot = json!({
        "post_type": "message",
        "platform": "onebot",
        "message_type": "group",
        "self_id": 10000,
        "group_id": 200,
        "user_id": 42,
        "sender": {"user_id": 42, "nickname": "小明"},
        "raw_message": "[CQ:at,qq=10000]帮助",
        "message": [
            {"type": "at", "data": {"qq": "10000"}},
            {"type": "text", "data": {"text": "帮助"}}
        ]
    });
    let ob_summary = inbound_summary(&onebot_at_bot, 400).unwrap();
    assert!(ob_summary.at_bot);
    assert_eq!(
        ob_summary.line,
        "[接收][onebot] 群(200) <= 小明(42): @机器人 帮助"
    );
}

#[derive(Clone, Default)]
struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
impl Capture {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}
impl std::io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Default)]
struct RuntimeCapture(Arc<std::sync::Mutex<Vec<nuono_telemetry::RuntimeLogEvent>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RuntimeCapture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.0
            .lock()
            .unwrap()
            .push(nuono_telemetry::capture_runtime_event(event));
    }
}

#[test]
fn chat_console_is_concise_while_json_and_runtime_keep_diagnostic_fields() {
    let received = inbound_summary(
        &json!({
            "post_type":"message", "message_type":"group", "group_id":100,
            "user_id":7, "sender":{"card":"小明"}, "message_id":"m-1",
            "raw_message":"你好",
        }),
        400,
    )
    .unwrap();
    let sent = outbound_summary(
        "onebot",
        &json!({"action":"send_group_msg", "params":{"group_id":100,"message":"收到"}}),
        400,
    )
    .unwrap();
    let private = inbound_summary(
        &json!({
            "post_type":"message", "message_type":"private", "platform":"discord",
            "channel_id":"dm-7", "user_id":7, "raw_message":"不会输出的私人正文",
        }),
        400,
    )
    .unwrap();
    for ansi in [false, true] {
        let console = Capture::default();
        let console_writer = console.clone();
        let json = Capture::default();
        let json_writer = json.clone();
        let runtime = RuntimeCapture::default();
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .event_format(nuono_telemetry::ConsoleFormat::default())
                    .with_ansi(ansi)
                    .with_writer(move || console_writer.clone()),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_ansi(false)
                    .with_writer(move || json_writer.clone()),
            )
            .with(runtime.clone());
        tracing::subscriber::with_default(subscriber, || {
            log_receive("42", &received);
            log_send("42", &sent);
            tracing::info!(target: "message_flow", bot_id = "42", plugin = "BetaPlugin",
                trigger_type = "EventCommand", trigger = "自定义", propagation_stopped = true,
                "[HANDLED] EventCommand 自定义，停止后续处理");
            log_receive("42", &private);
        });
        let text = console.text();
        assert_eq!(text.contains('\x1b'), ansi);
        if ansi {
            assert!(text.starts_with("\x1b[2m"), "时间应弱化显示");
            assert!(text.contains("\x1b[34m[消息/接收]\x1b[0m"));
            assert!(text.contains("\x1b[34m[消息/发送]\x1b[0m"));
            assert!(text.contains("\x1b[36m[核心/分发]\x1b[0m"));
        }
        let plain = nuono_telemetry::strip_ansi_codes(&text);
        let rows: Vec<_> = plain.lines().map(|line| &line[15..]).collect();
        assert_eq!(
            rows,
            [
                "[INFO]  [消息/接收] OneBot v11 · 群(100) · 小明(7): 你好",
                "[INFO]  [消息/发送] OneBot v11 · 群(100)：收到（请求已发出）",
                "[INFO]  [核心/分发] BetaPlugin · 已处理「自定义」，停止后续处理",
                "[INFO]  [消息/接收] Discord · 私聊(dm-7) · [私人消息正文已隐藏]",
            ]
        );
        assert!(!plain.contains("不会输出的私人正文"));
        let records: Vec<serde_json::Value> = json
            .text()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 4);
        assert_eq!(records[0]["target"], "message_flow");
        assert_eq!(records[0]["fields"]["message"], received.line);
        assert_eq!(records[0]["fields"]["bot_id"], "42");
        assert_eq!(records[0]["fields"]["direction"], "receive");
        assert_eq!(records[0]["fields"]["platform"], "onebot");
        assert_eq!(records[0]["fields"]["conversation_id"], "100");
        assert_eq!(records[0]["fields"]["sender_id"], "7");
        assert_eq!(records[0]["fields"]["message_id"], "m-1");
        assert_eq!(records[0]["fields"]["content_length"], 2);
        assert_eq!(records[0]["fields"]["truncated"], false);
        assert_eq!(records[0]["fields"]["at_bot"], false);
        assert_eq!(records[1]["fields"]["message"], sent.line);
        assert_eq!(
            records[2]["fields"]["message"],
            "[HANDLED] EventCommand 自定义，停止后续处理"
        );
        assert_eq!(records[2]["fields"]["trigger_type"], "EventCommand");
        assert_eq!(records[2]["fields"]["propagation_stopped"], true);
        let runtime = runtime.0.lock().unwrap();
        assert_eq!(runtime[0].message, received.line);
        assert_eq!(runtime[0].bot_id, "42");
        assert_eq!(runtime[0].fields["message_id"], "m-1");
        assert_eq!(runtime[1].fields["direction"], "send");
        assert_eq!(runtime[2].fields["trigger"], "自定义");
        assert_eq!(runtime[3].fields["conversation_id"], "dm-7");
        assert!(
            !serde_json::to_string(&*runtime)
                .unwrap()
                .contains("不会输出的私人正文")
        );
    }
}

#[test]
fn private_send_is_hidden_at_info_and_redacted_preview_is_shown_at_warn() {
    let summary = outbound_summary(
        "onebot",
        &json!({
            "action": "send_private_msg",
            "params": {
                "user_id": 17,
                "message": "私聊报错复现 https://secret.test/a password=secret-token"
            }
        }),
        400,
    )
    .unwrap();

    let console = Capture::default();
    let console_writer = console.clone();
    let runtime = RuntimeCapture::default();
    let subscriber = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(nuono_telemetry::ConsoleFormat::default())
                .with_ansi(false)
                .with_writer(move || console_writer.clone()),
        )
        .with(runtime.clone());

    tracing::subscriber::with_default(subscriber, || {
        log_send_outcome("42", &summary, SendState::Submitted, None, None);
        log_send_outcome(
            "42",
            &summary,
            SendState::Failed,
            Some("DemoPlugin"),
            Some("network timeout"),
        );
    });

    let text = console.text();
    let rows: Vec<_> = text.lines().map(|line| &line[15..]).collect();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].contains("[INFO]"));
    assert!(rows[0].contains("[私人消息正文已隐藏]"));
    assert!(!rows[0].contains("私聊报错复现"));
    assert!(rows[1].contains("[WARN]"));
    assert!(rows[1].contains("OneBot v11 · 私聊(17)：私聊报错复现"));
    assert!(rows[1].contains("[REDACTED]"));
    assert!(rows[1].contains("[链接]"));
    assert!(!rows[1].contains("secret-token"));
    assert!(!rows[1].contains("secret.test"));

    let runtime = runtime.0.lock().unwrap();
    assert_eq!(runtime.len(), 2);
    assert!(runtime[0].message.contains("[私人消息正文已隐藏]"));
    assert!(!runtime[0].message.contains("私聊报错复现"));
    assert!(runtime[1].message.contains("私聊报错复现"));
    assert!(!runtime[1].message.contains("secret-token"));
}

#[test]
fn web_chat_logs_render_with_web_platform_and_respect_level_privacy() {
    let console = Capture::default();
    let console_writer = console.clone();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .event_format(nuono_telemetry::ConsoleFormat::default())
            .with_ansi(false)
            .with_writer(move || console_writer.clone()),
    );

    tracing::subscriber::with_default(subscriber, || {
        log_web_chat_receive("account:1", "admin(account:1)", Some("-1"), "私聊测试", 400);
        log_web_chat_send(
            "account:1",
            "private",
            SendState::Confirmed,
            Some("Assistant"),
            "正常回复",
            None,
            400,
        );
        log_web_chat_send(
            "account:1",
            "private",
            SendState::Failed,
            Some("AiChat"),
            "网页故障复现 password=hidden-pass",
            Some("upstream 502"),
            400,
        );
    });

    let text = console.text();
    let rows: Vec<_> = text.lines().map(|line| &line[15..]).collect();
    assert_eq!(rows.len(), 3);
    assert!(rows[0].contains("[INFO]"));
    assert!(rows[0].contains("[消息/接收] 网页对话 · 私聊(account:1) · [私人消息正文已隐藏]"));
    assert!(!rows[0].contains("私聊测试"));

    assert!(rows[1].contains("[INFO]"));
    assert!(rows[1].contains("[消息/发送]"));
    assert!(rows[1].contains("Assistant"));
    assert!(rows[1].contains("网页对话 · 私聊(account:1) · [私人消息正文已隐藏]"));
    assert!(!rows[1].contains("正常回复"));

    assert!(rows[2].contains("[WARN]"));
    assert!(rows[2].contains("网页对话 · 私聊(account:1)：网页故障复现"));
    assert!(rows[2].contains("[REDACTED]"));
    assert!(!rows[2].contains("hidden-pass"));
    assert!(rows[2].contains("upstream 502"));
}
