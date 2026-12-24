use super::*;
use serde_json::json;

#[test]
fn agent_context_extracts_platform_targets() {
    let event = json!({
        "post_type": "message",
        "platform": "feishu",
        "message_type": "group",
        "self_id": 42,
        "user_id": 1001,
        "group_id": 2002,
        "channel_id": "oc_123",
        "message_id": "om_123",
        "raw_message": "/ai hello",
        "message": "/ai hello"
    });

    let ctx = AgentContext::from_runtime_event(42, &event).unwrap();

    assert_eq!(ctx.platform, "feishu");
    assert_eq!(ctx.channel_id.as_deref(), Some("oc_123"));
    assert_eq!(ctx.message_id.as_deref(), Some("om_123"));
    assert_eq!(ctx.base_session_id(), "feishu:2002:1001");
    assert_ne!(ctx.session_id(), ctx.base_session_id());
}

#[test]
fn agent_context_rejects_unrepresentable_platform_identity() {
    let event = json!({
        "post_type": "message",
        "platform": "feishu",
        "message_type": "private",
        "user_id": "ou_user",
        "channel_id": "ou_user",
        "raw_message": "hello"
    });

    assert!(AgentContext::from_runtime_event(0, &event).is_none());
}

#[test]
fn parses_plain_tool_call_json() {
    let call = parse_tool_call(
        r#"{"tool_call":{"name":"plugin.PingPlugin.ping.info","input":{"verbose":true}}}"#,
    )
    .unwrap();

    assert_eq!(call.name, "plugin.PingPlugin.ping.info");
    assert_eq!(call.input["verbose"], true);
}

#[test]
fn parses_fenced_tool_call_json() {
    let call = parse_tool_call(
        r#"```json
{"name":"conversation.describe","arguments":{"scope":"current"}}
```"#,
    )
    .unwrap();

    assert_eq!(call.name, "conversation.describe");
    assert_eq!(call.input["scope"], "current");
}

#[test]
fn ignores_non_tool_reply() {
    assert!(parse_tool_call("正常自然语言回复").is_none());
}

#[test]
fn provider_aliases_prefer_chat_then_fallback_chain() {
    let cfg = AIConfig {
        chat_model_alias: "primary".to_string(),
        provider_fallback_chain: vec!["backup".to_string(), " ".to_string()],
        ..Default::default()
    };

    assert_eq!(
        provider_aliases(&cfg, ProviderRouteScenario::Chat),
        vec!["primary".to_string(), "backup".to_string()]
    );
}

#[test]
fn judge_inherits_chat_only_when_unassigned() {
    let mut cfg = AIConfig {
        chat_model_alias: "id:12".into(),
        provider_fallback_chain: vec!["id:14".into()],
        ..Default::default()
    };
    assert_eq!(
        provider_aliases(&cfg, ProviderRouteScenario::Tool),
        vec!["id:12", "id:14"]
    );
    cfg.judge_model_alias = "id:13".into();
    assert_eq!(
        provider_aliases(&cfg, ProviderRouteScenario::Tool),
        vec!["id:13", "id:14"]
    );
}

#[test]
fn provider_aliases_prefer_scenario_alias() {
    let cfg = AIConfig {
        chat_model_alias: "chat".to_string(),
        judge_model_alias: "judge".to_string(),
        provider_fallback_chain: vec!["backup".to_string()],
        ..Default::default()
    };

    assert_eq!(
        provider_aliases(&cfg, ProviderRouteScenario::Chat),
        vec!["chat".to_string(), "backup".to_string()]
    );
    assert_eq!(
        provider_aliases(&cfg, ProviderRouteScenario::Tool),
        vec!["judge".to_string(), "backup".to_string()]
    );
}

#[test]
fn judge_uses_dedicated_fallback_chain_when_configured() {
    let cfg = AIConfig {
        chat_model_alias: "chat".to_string(),
        judge_model_alias: "judge".to_string(),
        provider_fallback_chain: vec!["chat-backup".to_string()],
        judge_fallback_chain: vec!["judge-backup-1".to_string(), "judge-backup-2".to_string()],
        ..Default::default()
    };

    assert_eq!(
        provider_aliases(&cfg, ProviderRouteScenario::Chat),
        vec!["chat", "chat-backup"]
    );
    assert_eq!(
        provider_aliases(&cfg, ProviderRouteScenario::Tool),
        vec!["judge", "judge-backup-1", "judge-backup-2"]
    );
}

#[test]
fn provider_router_alias_matches_name_model_or_provider() {
    let model = ProviderModel {
        id: 1,
        provider_id: 10,
        provider_name: "OpenAI 官方".to_string(),
        vendor: "openai".to_string(),
        protocol: "openai_compatible".to_string(),
        reasoning_effort: None,
        supports_vision: true,
        supports_audio: false,
        supports_video: false,
        supports_tools: true,
        max_concurrency: None,
        context_window: None,
        base_url: "https://api.openai.com/v1".to_string(),
        api_key: Some("secret".to_string()),
        extra_headers: Default::default(),
        provider_enabled: true,
        name: "Fast Lane".to_string(),
        model_id: "gpt-4o-mini".to_string(),
        capability: nuono_app::model_catalog::ModelCapability::Chat,
        enabled: true,
        created_at: None,
        updated_at: None,
    };

    assert!(model_matches_alias(&model, "fast lane"));
    assert!(model_matches_alias(&model, "GPT-4O-MINI"));
    assert!(model_matches_alias(&model, "OPENAI"));
    assert!(!model_matches_alias(&model, "claude"));
}

#[test]
fn provider_health_fuse_marks_high_failure_routes() {
    let records = vec![
        ProviderHealthRecord {
            provider: "openai:fast".to_string(),
            model: "gpt-4o-mini".to_string(),
            attempts: 5,
            successes: 1,
            failures: 3,
            timeouts: 1,
            selected: 1,
            success_rate: 0.2,
            last_status: Some("timeout".to_string()),
            last_error: Some("timeout".to_string()),
            last_elapsed_ms: Some(30_000),
            last_seen: Some("2026-05-25T00:00:00Z".to_string()),
        },
        ProviderHealthRecord {
            provider: "openai:slow".to_string(),
            model: "gpt-4.1".to_string(),
            attempts: 2,
            successes: 0,
            failures: 2,
            timeouts: 0,
            selected: 0,
            success_rate: 0.0,
            last_status: Some("failed".to_string()),
            last_error: Some("bad gateway".to_string()),
            last_elapsed_ms: Some(500),
            last_seen: Some("2026-05-25T00:00:00Z".to_string()),
        },
    ];

    let unhealthy = provider_unhealthy_keys(&records, 3, 0.8);

    assert!(unhealthy.contains(&("openai:fast".to_string(), "gpt-4o-mini".to_string())));
    assert!(!unhealthy.contains(&("openai:slow".to_string(), "gpt-4.1".to_string())));
}

#[test]
fn explicit_memory_extracts_user_intent_only() {
    assert_eq!(
        extract_explicit_memory("记住：我喜欢 Rust").as_deref(),
        Some("我喜欢 Rust")
    );
    assert_eq!(
        extract_explicit_memory("remember that my timezone is UTC+8").as_deref(),
        Some("my timezone is UTC+8")
    );
    assert!(extract_explicit_memory("不要记住这个").is_none());
    assert!(extract_explicit_memory("记住: ").is_none());
}
