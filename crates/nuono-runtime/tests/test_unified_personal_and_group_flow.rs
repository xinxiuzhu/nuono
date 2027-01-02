//! 阶段三端到端测试：Web 与 QQ 作为统一传输入口收口到「个人 / 群聊」两类会话，
//! 验证账号级个人对话接入热/冷记忆、只读工具、在线压缩沉淀、睡眠巩固与人格演化、隐私删除连带清理，
//! 以及多平台绑定私聊统一身份与群聊严格隔离。
use async_trait::async_trait;
use chrono::Utc;
use nuono_agent::{
    AgentContext, companion_scope_key,
    memory::MemoryPolicy,
    ports::{AgentConfiguration, ModelProviderFactory},
    runtime::AgentRuntime,
    sleep::SleepTrigger,
    store::{AgentMemoryRecord, MemoryTier},
    tool::BuiltinToolRegistry,
};
use nuono_app::{
    agent::ConversationKind,
    ai::{
        AiConfig, AiError, AiService, ChatRequest, ChatResponse, ChatStreamChunk, ChatToolCall,
        MessageRole, UsageInfo,
    },
    assistant::{AssistantTurn, TurnDelivery, TurnStatus},
    companion_data::{CompanionDeletion, DeletionKind},
    settings::AIConfig,
};
use nuono_runtime::{
    audit,
    db::{CreateAiModel, CreateAiProvider, Database, ModelCapability, ModelProfile, NewUser},
    test_support,
};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;

struct StaticConfig(RwLock<AIConfig>);

#[async_trait]
impl AgentConfiguration for StaticConfig {
    async fn ai_settings(&self) -> AIConfig {
        self.0.read().await.clone()
    }
}

#[derive(Default)]
struct ScriptedModel {
    requests: Mutex<Vec<ChatRequest>>,
    replies: Mutex<VecDeque<ChatResponse>>,
}

impl ScriptedModel {
    fn push_text(&self, content: impl Into<String>) {
        self.replies.lock().unwrap().push_back(ChatResponse {
            id: "unified-resp".into(),
            model: "fixture-model".into(),
            content: content.into(),
            reasoning: None,
            usage: UsageInfo {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                cached_input_tokens: None,
            },
            finish_reason: Some("stop".into()),
            tool_calls: Vec::new(),
            continuation: Vec::new(),
        });
    }

    fn push_tool_call(&self, name: &str, arguments: serde_json::Value) {
        self.replies.lock().unwrap().push_back(ChatResponse {
            id: "unified-tool".into(),
            model: "fixture-model".into(),
            content: String::new(),
            reasoning: None,
            usage: UsageInfo {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                cached_input_tokens: None,
            },
            finish_reason: Some("tool_calls".into()),
            tool_calls: vec![ChatToolCall {
                id: Some("call-1".into()),
                name: name.into(),
                arguments,
            }],
            continuation: Vec::new(),
        });
    }

    fn take_requests(&self) -> Vec<ChatRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

#[async_trait]
impl AiService for ScriptedModel {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, AiError> {
        self.requests.lock().unwrap().push(request);
        Ok(self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ChatResponse {
                id: "default-resp".into(),
                model: "fixture-model".into(),
                content: "收到".into(),
                reasoning: None,
                usage: UsageInfo {
                    prompt_tokens: 10,
                    completion_tokens: 5,
                    total_tokens: 15,
                    cached_input_tokens: None,
                },
                finish_reason: Some("stop".into()),
                tool_calls: Vec::new(),
                continuation: Vec::new(),
            }))
    }

