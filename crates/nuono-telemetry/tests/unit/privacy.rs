use super::*;

#[test]
fn historical_private_message_files_are_redacted_on_read() {
    for direction in ["RECV", "SEND", "接收", "发送"] {
        for scene in ["私聊", "会话", "消息"] {
            let message = format!("[{direction}][onebot_v11] {scene}(17) => 私人旧正文");
            let (result, _) = sanitize_file_line(&format!("INFO {message}"));
            assert!(!result.contains("私人旧正文"), "{direction}/{scene}");
            let (result, _) = sanitize_file_line(
                &serde_json::json!({
                    "message":message, "fields":{"run_id":"r-1"}
                })
                .to_string(),
            );
            assert!(!result.contains("私人旧正文"), "{direction}/{scene}");
            assert!(result.contains("r-1"));
        }
    }
}

#[test]
fn warn_and_error_logs_keep_redacted_private_preview_while_info_hides_it() {
    let raw = "[发送][onebot_v11] 私聊(17) => 排障指令 password=secret-pass";

    // INFO 及伪造包含 ERROR 字样的 INFO 行必须隐藏私聊正文。
    let (info_text, _) = sanitize_file_line(&format!("2026-11-30T09:00:00+08:00 INFO {raw} ERROR"));
    assert!(!info_text.contains("排障指令"));
    assert!(!info_text.contains("secret-pass"));
    assert!(info_text.contains("[私人消息正文已隐藏]"));

    let (info_json, _) = sanitize_file_line(
        &serde_json::json!({
            "level": "INFO",
            "message": raw,
        })
        .to_string(),
    );
    assert!(!info_json.contains("排障指令"));
    assert!(info_json.contains("[私人消息正文已隐藏]"));

    // WARN 与 ERROR 保留脱敏后的私聊正文，同时仍然遮蔽密码/凭据。
    for level in ["WARN", "ERROR"] {
        let (text_line, _) =
            sanitize_file_line(&format!("2026-11-30T09:00:00+08:00 {level} {raw}"));
        assert!(text_line.contains("排障指令"), "{level}: {text_line}");
        assert!(!text_line.contains("secret-pass"), "{level}: {text_line}");
        assert!(text_line.contains("[REDACTED]"), "{level}: {text_line}");

        let (json_line, _) = sanitize_file_line(
            &serde_json::json!({
                "level": level,
                "message": raw,
            })
            .to_string(),
        );
        assert!(json_line.contains("排障指令"), "{level}: {json_line}");
        assert!(!json_line.contains("secret-pass"), "{level}: {json_line}");
        assert!(json_line.contains("[REDACTED]"), "{level}: {json_line}");
    }
}

#[test]
fn usage_counts_remain_visible_while_tokens_are_redacted() {
    let (value, _) = sanitize_value(
        "",
        serde_json::json!({"tokens":71,"access_token":"secret","password":"hidden"}),
    );
    assert_eq!(value["tokens"], 71);
    assert_eq!(value["access_token"], REDACTED);
    assert_eq!(value["password"], REDACTED);
}
