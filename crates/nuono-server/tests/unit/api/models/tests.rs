use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    routing::{get, post},
};
use nuono_runtime::{
    config::{ConfigManager, NuonoConfig},
    db::RuntimeConfigPatch,
};
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn harness() -> (Router, ModelState, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("nuono.toml");
    std::fs::write(&path, toml::to_string(&NuonoConfig::default()).unwrap()).unwrap();
    let db = nuono_runtime::test_support::test_db(3).await;
    let config = Arc::new(ConfigManager::load(Some(path)).await.unwrap());
    config.attach_database(db.clone()).await.unwrap();
    let state = ModelState { db, config };
    let app = Router::new()
        .route("/providers", get(list_providers).post(create_provider))
        .route(
            "/providers/{id}",
            get(get_provider)
                .put(update_provider)
                .delete(delete_provider),
        )
        .route("/providers/{id}/fetch", post(fetch_saved_provider_models))
        .route("/", get(list_models).post(create_model))
        .route(
            "/{id}",
            get(get_model).put(update_model).delete(delete_model),
        )
        .route("/{id}/test", post(test_model))
        .route("/fetch", post(fetch_provider_models))
        .with_state(state.clone());
    (app, state, root)
}

async fn request(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn provider_payload(enabled: bool) -> Value {
    json!({
        "name": "DeepSeek 官方",
        "vendor": "deepseek",
        "protocol": "openai_compatible",
        "base_url": "https://example.invalid/v1",
        "api_key": "fixture-private-secret",
        "enabled": enabled
    })
}

fn model_payload(provider_id: i64, capability: &str, enabled: bool) -> Value {
    json!({
        "provider_id": provider_id.to_string(),
        "name": format!("fixture-{capability}"),
        "model_id": format!("model-{capability}"),
        "capability": capability,
        "enabled": enabled
    })
}

#[tokio::test]
async fn discovery_reuses_only_the_selected_providers_key_at_its_saved_endpoint() {
    let (app, state, _root) = harness().await;
    let (_, created) = request(&app, "POST", "/providers", provider_payload(true)).await;
    let pid = created["data"]["id"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();
    let base = "https://example.invalid/v1";
    let mut payload = FetchModelsPayload {
        base_url: base.into(),
        api_key: None,
        provider_id: Some(pid),
        protocol: None,
    };
    assert_eq!(
        resolve_discovery_key(&state.db, &payload, base)
            .await
            .unwrap(),
        (
            "fixture-private-secret".to_owned(),
            Some("openai_compatible".to_owned())
        )
    );
    assert!(
        resolve_discovery_key(&state.db, &payload, "https://other.invalid/v1")
            .await
            .is_err()
    );
    payload.api_key = Some("fixt****cret".into());
    assert!(
        resolve_discovery_key(&state.db, &payload, "https://other.invalid/v1")
            .await
            .is_err()
    );
    payload.api_key = Some("  explicitly-entered-key  ".into());
    assert_eq!(
        resolve_discovery_key(&state.db, &payload, "https://other.invalid/v1")
            .await
            .unwrap(),
        ("explicitly-entered-key".to_owned(), None)
    );
    payload.api_key = None;
    payload.provider_id = Some(i64::MAX);
    assert!(matches!(
        resolve_discovery_key(&state.db, &payload, base).await,
        Err(NuonoError::NotFound(_))
    ));
    let (status, body) = request(
        &app,
        "POST",
        "/fetch",
        json!({"base_url":"http://127.0.0.1/v1","provider_id":pid.to_string()}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.to_string().contains("fixture-private-secret"));
    state.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn local_http_provider_without_api_key_can_fetch_models_without_auth_header() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        let req_text = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
        assert!(req_text.starts_with("get /v1/models "));
        assert!(!req_text.contains("authorization:"));
        let body = r#"{"object":"list","data":[{"id":"embeddinggemma-2-Q8_0.gguf"}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
    });

    let (app, state, _root) = harness().await;
    let (status, created) = request(
        &app,
        "POST",
        "/providers",
        json!({
            "name": "本地 llama-server",
            "vendor": "custom",
            "protocol": "openai_compatible",
            "base_url": format!("http://{addr}/v1"),
            "enabled": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let pid = created["data"]["id"].as_str().unwrap();

    let (status, fetched) = request(
        &app,
        "POST",
        &format!("/providers/{pid}/fetch"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["data"][0]["id"], "embeddinggemma-2-Q8_0.gguf");
    server.await.unwrap();
    state.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn provider_and_model_routes_enforce_capabilities_filtering_and_conflicts() {
    let (app, state, _root) = harness().await;
    let (status, created_p) = request(&app, "POST", "/providers", provider_payload(true)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!created_p.to_string().contains("fixture-private-secret"));
    let pid = created_p["data"]["id"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();

    let (status, created_chat) =
        request(&app, "POST", "/", model_payload(pid, "chat", false)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created_chat["data"]["capability"], "chat");
    assert_eq!(created_chat["data"]["enabled"], false);
    assert_eq!(created_chat["data"]["provider_name"], "DeepSeek 官方");
    let chat_id = created_chat["data"]["id"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();

    let (status, created_embed) =
        request(&app, "POST", "/", model_payload(pid, "embedding", true)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created_embed["data"]["capability"], "embedding");

    // 按 capability 查询仅返回对应类型。
    let (status, only_embed) = request(&app, "GET", "/?capability=embedding", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(only_embed["data"].as_array().unwrap().len(), 1);
    assert_eq!(only_embed["data"][0]["capability"], "embedding");

    // 非法能力枚举返回 400。
    assert_eq!(
        request(
            &app,
            "PUT",
            &format!("/{chat_id}"),
            json!({"capability":"invalid"})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        request(&app, "PUT", &format!("/{chat_id}"), json!({"enabled":true}))
            .await
            .0,
        StatusCode::OK
    );

    // 绑定为对话槽位后，禁用或删除模型均返回 409。
    state
        .config
        .update_patch(RuntimeConfigPatch {
            settings: json!({"ai":{"chat_model_alias":format!("id:{chat_id}")}}),
            secrets: vec![],
        })
        .await
        .unwrap();
    for (method, body) in [("DELETE", Value::Null), ("PUT", json!({"enabled":false}))] {
        let (status, body) = request(&app, method, &format!("/{chat_id}"), body).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["success"], false);
    }

    // 渠道下仍有模型时拒绝删除渠道。
    assert_eq!(
        request(&app, "DELETE", &format!("/providers/{pid}"), Value::Null)
            .await
            .0,
        StatusCode::CONFLICT
    );
    state.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn transactional_storage_failure_is_500_without_a_partial_model_or_secret_leak() {
    let (app, state, _root) = harness().await;
    let (_, created_p) = request(&app, "POST", "/providers", provider_payload(true)).await;
    let pid = created_p["data"]["id"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();
    let sql = if state.db.backend() == sea_orm::DbBackend::Postgres {
        "CREATE FUNCTION fail_api_settings() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.key = 'runtime.settings.v1' THEN RAISE EXCEPTION 'fixture-private-secret'; END IF; RETURN NEW; END; $$; CREATE TRIGGER reject_api_settings BEFORE UPDATE ON nuono_global_configs FOR EACH ROW EXECUTE FUNCTION fail_api_settings()"
    } else {
        "CREATE TRIGGER reject_api_settings BEFORE UPDATE ON nuono_global_configs WHEN NEW.key = 'runtime.settings.v1' BEGIN SELECT RAISE(ABORT, 'fixture-private-secret'); END"
    };
    state.db.orm().execute_unprepared(sql).await.unwrap();
    let (status, body) = request(&app, "POST", "/", model_payload(pid, "chat", true)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["success"], false);
    assert!(body["data"].is_null());
    assert!(!body.to_string().contains("fixture-private-secret"));
    assert!(state.db.list_ai_models().await.unwrap().is_empty());
    state.db.shutdown().await.unwrap();
}

#[test]
fn parse_remote_model_list_handles_openai_anthropic_and_gemini() {
    let openai =
        parse_remote_model_list(r#"{"data":[{"id":"gpt-4o-mini"}]}"#, "openai_compatible").unwrap();
    assert_eq!(openai.len(), 1);
    assert_eq!(openai[0].id, "gpt-4o-mini");

    let anthropic = parse_remote_model_list(
        r#"{"data":[{"id":"claude-sonnet-4-20250514","display_name":"Claude Sonnet 4"}]}"#,
        "anthropic",
    )
    .unwrap();
    assert_eq!(anthropic[0].id, "claude-sonnet-4-20250514");
    assert_eq!(anthropic[0].name, "Claude Sonnet 4");

    let gemini = parse_remote_model_list(
        r#"{"models":[{"name":"models/gemini-2.5-flash","displayName":"Gemini 2.5 Flash"}]}"#,
        "gemini",
    )
    .unwrap();
    assert_eq!(gemini[0].id, "gemini-2.5-flash");
    assert_eq!(gemini[0].name, "Gemini 2.5 Flash");
}