    async fn chat_stream(
        &self,
        _: ChatRequest,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<ChatStreamChunk, AiError>>, AiError> {
        Err(AiError::Other("测试桩仅使用非流式接口".into()))
    }

    fn service_name(&self) -> &str {
        "unified-fixture"
    }
}

struct ScriptedFactory(Arc<ScriptedModel>);

impl ModelProviderFactory for ScriptedFactory {
    fn create(&self, _: &AiConfig) -> Result<Arc<dyn AiService>, AiError> {
        Ok(self.0.clone())
    }
}

async fn setup_runtime(
    db: &Database,
    context_window: Option<u32>,
) -> (AgentRuntime, Arc<ScriptedModel>) {
    let mut cfg = AIConfig {
        enabled: true,
        reply_enabled: true,
        provider: "fixture".into(),
        model: "fixture-model".into(),
        api_key: Some("fixture-key".into()),
        provider_health_fuse_enabled: false,
        agent_autonomy: "low_risk_tools".into(),
        agent_memory_enabled: true,
        agent_memory_auto_extract_enabled: true,
        agent_memory_policy: MemoryPolicy {
            sleep_enabled: true,
            persona_evolution_enabled: true,
            max_hot_memories_per_scope: 12,
            ..MemoryPolicy::default()
        },
        max_tokens: 512,
        ..AIConfig::default()
    };
    cfg.assistant.enabled = true;
    if let Some(window) = context_window {
        let provider = db
            .create_ai_provider(CreateAiProvider {
                name: "unified-fixture-provider",
                vendor: "openai",
                protocol: "openai_compatible",
                base_url: "https://fixture.local/v1",
                api_key: Some("fixture-key"),
                extra_headers: None,
            })
            .await
            .unwrap();
        let model = db
            .create_ai_model(CreateAiModel {
                provider_id: provider.id,
                name: "unified-fixture-model",
                model_id: "fixture-model",
                capability: ModelCapability::Chat,
                profile: ModelProfile {
                    supports_vision: false,
                    context_window: Some(window),
                    ..ModelProfile::default()
                },
            })
            .await
            .unwrap();
        cfg.chat_model_alias = format!("id:{}", model.id);
        cfg.judge_model_alias = format!("id:{}", model.id);
    }
    let config = Arc::new(StaticConfig(RwLock::new(cfg)));
    let model = Arc::new(ScriptedModel::default());
    let runtime = AgentRuntime::with_ports(
        Arc::new(db.clone()),
        config,
        Arc::new(ScriptedFactory(model.clone())),
        BuiltinToolRegistry::read_only(),
    );
    (runtime, model)
}

fn companion_turn(
    turn_id: &str,
    scope_key: &str,
    card_id: &str,
    prompt_snapshot: &str,
    text: &str,
) -> AssistantTurn {
    AssistantTurn {
        id: turn_id.into(),
        card_id: card_id.into(),
        scope_key: scope_key.into(),
        context_epoch: 1,
        prompt_snapshot: prompt_snapshot.into(),
        text: text.into(),
        status: TurnStatus::Running,
        failure: None,
        reply: None,
        delivery: TurnDelivery::None,
        retryable: false,
        retry_of: None,
        created_at: Utc::now(),
        control: false,
        compacted: false,
    }
}

fn bound_platform_private_ctx(
    platform: &str,
    bot_id: i64,
    user_id: i64,
    account_id: i64,
    text: &str,
) -> AgentContext {
    let mut ctx = AgentContext::from_runtime_event(
        bot_id,
        &json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": user_id,
            "message": text,
            "raw_message": text,
        }),
    )
    .unwrap();
    ctx.platform = platform.into();
    ctx.quota_account_id = Some(account_id);
    ctx
}

fn bound_group_ctx(user_id: i64, account_id: i64, group_id: i64, text: &str) -> AgentContext {
    let raw = format!("[CQ:at,qq=99] {text}");
    let mut ctx = AgentContext::from_runtime_event(
        99,
        &json!({
            "post_type": "message",
            "message_type": "group",
            "user_id": user_id,
            "group_id": group_id,
            "message": raw,
            "raw_message": raw,
        }),
    )
    .unwrap();
    ctx.quota_account_id = Some(account_id);
    ctx
}

