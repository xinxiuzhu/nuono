use super::*;
use nuono_agent::run::{
    AgentRunSummary, AgentRunView, ChildRunView, RunDiagnostics, RunLimits, RunTraceStep,
};

#[test]
fn private_run_diagnostics_keep_usage_without_tasks_or_replies() {
    let summary = AgentRunSummaryResponse::from(AgentRunSummary {
        id: "run-1".into(),
        title: "private user input".into(),
        status: "completed".into(),
        platform: nuono_app::agent::ACCOUNT_CHAT_PLATFORM.into(),
        bot_id: 0,
        rounds: 1,
        tool_calls: 0,
        tokens: 47,
        elapsed_ms: 0,
        prep_ms: 0,
        llm_ms: 0,
        tool_ms: 0,
        model: None,
        approval_id: None,
        child_count: 0,
        updated_at: "2026-11-07".into(),
        reply_preview: Some("private reply".into()),
    });
    let value = serde_json::to_value(summary).unwrap();
    assert_eq!(value["id"], "run-1");
    assert_eq!(value["tokens"], 47);
    assert!(!value.to_string().contains("private user input"));
    assert!(value["reply_preview"].is_null());

    let view = AgentRunResponse::from(AgentRunView {
        id: "run-1".into(),
        title: "private title".into(),
        task: "private task".into(),
        platform: nuono_app::agent::ACCOUNT_CHAT_PLATFORM.into(),
        bot_id: 0,
        parent_id: None,
        node_id: None,
        depends_on: vec![],
        session_id: format!("{}legacy:4:card:one", nuono_app::agent::ACCOUNT_CHAT_PREFIX),
        status: "completed".into(),
        rounds: 2,
        tool_calls: 0,
        tokens: 71,
        prompt_tokens: 50,
        cached_tokens: 40,
        elapsed_ms: 0,
        prep_ms: 0,
        llm_ms: 0,
        tool_ms: 0,
        approval_id: None,
        reply: Some("private reply".into()),
        limits: RunLimits::default(),
        diagnostics: Some(RunDiagnostics {
            model: "private-model".into(),
            autonomy: "low_risk_tools".into(),
            available_tools: vec!["web.search".into()],
        }),
        trace: vec![RunTraceStep {
            round: 1,
            kind: "thinking".into(),
            model: Some("private-model".into()),
            tool_name: None,
            status: Some("ok".into()),
            input: None,
            output: Some("private trace output".into()),
            reasoning: Some("private reasoning".into()),
            elapsed_ms: Some(12),
            tokens: Some(7),
            prompt_tokens: Some(5),
            cached_tokens: Some(4),
        }],
        children: vec![ChildRunView {
            id: "child-1".into(),
            node_id: Some("private child node".into()),
            depends_on: vec!["private child dependency".into()],
            title: "private child task".into(),
            status: "completed".into(),
            rounds: 1,
            tool_calls: 0,
            tokens: 11,
            approval_id: None,
            reply: Some("private child reply".into()),
        }],
    });
    let value = serde_json::to_value(view).unwrap();
    assert_eq!(value["tokens"], 71);
    assert_eq!(value["children"][0]["tokens"], 11);
    assert!(value["task"].as_str().unwrap().is_empty());
    assert!(value["reply"].is_null());
    assert!(value.get("diagnostics").is_none());
    assert_eq!(value["trace"].as_array().unwrap().len(), 0);
    assert!(!value.to_string().contains("private reasoning"));
    assert!(!value.to_string().contains("private child"));
}

#[test]
fn private_scope_includes_legacy_and_all_cards_but_not_group_memory() {
    assert!(private_scope(&nuono_app::agent::assistant_chat_key(4)));
    assert!(private_scope(&format!(
        "{}:card:one",
        nuono_app::agent::assistant_chat_key(4)
    )));
    assert!(!private_scope("onebot:group:42"));
    assert!(!private_scope("onebot:private:42"));
}

#[test]
fn ordinary_agent_run_diagnostics_keep_task_titles() {
    let summary = AgentRunSummaryResponse::from(AgentRunSummary {
        id: "game-run".into(),
        title: "greeting plugin test".into(),
        status: "completed".into(),
        platform: "onebot".into(),
        bot_id: 1,
        rounds: 1,
        tool_calls: 0,
        tokens: 7,
        elapsed_ms: 0,
        prep_ms: 0,
        llm_ms: 0,
        tool_ms: 0,
        model: None,
        approval_id: None,
        child_count: 0,
        updated_at: "2026-11-07".into(),
        reply_preview: Some("hello".into()),
    });
    assert_eq!(summary.title, "greeting plugin test");
    assert_eq!(summary.reply_preview.as_deref(), Some("hello"));
}

