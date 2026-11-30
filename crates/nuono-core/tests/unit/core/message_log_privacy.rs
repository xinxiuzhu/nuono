use super::*;
use serde_json::json;

#[test]
fn private_input_and_reply_content_never_enter_diagnostic_trace() {
    let secret = "我最私人的经历和长期记忆";
    let summary = inbound_summary(
        &json!({
            "post_type": "message", "message_type": "private", "platform": "onebot_v11",
            "user_id": 17, "message_id": "m-23", "raw_message": secret,
        }),
        400,
    )
    .unwrap();
    assert_eq!(summary.message_id.as_deref(), Some("m-23"));
    assert_eq!(summary.content_length, secret.chars().count());
    assert!(!summary.line.contains(secret));
    for action in [
        json!({"action":"send_private_msg", "params":{"user_id":17,"message":secret}}),
        json!({"action":"send_msg", "params":{"user_id":17,"message":secret}}),
    ] {
        let summary = outbound_summary("onebot_v11", &action, 400).unwrap();
        assert!(!summary.line.contains(secret));
        assert_eq!(summary.conversation_id, "17");
    }
}

#[test]
fn game_group_previews_keep_commands_and_redact_credentials_before_trace() {
    let summary = inbound_summary(
        &json!({
            "post_type":"message", "message_type":"group", "group_id":42,"user_id":17,
            "raw_message":"greet password=my-secret-token",
        }),
        400,
    )
    .unwrap();
    assert!(summary.line.contains("greet"));
    assert!(!summary.line.contains("my-secret-token"));
}

#[test]
fn private_summary_hides_body_for_info_but_keeps_redacted_preview_for_warn_and_error() {
    let action = json!({
        "action": "send_private_msg",
        "params": {
            "user_id": 17,
            "message": "私聊报错复现 https://secret.test/x password=top-secret"
        }
    });
    let summary = outbound_summary("onebot_v11", &action, 400).unwrap();

    // INFO 路径保持私聊隐藏。
    let info_line = summary.line_for_level(false);
    assert!(info_line.contains("[私人消息正文已隐藏]"));
    assert!(!info_line.contains("私聊报错复现"));

    // WARN / ERROR 路径输出脱敏后的正文预览，凭据与链接仍被替换。
    let warn_line = summary.line_for_level(true);
    assert!(warn_line.contains("私聊报错复现"));
    assert!(warn_line.contains("[REDACTED]"));
    assert!(warn_line.contains("[链接]"));
    assert!(!warn_line.contains("top-secret"));
    assert!(!warn_line.contains("secret.test"));

    // 故障日志辅助预览同样对私聊入站消息做敏感项脱敏。
    let preview = diagnostic_event_preview(
        &json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 17,
            "raw_message": "私聊故障触发 /etc/secret.conf token=abc123"
        }),
        200,
    )
    .unwrap();
    assert!(preview.contains("私聊故障触发"));
    assert!(preview.contains("[REDACTED]"));
    assert!(preview.contains("[路径]"));
    assert!(!preview.contains("abc123"));
    assert!(!preview.contains("/etc/secret.conf"));
}