#[tokio::test]
async fn web_personal_chat_uses_unified_memory_compaction_sleep_evolution_and_privacy_deletion() {
    let db = test_support::test_db(3).await;
    let user = db
        .create_user(NewUser {
            username: "unified-web-user".into(),
            email: None,
            password: "unified-test-password".into(),
            role: "user".into(),
            status: "active".into(),
            email_verified: true,
        })
        .await
        .unwrap();
    let card_id = "00000000-0000-4000-8000-000000000010";
    let scope_key = companion_scope_key(user.id, card_id);
    let immutable_prompt = "不可变核心设定：你是用户的专属私人助手小诺。";

    // 使用 2048 窗口，方便后续验证在线滚动压缩与压缩前冷记忆沉淀。
    let (runtime, model) = setup_runtime(&db, Some(2048)).await;

    // 预置一条冷记忆（不直接塞入提示词前缀，只能由 memory.read 按需召回）。
    let (cold_mem, _) = db
        .upsert_agent_memory(AgentMemoryRecord {
            scope_type: "user".into(),
            scope_key: scope_key.clone(),
            memory_key: "pref.coffee".into(),
            content: "平时最常点燕麦拿铁咖啡少冰".into(),
            tier: MemoryTier::Cold,
            tags_json: None,
            enabled: true,
            expires_at: None,
            actor: Some("test".into()),
        })
        .await
        .unwrap();

    // 1. 显式“记住：”在 Web/绑定个人对话中应写入热记忆，且 AgentContext 归类为 Personal。
    let t1 = companion_turn(
        "turn-1",
        &scope_key,
        card_id,
        immutable_prompt,
        "记住：我周末喜欢去爬山看日出",
    );
    let ctx1 = AgentContext::for_companion_turn(user.id, &t1);
    assert_eq!(ctx1.conversation_kind(), ConversationKind::Personal);
    assert_eq!(ctx1.account_card_id(), Some(card_id));
    model.push_text("好呀，记下你周末喜欢爬山看日出啦。");
    let reply1 = runtime
        .submit_text(ctx1.clone())
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    assert_eq!(reply1.content, "好呀，记下你周末喜欢爬山看日出啦。");
    let _ = model.take_requests();

    // 验证热记忆落库。
    let hot_after_t1 = db
        .list_hot_memories(&[("user".into(), scope_key.clone())], 20)
        .await
        .unwrap();
    assert!(
        hot_after_t1
            .iter()
            .any(|item| item.content.contains("周末喜欢去爬山看日出")),
        "显式“记住：”在个人助手对话中应写入热记忆"
    );

    // 2. 全局为 LowRiskTools 时，个人助手按统一风险等级放行只读 memory.read，不暴露需要审批的 memory.write。
    let t2 = companion_turn(
        "turn-2",
        &scope_key,
        card_id,
        immutable_prompt,
        "我平时常喝什么咖啡来着？",
    );
    let ctx2 = AgentContext::for_companion_turn(user.id, &t2);
    model.push_tool_call("memory.read", json!({"query": "咖啡", "tier": "cold"}));
    model.push_text("你平时最常点燕麦拿铁少冰。");
    let reply2 = runtime
        .submit_text(ctx2)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    assert_eq!(reply2.content, "你平时最常点燕麦拿铁少冰。");
    let reqs_t2 = model.take_requests();
    assert_eq!(reqs_t2.len(), 2);
    let first_sys = reqs_t2[0]
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        first_sys.contains("周末喜欢去爬山看日出"),
        "热记忆应常驻提示词前缀"
    );
    assert!(
        !first_sys.contains("燕麦拿铁咖啡少冰"),
        "冷记忆不应未经召回直接注入前缀"
    );
    let tool_names = reqs_t2[0]
        .tools
        .iter()
        .map(|t| t.name.as_str())
        .collect::<Vec<_>>();
    assert!(
        tool_names.contains(&"memory.read"),
        "LowRiskTools 下个人助手应暴露只读 memory.read，实际: {tool_names:?}"
    );
    assert!(
        !tool_names.contains(&"memory.write"),
        "LowRiskTools 下绝不能暴露 memory.write，实际: {tool_names:?}"
    );
    let tool_msg = reqs_t2[1]
        .messages
        .iter()
        .find(|m| m.role == MessageRole::Tool)
        .expect("第二轮应带回 memory.read 结果");
    assert!(
        tool_msg.content.contains("燕麦拿铁咖啡少冰"),
        "memory.read 返回内容应包含冷记忆，实际: {}",
        tool_msg.content
    );

    // 3. 在线上下文滚动压缩 + 压缩前冷记忆沉淀在 account_chat 个人对话上同样生效。
    let session_id = ctx1.session_id();
    for idx in 1..=10 {
        let role = if idx % 2 == 1 { "user" } else { "assistant" };
        let body = format!(
            "个人历史第{idx}轮_{}",
            "详细周末露营装备清单讨论".repeat(28)
        );
        db.save_ai_conversation(&session_id, role, &body)
            .await
            .unwrap();
    }
    let t3 = companion_turn(
        "turn-3",
        &scope_key,
        card_id,
        immutable_prompt,
        "帮我梳理一下露营清单",
    );
    let ctx3 = AgentContext::for_companion_turn(user.id, &t3);
    model.push_text(
        r#"{"summary":"前面多轮讨论了轻量化露营帐篷与保温睡袋选型。","memories":[{"key":"hobby.camping","content":"计划添置超轻双人帐篷与羽绒睡袋"}]}"#,
    );
    model.push_text("已经按前面讨论帮你整理好了露营清单。");
    let reply3 = runtime
        .submit_text(ctx3)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    assert_eq!(reply3.content, "已经按前面讨论帮你整理好了露营清单。");
    let _ = model.take_requests();

    assert!(
        db.session_summary(&session_id).await.unwrap().is_some(),
        "个人助手超窗后应生成滚动摘要"
    );
    let all_mems = db
        .list_agent_memories_for_scopes(&[("user".into(), scope_key.clone())], 30)
        .await
        .unwrap();
    assert!(
        all_mems
            .iter()
            .any(|m| m.memory_key == "hobby.camping" && m.tier == "cold"),
        "个人助手压缩前应自动沉淀冷记忆"
    );

    // 4. 睡眠整理覆盖账号级个人卡作用域：晋升冷记忆 + 生成按角色卡隔离的人格演化层 + 审计脱敏。
    model.push_text(
        json!({
            "promote_ids": [cold_mem.id],
            "demote_ids": [],
            "upserts": [],
            "persona_evolution": {
                "notes": "回复节奏保持简洁利落，聊户外和咖啡时语气更轻松自然。",
                "reason": "用户多次聊起爬山、露营与咖啡偏好"
            }
        })
        .to_string(),
    );
    let sleep_res = runtime
        .sleep_consolidate(SleepTrigger::Manual)
        .await
        .unwrap();
    assert_eq!(sleep_res.status, "consolidated");
    assert_eq!(sleep_res.promoted, 1);
    assert!(sleep_res.evolution_updated);

    let evo = db
        .agent_persona_evolution(card_id, "user", &scope_key)
        .await
        .unwrap()
        .expect("个人角色卡应已生成人格演化记录");
    assert!(evo.notes.contains("简洁利落"));

    // 审计事件中个人作用域键必须脱敏为 "[private]"。
    let events = audit::get_event_logs(&db, 50).await.unwrap();
    let sleep_audit = events
        .iter()
        .find(|e| e.event_type == "agent.sleep_consolidated")
        .expect("应写入 agent.sleep_consolidated 审计事件");
    let raw_audit_data = sleep_audit.data.as_deref().unwrap_or_default();
    let payload: serde_json::Value = serde_json::from_str(raw_audit_data).unwrap();
    assert_eq!(
        payload
            .pointer("/scope/scope_key")
            .and_then(serde_json::Value::as_str),
        Some("[private]"),
        "账号级个人作用域在审计日志中必须脱敏，实际: {raw_audit_data}"
    );
    assert!(
        !raw_audit_data.contains(&scope_key),
        "审计日志不得泄露原始 account-chat 作用域键"
    );

    // 下一轮对话系统提示词应同时包含不可变核心设定、演化层备注以及晋升后的热记忆。
    let t4 = companion_turn("turn-4", &scope_key, card_id, immutable_prompt, "早安");
    let ctx4 = AgentContext::for_companion_turn(user.id, &t4);
    model.push_text("早安，今天想喝燕麦拿铁还是去走走？");
    let _ = runtime
        .submit_text(ctx4)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let reqs_t4 = model.take_requests();
    let main_req_t4 = reqs_t4.last().expect("应至少发起一次主对话请求");
    let sys_t4 = main_req_t4
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let core_pos = sys_t4.find(immutable_prompt).expect("应保留不可变核心设定");
    let evo_pos = sys_t4
        .find("回复节奏保持简洁利落")
        .expect("应注入个人角色卡演化层");
    assert!(core_pos < evo_pos, "演化层应位于不可变核心设定之后");
    assert!(
        sys_t4.contains("燕麦拿铁咖啡少冰"),
        "睡眠晋升后的热记忆应出现在下一轮前缀"
    );

    // 5. 隐私删除（DeletionKind::All）应连带物理清理滚动摘要、人格演化层与全部记忆。
    db.apply_companion_deletion(&CompanionDeletion {
        id: "00000000-0000-4000-8000-000000000099".into(),
        user_id: user.id,
        scope_keys: vec![scope_key.clone()],
        through: Utc::now() + chrono::Duration::seconds(5),
        kind: DeletionKind::All,
    })
    .await
    .unwrap();
    assert!(
        db.session_summary(&session_id).await.unwrap().is_none(),
        "隐私全清应物理删除会话滚动摘要"
    );
    assert!(
        db.agent_persona_evolution(card_id, "user", &scope_key)
            .await
            .unwrap()
            .is_none(),
        "隐私全清应物理删除个人角色卡演化层"
    );
    assert!(
        db.list_agent_memories_for_scopes(&[("user".into(), scope_key.clone())], 30)
            .await
            .unwrap()
            .is_empty(),
        "隐私全清应物理删除个人作用域全部记忆"
    );
}

