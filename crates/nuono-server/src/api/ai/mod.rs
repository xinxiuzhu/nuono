//! AI 管理台与运行诊断 HTTP 路由，按业务领域拆分为独立子模块。

mod chat;
mod config;
mod memories;
mod runs;
mod sessions;
mod tools;

#[cfg(test)]
use crate::api::input::{ApiJson as Json, ApiPath as Path, ApiQuery as Query};
#[cfg(test)]
use axum::extract::State;
#[cfg(test)]
use axum::response::IntoResponse;
#[cfg(test)]
use chat::present_conversation_content;
#[cfg(test)]
use config::{UpdateAiConfigPayload, build_ai_config_patch, mask_api_key};
#[cfg(test)]
use memories::{
    CreateMemoryPayload, MemoryGraphQuery, MemoryQuery, SessionSummaryQuery, create_memory,
    delete_memory, get_memory, get_memory_graph, list_memories, list_session_summaries,
};
#[cfg(test)]
use nuono_runtime::db::AgentMemoryRecord;
#[cfg(test)]
use runs::{AgentRunResponse, AgentRunSummaryResponse, authorize_run_operator};

use crate::AppState;

#[cfg(test)]
#[path = "../../../tests/unit/api/ai/output.rs"]
mod output_tests;
#[cfg(test)]
#[path = "../../../tests/unit/api/ai/privacy.rs"]
mod privacy_tests;

pub(super) fn private_scope(key: &str) -> bool {
    key.starts_with(nuono_app::agent::ACCOUNT_CHAT_PREFIX)
}

/// 账号私有作用域只对所属账号本人可见，其他管理员仍然看不到。
pub(super) fn scope_owned_by_user_id(caller_user_id: Option<i64>, scope_key: &str) -> bool {
    private_scope(scope_key)
        && caller_user_id
            .is_some_and(|user_id| nuono_app::agent::account_chat_owner(scope_key) == Some(user_id))
}

pub(super) fn scope_visible_to_user_id(caller_user_id: Option<i64>, scope_key: &str) -> bool {
    !private_scope(scope_key) || scope_owned_by_user_id(caller_user_id, scope_key)
}