#[tokio::test]
async fn administrative_memory_endpoints_cannot_read_or_modify_private_card_memory() {
    use crate::api::contract_tests::Fixture;
    use axum::http::StatusCode;
    let fixture = Fixture::new(false).await;
    let owner = fixture
        .state
        .db
        .create_user(nuono_runtime::db::NewUser {
            username: "private-memory-owner".into(),
            email: None,
            password: "private-memory-password".into(),
            role: "user".into(),
            status: "active".into(),
            email_verified: false,
        })
        .await
        .unwrap();
    let private_key = nuono_app::agent::assistant_chat_key(owner.id);
    let record = |scope_key: String, content: &str| AgentMemoryRecord {
        scope_type: "user".into(),
        scope_key,
        memory_key: "preference".into(),
        content: content.into(),
        tier: nuono_app::agent::store::MemoryTier::Hot,
        tags_json: Some("[]".into()),
        enabled: true,
        expires_at: None,
        actor: None,
    };
    let (private, _) = fixture
        .state
        .db
        .upsert_agent_memory(record(private_key.clone(), "private preference"))
        .await
        .unwrap();
    fixture
        .state
        .db
        .upsert_agent_memory(record("onebot:game-user".into(), "game nickname"))
        .await
        .unwrap();
    let response = list_memories(
        State(fixture.state.clone()),
        None,
        Query(MemoryQuery {
            scope_type: None,
            scope_key: None,
            enabled: None,
            limit: Some(100),
        }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 128 * 1024)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(!body.contains("private preference"));
    assert!(body.contains("game nickname"));
    assert_eq!(
        get_memory(State(fixture.state.clone()), None, Path(private.id))
            .await
            .into_response()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        delete_memory(State(fixture.state.clone()), None, Path(private.id))
            .await
            .into_response()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_memory_graph(
            State(fixture.state.clone()),
            None,
            Query(MemoryGraphQuery {
                scope_type: "user".into(),
                scope_key: private_key.clone(),
            })
        )
        .await
        .into_response()
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        create_memory(
            State(fixture.state.clone()),
            None,
            Json(CreateMemoryPayload {
                scope_type: "user".into(),
                scope_key: private_key,
                memory_key: "new".into(),
                content: "admin injected memory".into(),
                tier: None,
                tags: None,
                enabled: None,
                expires_at: None,
                actor: None,
            })
        )
        .await
        .into_response()
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fixture
            .state
            .db
            .get_agent_memory(private.id)
            .await
            .unwrap()
            .unwrap()
            .content,
        "private preference"
    );
    fixture.close().await;
}

#[tokio::test]
async fn session_summaries_endpoint_excludes_private_account_chat_sessions() {
    use crate::api::contract_tests::Fixture;
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    let fixture = Fixture::new(false).await;
    let owner = fixture
        .state
        .db
        .create_user(nuono_runtime::db::NewUser {
            username: "private-summary-owner".into(),
            email: None,
            password: "private-summary-password".into(),
            role: "user".into(),
            status: "active".into(),
            email_verified: false,
        })
        .await
        .unwrap();
    let private_session = format!(
        "{}:context:1",
        nuono_app::agent::companion_scope_key(owner.id, "00000000-0000-4000-8000-000000000010")
    );
    let public_session = "onebot:99:group:5001".to_string();
    fixture
        .state
        .db
        .save_session_summary(nuono_app::agent::store::SessionSummaryRecord {
            session_id: private_session.clone(),
            summary: "私人角色卡敏感摘要".into(),
            compacted_through_message_id: 10,
            compacted_message_count: 4,
            updated_at: chrono::Utc::now(),
        })
        .await
        .unwrap();
    fixture
        .state
        .db
        .save_session_summary(nuono_app::agent::store::SessionSummaryRecord {
            session_id: public_session.clone(),
            summary: "群聊公开技术讨论摘要".into(),
            compacted_through_message_id: 22,
            compacted_message_count: 8,
            updated_at: chrono::Utc::now(),
        })
        .await
        .unwrap();
    let other_admin = nuono_runtime::auth::CallerIdentity::new(
        owner.id + 1,
        "other-admin",
        nuono_runtime::auth::Role::Admin,
    );
    let response = list_session_summaries(
        State(fixture.state.clone()),
        Some(axum::extract::Extension(other_admin)),
        Query(SessionSummaryQuery { limit: Some(50) }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let rows = json["data"].as_array().expect("summaries data array");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["session_id"], public_session);
    assert_eq!(rows[0]["compacted_message_count"], 8);
    assert!(!String::from_utf8_lossy(&body).contains("私人角色卡敏感摘要"));
    // 所属账号本人可以看到自己的私人角色卡会话摘要。
    let owner_caller = nuono_runtime::auth::CallerIdentity::new(
        owner.id,
        "owner",
        nuono_runtime::auth::Role::Owner,
    );
    let owner_response = list_session_summaries(
        State(fixture.state.clone()),
        Some(axum::extract::Extension(owner_caller)),
        Query(SessionSummaryQuery { limit: Some(50) }),
    )
    .await
    .into_response();
    assert_eq!(owner_response.status(), StatusCode::OK);
    let owner_body = to_bytes(owner_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let owner_json: serde_json::Value = serde_json::from_slice(&owner_body).unwrap();
    let owner_rows = owner_json["data"].as_array().expect("summaries data array");
    assert_eq!(owner_rows.len(), 2);
    assert!(
        owner_rows
            .iter()
            .any(|row| row["summary"] == "私人角色卡敏感摘要")
    );
    fixture.close().await;
}

#[tokio::test]
async fn session_endpoints_show_owner_private_account_chat_runs_only() {
    use crate::api::ai::sessions::{
        AiSessionDetailQuery, AiSessionListQuery, get_ai_session, list_ai_sessions,
    };
    use crate::api::contract_tests::Fixture;
    use axum::body::to_bytes;
    use axum::http::StatusCode;

    let fixture = Fixture::new(false).await;
    let owner = fixture
        .state
        .db
        .create_user(nuono_runtime::db::NewUser {
            username: "private-session-owner".into(),
            email: None,
            password: "private-session-password".into(),
            role: "user".into(),
            status: "active".into(),
            email_verified: false,
        })
        .await
        .unwrap();
    let private_session = format!(
        "{}:context:1",
        nuono_app::agent::companion_scope_key(owner.id, "00000000-0000-4000-8000-000000000011")
    );
    let state_json = serde_json::json!({
        "context": {
            "account_chat": {
                "key": private_session,
                "system_prompt": "",
                "personal_context": null,
                "memory_scope": null,
                "assistant": true,
                "turn_id": null
            },
            "persona": null,
            "native": null,
            "bot_id": 0,
            "platform": nuono_app::agent::ACCOUNT_CHAT_PLATFORM,
            "message_type": "private",
            "user_id": owner.id,
            "group_id": null,
            "channel_id": null,
            "message_id": null,
            "raw_message": "owner private question",
            "content": "owner private question"
        },
        "messages": [],
        "pending": [],
        "steering": [],
        "rounds": 1,
        "tool_calls": 0,
        "tokens": 1,
        "active_ms": 1,
        "reply": "owner private reply"
    })
    .to_string();
    fixture
        .state
        .db
        .create_agent_run(nuono_app::agent::store::AgentRunRecord {
            id: "private-session-run".into(),
            parent_id: None,
            session_id: private_session.clone(),
            status: "completed".into(),
            state_json,
            approval_id: None,
            revision: 1,
        })
        .await
        .unwrap();

    let other_admin = nuono_runtime::auth::CallerIdentity::new(
        owner.id + 7,
        "other-admin",
        nuono_runtime::auth::Role::Admin,
    );
    let response = list_ai_sessions(
        State(fixture.state.clone()),
        Some(axum::extract::Extension(other_admin.clone())),
        Query(AiSessionListQuery {
            scope: None,
            limit: None,
        }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["data"].as_array().expect("session list").len(), 0);
    assert!(!String::from_utf8_lossy(&body).contains("owner private"));
    let hidden_detail = get_ai_session(
        State(fixture.state.clone()),
        Some(axum::extract::Extension(other_admin)),
        Path(private_session.clone()),
        Query(AiSessionDetailQuery { limit: Some(20) }),
    )
    .await
    .into_response();
    assert_eq!(hidden_detail.status(), StatusCode::NOT_FOUND);

    let owner_caller = nuono_runtime::auth::CallerIdentity::new(
        owner.id,
        "owner",
        nuono_runtime::auth::Role::Owner,
    );
    let owner_response = list_ai_sessions(
        State(fixture.state.clone()),
        Some(axum::extract::Extension(owner_caller.clone())),
        Query(AiSessionListQuery {
            scope: None,
            limit: None,
        }),
    )
    .await
    .into_response();
    assert_eq!(owner_response.status(), StatusCode::OK);
    let owner_body = to_bytes(owner_response.into_body(), usize::MAX)
        .await
        .unwrap();
    let owner_json: serde_json::Value = serde_json::from_slice(&owner_body).unwrap();
    let sessions = owner_json["data"].as_array().expect("session list");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session_id"], private_session);
    assert_eq!(sessions[0]["title"], "个人助手");
    assert_eq!(sessions[0]["scope"], "private");
    assert_eq!(sessions[0]["run_count"], 1);

    let detail = get_ai_session(
        State(fixture.state.clone()),
        Some(axum::extract::Extension(owner_caller)),
        Path(private_session),
        Query(AiSessionDetailQuery { limit: Some(20) }),
    )
    .await
    .into_response();
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_body = to_bytes(detail.into_body(), usize::MAX).await.unwrap();
    let detail_json: serde_json::Value = serde_json::from_slice(&detail_body).unwrap();
    assert_eq!(detail_json["data"]["title"], "个人助手");
    assert_eq!(detail_json["data"]["runs"][0]["id"], "private-session-run");
    fixture.close().await;
}
