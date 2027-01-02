use super::*;
use nuono_app::agent::store::{AgentMemoryRecord, MemoryTier};

#[tokio::test]
async fn assistant_memories_enforce_admin_switch_grant_and_owner_isolation() {
    let f = Fixture::new(true).await;
    let owner = f.session("mem-owner", "owner").await;
    let alice = f.session("mem-alice", "user").await;
    let bob = f.session("mem-bob", "user").await;

    // 1. 默认情况下 allow_user_memory_management 为 false：普通用户全部 403，站长本人可用。
    let (status, view) = f.authenticated("/api/assistant", &alice).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["data"]["allow_user_memory_management"], false);

    assert_eq!(
        f.authenticated("/api/assistant/memories", &alice).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.authenticated_json(
            "POST",
            "/api/assistant/memories",
            &alice,
            json!({"memory_key": "pref", "content": "like tea"}),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // 站长本人即使未开启普通用户开关，也能管理自己角色卡的私有记忆。
    let (status, owner_created) = f
        .authenticated_json(
            "POST",
            "/api/assistant/memories",
            &owner,
            json!({"memory_key": "owner_secret", "content": "站长自己的偏好"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{owner_created}");
    let owner_mem_id = owner_created["data"]["id"].as_str().unwrap().to_owned();

    // 2. 开启 allow_user_memory_management 且开启助手，同时要求授权（require_grant = true）。
    let (status, settings) = f
        .authenticated_json(
            "PUT",
            "/api/assistant/settings",
            &owner,
            json!({
                "enabled": true,
                "require_grant": true,
                "allow_user_custom_cards": false,
                "allow_user_memory_management": true,
                "daily_limit": 20,
                "raw_retention_days": 7
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    assert_eq!(settings["data"]["allow_user_memory_management"], true);

    let (status, view) = f.authenticated("/api/assistant", &alice).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["data"]["allow_user_memory_management"], true);

    // 未获站长授权使用助手的普通用户，仍不能访问个人记忆管理接口。
    assert_eq!(
        f.authenticated("/api/assistant/memories", &alice).await.0,
        StatusCode::FORBIDDEN
    );

    // 3. 给 Alice 与 Bob 授予助手使用权限。
    let alice_user = f
        .state
        .db
        .find_user_by_username("mem-alice")
        .await
        .unwrap()
        .unwrap();
    let bob_user = f
        .state
        .db
        .find_user_by_username("mem-bob")
        .await
        .unwrap()
        .unwrap();
    let until = chrono::Utc::now() + chrono::Duration::days(7);
    for account_id in [alice_user.id, bob_user.id] {
        f.state
            .db
            .set_assistant_grant(account_id, Some((until, 20)))
            .await
            .unwrap();
    }

    // 预置一条全站 global 记忆，确保既不出现在列表里，也不可通过 /api/assistant/memories 按 ID 读取或篡改。
    let (global_mem, _) = f
        .state
        .db
        .upsert_agent_memory(AgentMemoryRecord {
            scope_type: "global".into(),
            scope_key: "global".into(),
            memory_key: "site_rule".into(),
            content: "全站公共记忆".into(),
            tier: MemoryTier::Hot,
            tags_json: None,
            enabled: true,
            expires_at: None,
            actor: None,
        })
        .await
        .unwrap();

    // 4. Alice 试图在请求体注入 scope_type/scope_key 会被 deny_unknown_fields 拒绝。
    let (status, _) = f
        .authenticated_json(
            "POST",
            "/api/assistant/memories",
            &alice,
            json!({
                "scope_type": "global",
                "scope_key": "global",
                "memory_key": "hack",
                "content": "should fail"
            }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 5. Alice 正常创建、查看、编辑、置顶和删除自己的私有角色卡记忆。
    let (status, created) = f
        .authenticated_json(
            "POST",
            "/api/assistant/memories",
            &alice,
            json!({
                "memory_key": "drink",
                "content": "喜欢伯爵红茶",
                "tier": "cold",
                "tags": ["饮品", "饮品", "日常"]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let alice_mem_id = created["data"]["id"].as_str().unwrap().to_owned();
    let alice_card_id = created["data"]["card_id"].as_str().unwrap().to_owned();
    assert_eq!(created["data"]["tier"], "cold");
    assert_eq!(created["data"]["tags"], json!(["饮品", "日常"]));

    // GET 列表带 Cache-Control: no-store，且只返回自己的该角色卡记忆（不含 global 与 owner 记忆）。
    let response = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/assistant/memories")
                .header("authorization", format!("Bearer {alice}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    let items = body["data"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], alice_mem_id);
    assert_eq!(items[0]["content"], "喜欢伯爵红茶");

    // 编辑与置顶
    let (status, updated) = f
        .authenticated_json(
            "PUT",
            &format!("/api/assistant/memories/{alice_mem_id}"),
            &alice,
            json!({"content": "改喝乌龙茶", "tier": "hot"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["content"], "改喝乌龙茶");
    assert_eq!(updated["data"]["tier"], "hot");

    let (status, pinned) = f
        .authenticated_json(
            "PATCH",
            &format!("/api/assistant/memories/{alice_mem_id}/pin"),
            &alice,
            json!({"pinned": true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pinned}");
    assert_eq!(pinned["data"]["pinned"], true);

    // 6. 跨账号与公共记忆严格隔离：Bob 与站长 Owner 都无法通过 /api/assistant/memories 碰 Alice 的私有记忆。
    for token in [&bob, &owner] {
        assert_eq!(
            f.authenticated(&format!("/api/assistant/memories/{alice_mem_id}"), token)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            f.authenticated(
                &format!("/api/assistant/memories?card_id={alice_card_id}"),
                token
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            f.authenticated_json(
                "PUT",
                &format!("/api/assistant/memories/{alice_mem_id}"),
                token,
                json!({"content": "越权修改"}),
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            f.authenticated_json(
                "PATCH",
                &format!("/api/assistant/memories/{alice_mem_id}/pin"),
                token,
                json!({"pinned": false}),
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            f.authenticated_json(
                "DELETE",
                &format!("/api/assistant/memories/{alice_mem_id}"),
                token,
                json!({}),
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }

    // Alice 也不能碰全站 global 记忆或站长私有记忆。
    for foreign_id in [global_mem.id.to_string(), owner_mem_id] {
        assert_eq!(
            f.authenticated(&format!("/api/assistant/memories/{foreign_id}"), &alice)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            f.authenticated_json(
                "PUT",
                &format!("/api/assistant/memories/{foreign_id}"),
                &alice,
                json!({"content": "越权修改"}),
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            f.authenticated_json(
                "DELETE",
                &format!("/api/assistant/memories/{foreign_id}"),
                &alice,
                json!({}),
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }

    // 7. Alice 删除自己的记忆后，列表为空且再次读取返回 404。
    let (status, _) = f
        .authenticated_json(
            "DELETE",
            &format!("/api/assistant/memories/{alice_mem_id}"),
            &alice,
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.authenticated(&format!("/api/assistant/memories/{alice_mem_id}"), &alice)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (status, after) = f.authenticated("/api/assistant/memories", &alice).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["data"].as_array().unwrap().len(), 0);

    f.close().await;
}