pub(super) async fn visible_memory(
    state: &AppState,
    id: i64,
    caller_user_id: Option<i64>,
) -> nuono_runtime::error::Result<Option<nuono_runtime::entity::agent_memories::Model>> {
    Ok(state
        .db
        .get_agent_memory(id)
        .await?
        .filter(|row| scope_visible_to_user_id(caller_user_id, &row.scope_key)))
}

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/config", axum::routing::get(config::get_ai_config))
        .route("/config", axum::routing::post(config::update_ai_config))
        .route(
            "/vector-store/test",
            axum::routing::post(config::test_vector_store),
        )
        .route(
            "/default-user-quota",
            axum::routing::get(config::get_default_user_quota).put(config::set_default_user_quota),
        )
        .route(
            "/default-group-quota",
            axum::routing::get(config::get_default_group_quota)
                .put(config::set_default_group_quota),
        )
        .route("/chat", axum::routing::post(chat::chat))
        .route("/chat/stream", axum::routing::post(chat::chat_stream))
        .route(
            "/conversations",
            axum::routing::get(chat::list_conversations),
        )
        .route(
            "/conversations/{session}",
            axum::routing::delete(chat::delete_conversation),
        )
        .route(
            "/tools/catalog",
            axum::routing::get(tools::list_tool_catalog),
        )
        .route(
            "/tool-receipts",
            axum::routing::get(tools::list_tool_receipts),
        )
        .route(
            "/tool-approvals",
            axum::routing::get(tools::list_tool_approvals),
        )
        .route(
            "/tool-approvals/{id}",
            axum::routing::get(tools::get_tool_approval),
        )
        .route(
            "/tool-approvals/{id}/decision",
            axum::routing::post(tools::decide_tool_approval),
        )
        .route("/runs", axum::routing::get(runs::list_agent_runs))
        .route("/runs/{id}", axum::routing::get(runs::get_agent_run))
        .route(
            "/runs/{id}/steer",
            axum::routing::post(runs::steer_agent_run),
        )
        .route(
            "/runs/{id}/cancel",
            axum::routing::post(runs::cancel_agent_run),
        )
        .route(
            "/runs/{id}/collect",
            axum::routing::post(runs::collect_agent_children),
        )
        .route(
            "/tool-approvals/{id}/resume",
            axum::routing::post(runs::resume_agent_approval),
        )
        .route("/sessions", axum::routing::get(sessions::list_ai_sessions))
        .route(
            "/sessions/{session_id}",
            axum::routing::get(sessions::get_ai_session),
        )
        .route("/memories", axum::routing::get(memories::list_memories))
        .route(
            "/summaries",
            axum::routing::get(memories::list_session_summaries),
        )
        .route(
            "/memories/graph",
            axum::routing::get(memories::get_memory_graph),
        )
        .route(
            "/memories/maintain",
            axum::routing::post(memories::maintain_memories),
        )
        .route(
            "/memories/sleep",
            axum::routing::post(memories::sleep_consolidate_memories),
        )
        .route(
            "/personas/evolutions",
            axum::routing::get(memories::list_persona_evolutions),
        )
        .route(
            "/personas/evolutions/lock",
            axum::routing::patch(memories::lock_persona_evolution),
        )
        .route(
            "/personas/evolutions/rollback",
            axum::routing::post(memories::rollback_persona_evolution),
        )
        .route(
            "/memories/{id}/pin",
            axum::routing::patch(memories::pin_memory),
        )
        .route("/memories", axum::routing::post(memories::create_memory))
        .route(
            "/memories/expired/purge",
            axum::routing::post(memories::purge_expired_memories),
        )
        .route(
            "/memories/{id}",
            axum::routing::get(memories::get_memory)
                .put(memories::update_memory)
                .delete(memories::delete_memory),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_mask_handles_unicode_without_exposing_short_keys() {
        for key in ["", "sk-short", "密钥", "🔑🔑🔑🔑🔑🔑🔑🔑"] {
            assert_eq!(mask_api_key(key), "****");
        }
        assert_eq!(mask_api_key("sk-1234567890"), "sk-1****7890");
        assert_eq!(mask_api_key("密钥🔑abcdef秘密尾"), "密钥🔑a****f秘密尾");
    }

    fn payload(json: serde_json::Value) -> UpdateAiConfigPayload {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn task_api_requires_runtime_capability_even_for_authenticated_readers() {
        use nuono_runtime::auth::{CallerIdentity, Role};
        let reader = CallerIdentity::new(3, "reader", Role::User);
        let admin = CallerIdentity::new(2, "admin", Role::Admin);
        let owner = CallerIdentity::new(1, "owner", Role::Owner);
        for enabled in [false, true] {
            assert!(authorize_run_operator(enabled, Some(&reader)).is_err());
            assert!(authorize_run_operator(enabled, Some(&admin)).is_ok());
            assert!(authorize_run_operator(enabled, Some(&owner)).is_ok());
        }
        assert!(authorize_run_operator(true, None).is_err());
        assert!(authorize_run_operator(false, None).is_ok());
    }

    #[test]
    fn api_key_patch_only_carries_explicit_unmasked_values() {
        // 显式提交明文密钥时进入密钥补丁（即使与环境变量同值也会落库）。
        let patch = build_ai_config_patch(payload(serde_json::json!({ "api_key": "sk-live" })))
            .expect("明文密钥补丁应合法");
        assert_eq!(
            patch.secrets,
            vec![("ai.api_key".to_string(), Some("sk-live".to_string()))]
        );

        // 读取接口回显打码值原样回传表示未修改，留空表示保持不变，两者都不进入补丁。
        let masked =
            build_ai_config_patch(payload(serde_json::json!({ "api_key": "sk-ab****cd" })))
                .expect("打码密钥补丁应合法");
        assert!(masked.secrets.is_empty());
        let empty = build_ai_config_patch(payload(serde_json::json!({ "api_key": "" })))
            .expect("空密钥补丁应合法");
        assert!(empty.secrets.is_empty());

        // 密钥绝不进入普通设置树。
        assert!(!patch.settings.to_string().contains("sk-live"));
    }

    #[test]
    fn vector_store_patch_routes_secrets_and_clear_flag_safely() {
        let patch = build_ai_config_patch(payload(serde_json::json!({
            "vector_store": {
                "provider": "qdrant",
                "endpoint": "https://demo.cloud.qdrant.io:6333/",
                "collection": "nuono_memories",
                "api_key": "qdrant-live-key"
            }
        })))
        .expect("Qdrant 补丁应合法");
        assert_eq!(
            patch.secrets,
            vec![(
                "ai.vector_store.api_key".to_string(),
                Some("qdrant-live-key".to_string())
            )]
        );
        assert_eq!(
            patch.settings["ai"]["vector_store"]["endpoint"],
            "https://demo.cloud.qdrant.io:6333"
        );
        assert!(
            patch.settings["ai"]["vector_store"]
                .get("api_key")
                .is_none()
        );

        // 打码回传不覆盖密钥；显式 clear_api_key 清空密钥。
        let masked = build_ai_config_patch(payload(serde_json::json!({
            "vector_store": { "api_key": "qdra****-key" }
        })))
        .expect("打码回传应合法");
        assert!(masked.secrets.is_empty());

        let cleared = build_ai_config_patch(payload(serde_json::json!({
            "vector_store": { "clear_api_key": true }
        })))
        .expect("清空密钥补丁应合法");
        assert_eq!(
            cleared.secrets,
            vec![("ai.vector_store.api_key".to_string(), None)]
        );
    }

    #[test]
    fn ai_patch_preserves_field_normalization_semantics() {
        let patch = build_ai_config_patch(payload(serde_json::json!({
            "temperature": 5.0,
            "max_tokens": 0,
            "provider_timeout_secs": 0,
            "provider_health_window_events": 1,
            "provider_health_min_attempts": 500,
            "provider_health_max_failure_rate": 2.0,
            "agent_autonomy": "low_risk_tools",
            "agent_allowed_tools": [" A ", "", "B"],
            "judge_model_alias": "  main  "
        })))
        .expect("合法 AI 配置补丁应构建成功");
        let ai = &patch.settings["ai"];
        assert_eq!(ai["temperature"], serde_json::json!(2.0));
        assert_eq!(ai["max_tokens"], serde_json::json!(1));
        assert_eq!(ai["provider_timeout_secs"], serde_json::json!(1));
        assert_eq!(ai["provider_health_window_events"], serde_json::json!(50));
        assert_eq!(ai["provider_health_min_attempts"], serde_json::json!(100));
        assert_eq!(
            ai["provider_health_max_failure_rate"],
            serde_json::json!(1.0)
        );
        assert_eq!(ai["agent_autonomy"], serde_json::json!("low_risk_tools"));
        assert_eq!(ai["agent_allowed_tools"], serde_json::json!(["A", "B"]));
        assert_eq!(ai["judge_model_alias"], serde_json::json!("main"));
        assert!(patch.secrets.is_empty());
    }

    #[test]
    fn ai_patch_rejects_unknown_autonomy_level() {
        let error = build_ai_config_patch(payload(serde_json::json!({
            "agent_autonomy": "yolo"
        })))
        .expect_err("非法自治等级必须被拒绝");
        assert!(error.contains("yolo"));
    }

    #[test]
    fn empty_ai_payload_produces_settings_scoped_empty_patch() {
        // 空请求表示无变化：补丁只含空的 ai 节，不改写其他运行设置。
        let patch = build_ai_config_patch(payload(serde_json::json!({}))).expect("空补丁应合法");
        assert!(patch.secrets.is_empty());
        assert_eq!(patch.settings, serde_json::json!({ "ai": {} }));
    }

    #[test]
    fn memory_switch_patch_preserves_auto_capture_preference() {
        for enabled in [false, true] {
            let patch = build_ai_config_patch(payload(serde_json::json!({
                "agent_memory_enabled": enabled
            })))
            .expect("记忆开关补丁应合法");
            assert_eq!(
                patch.settings,
                serde_json::json!({
                    "ai": {"agent_memory_enabled": enabled}
                })
            );
            assert!(patch.secrets.is_empty());
        }
    }

    #[test]
    fn conversation_api_only_decodes_the_internal_context_role() {
        use nuono_app::agent::{AgentContext, input::USER_CONTEXT_ROLE};
        let ctx = AgentContext::from_runtime_event(
            1,
            &serde_json::json!({
                "post_type": "message", "message_type": "group",
                "user_id": 2, "group_id": 3, "message_id": "fixture-message",
                "raw_message": "这是发言内容"
            }),
        )
        .unwrap();
        let envelope = ctx.history_content("这是发言内容");
        let (role, content) =
            present_conversation_content(USER_CONTEXT_ROLE.into(), envelope.clone());
        assert_eq!(role, "user");
        assert!(content.contains("这是发言内容"));
        assert!(content.starts_with("[消息信息:"));
        assert!(!content.contains("\"version\""));
        assert_eq!(
            present_conversation_content("user".into(), envelope.clone()),
            ("user".into(), envelope)
        );
        assert_eq!(
            present_conversation_content(USER_CONTEXT_ROLE.into(), "旧记录".into()),
            ("user".into(), "旧记录".into())
        );
    }
    #[test]
    fn memory_policy_patch_is_explicit_and_preserves_other_ai_settings() {
        let patch = build_ai_config_patch(payload(
            serde_json::json!({"agent_memory_policy":{"organization_enabled":true}}),
        ))
        .expect("记忆策略补丁应合法");
        assert_eq!(
            patch.settings,
            serde_json::json!({"ai":{"agent_memory_policy":{"organization_enabled":true}}})
        );
        assert!(patch.secrets.is_empty());
    }
}