#[tokio::test]
async fn bound_external_direct_chats_unify_identity_across_platforms_while_group_stays_isolated() {
    let db = test_support::test_db(2).await;
    let (runtime, model) = setup_runtime(&db, None).await;

    let onebot_dm = bound_platform_private_ctx(
        "onebot",
        101,
        88001,
        42,
        "记住：我是跨平台统一账号用户，偏爱 Rust 系统编程",
    );
    let qq_official_dm =
        bound_platform_private_ctx("qq_official", 202, 99002, 42, "我偏爱什么编程语言？");
    let same_user_group = bound_group_ctx(88001, 42, 777001, "群里聊一下大家喜欢的语言");

    // 身份归一化校验：跨平台同账号私聊共享 user_scope_key 与 base_session_id；群聊保持独立 Group。
    assert_eq!(onebot_dm.conversation_kind(), ConversationKind::Personal);
    assert_eq!(
        qq_official_dm.conversation_kind(),
        ConversationKind::Personal
    );
    assert_eq!(same_user_group.conversation_kind(), ConversationKind::Group);
    assert_eq!(onebot_dm.user_scope_key(), "account:42");
    assert_eq!(qq_official_dm.user_scope_key(), "account:42");
    assert_eq!(onebot_dm.base_session_id(), "account-direct:42");
    assert_eq!(qq_official_dm.base_session_id(), "account-direct:42");

    // 在 OneBot 私聊写入热记忆。
    model.push_text("记下了，你偏爱 Rust 系统编程。");
    let _ = runtime
        .submit_text(onebot_dm)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let _ = model.take_requests();

    // 切换到 QQ 官方私聊（同账号 ID 42），应直接共享同一份个人热记忆与历史会话。
    model.push_text("你偏爱 Rust 系统编程。");
    let _ = runtime
        .submit_text(qq_official_dm)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let qq_reqs = model.take_requests();
    let qq_sys = qq_reqs[0]
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        qq_sys.contains("偏爱 Rust 系统编程"),
        "绑定同一账号的跨平台私聊应共享个人热记忆"
    );
    assert!(
        qq_reqs[0]
            .messages
            .iter()
            .any(|m| m.role == MessageRole::Assistant && m.content.contains("记下了")),
        "绑定同一账号的跨平台私聊应共享连续对话历史"
    );

    // 同一用户在群聊中发言，绝对不能泄露其个人热记忆。
    model.push_text("大家各有所爱呀。");
    let _ = runtime
        .submit_text(same_user_group)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let group_reqs = model.take_requests();
    let group_sys = group_reqs[0]
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !group_sys.contains("偏爱 Rust 系统编程"),
        "群聊绝不可读取或泄露发言者的个人热记忆"
    );
}
