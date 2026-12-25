//! 阶段一端到端测试：个人/群记忆严格隔离、热记忆常驻与冷记忆按需检索、在线滚动压缩与压缩前记忆沉淀、超窗应急重试。
use async_trait::async_trait;
use nuono_agent::{
    AgentContext,
    ports::{AgentConfiguration, ModelProviderFactory},
    runtime::AgentRuntime,
    store::{AgentMemoryRecord, MemoryTier},
    tool::{AgentToolContext, BuiltinToolRegistry},
};
use nuono_app::{
    ai::{
        AiConfig, AiError, AiService, ChatRequest, ChatResponse, ChatStreamChunk, ChatToolCall,
        MessageRole, UsageInfo,
    },
    settings::AIConfig,
};
use nuono_runtime::{
    NuonoError,
    db::{CreateAiModel, CreateAiProvider, Database, ModelCapability, ModelProfile},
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

type ScriptedReply = Result<ChatResponse, AiError>;

#[derive(Default)]
struct ScriptedModel {
    requests: Mutex<Vec<ChatRequest>>,
    replies: Mutex<VecDeque<ScriptedReply>>,
}

impl ScriptedModel {
    fn push_text(&self, content: &str) {
        self.replies.lock().unwrap().push_back(Ok(ChatResponse {
            id: "resp".into(),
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
        }));
    }

    fn push_tool_call(&self, name: &str, arguments: serde_json::Value) {
        self.replies.lock().unwrap().push_back(Ok(ChatResponse {
            id: "resp-tool".into(),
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
        }));
    }

    fn push_error(&self, error: AiError) {
        self.replies.lock().unwrap().push_back(Err(error));
    }

    fn take_requests(&self) -> Vec<ChatRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

#[async_trait]
impl AiService for ScriptedModel {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, AiError> {
        self.requests.lock().unwrap().push(request);
        self.replies.lock().unwrap().pop_front().unwrap_or_else(|| {
            Ok(ChatResponse {
                id: "default-resp".into(),
                model: "fixture-model".into(),
                content: "默认回复".into(),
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
            })
        })
    }

    async fn chat_stream(
        &self,
        _: ChatRequest,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<ChatStreamChunk, AiError>>, AiError> {
        Err(AiError::Other("测试桩仅使用非流式接口".into()))
    }

    fn service_name(&self) -> &str {
        "scripted-fixture"
    }
}

struct ScriptedFactory(Arc<ScriptedModel>);

impl ModelProviderFactory for ScriptedFactory {
    fn create(&self, _: &AiConfig) -> Result<Arc<dyn AiService>, AiError> {
        Ok(self.0.clone())
    }
}

fn private_ctx(user_id: i64, text: &str) -> AgentContext {
    AgentContext::from_runtime_event(
        99,
        &json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": user_id,
            "message": text,
            "raw_message": text,
        }),
    )
    .unwrap()
}

fn group_ctx(user_id: i64, group_id: i64, text: &str) -> AgentContext {
    let raw = format!("[CQ:at,qq=99] {text}");
    AgentContext::from_runtime_event(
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
    .unwrap()
}

async fn setup_runtime(
    db: &Database,
    autonomy: &str,
    context_window: Option<u32>,
) -> (AgentRuntime, Arc<ScriptedModel>) {
    let mut cfg = AIConfig {
        enabled: true,
        reply_enabled: true,
        provider: "fixture".into(),
        model: "fixture-model".into(),
        api_key: Some("fixture-key".into()),
        provider_health_fuse_enabled: false,
        agent_autonomy: autonomy.into(),
        agent_memory_enabled: true,
        agent_memory_auto_extract_enabled: true,
        max_tokens: 512,
        ..AIConfig::default()
    };
    if let Some(window) = context_window {
        let provider = db
            .create_ai_provider(CreateAiProvider {
                name: "compact-fixture-provider",
                vendor: "openai",
                protocol: "openai_compatible",
                base_url: "https://example.invalid/v1",
                api_key: Some("fixture-key"),
                extra_headers: None,
            })
            .await
            .unwrap();
        let model = db
            .create_ai_model(CreateAiModel {
                provider_id: provider.id,
                name: "compact-fixture-model",
                model_id: "fixture-small",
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
    let model = Arc::new(ScriptedModel::default());
    let runtime = AgentRuntime::with_ports(
        Arc::new(db.clone()),
        Arc::new(StaticConfig(RwLock::new(cfg))),
        Arc::new(ScriptedFactory(model.clone())),
        BuiltinToolRegistry::read_only(),
    );
    (runtime, model)
}

#[tokio::test]
async fn group_and_personal_memories_are_strictly_isolated() {
    let db = test_support::test_db(3).await;
    let (runtime, model) = setup_runtime(&db, "low_risk_tools", None).await;
    let personal = private_ctx(1001, "早上好");
    let group = group_ctx(1001, 5001, "群里打个招呼");

    // 分别写入个人热记忆、群热记忆和全局热记忆。
    db.upsert_agent_memory(AgentMemoryRecord {
        scope_type: "user".into(),
        scope_key: personal.user_scope_key(),
        memory_key: "personal.secret".into(),
        content: "PRIVATE_OOLONG_PREFERENCE".into(),
        tier: MemoryTier::Hot,
        tags_json: None,
        enabled: true,
        expires_at: None,
        actor: None,
    })
    .await
    .unwrap();
    db.upsert_agent_memory(AgentMemoryRecord {
        scope_type: "group".into(),
        scope_key: group.group_scope_key().unwrap(),
        memory_key: "group.rule".into(),
        content: "GROUP_FRIDAY_SYNC".into(),
        tier: MemoryTier::Hot,
        tags_json: None,
        enabled: true,
        expires_at: None,
        actor: None,
    })
    .await
    .unwrap();

    // 1. 群聊只读到群热记忆，绝不泄露发言人的私聊个人记忆。
    model.push_text("群聊回复");
    runtime
        .submit_text(group.clone())
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let group_req = model.take_requests().pop().unwrap();
    let group_system: String = group_req
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(group_system.contains("GROUP_FRIDAY_SYNC"));
    assert!(
        !group_system.contains("PRIVATE_OOLONG_PREFERENCE"),
        "群聊上下文绝不能泄露用户的私聊个人记忆"
    );

    // 2. 私聊只读到个人热记忆，不串入群热记忆。
    model.push_text("私聊回复");
    runtime
        .submit_text(personal.clone())
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let personal_req = model.take_requests().pop().unwrap();
    let personal_system: String = personal_req
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(personal_system.contains("PRIVATE_OOLONG_PREFERENCE"));
    assert!(!personal_system.contains("GROUP_FRIDAY_SYNC"));

    // 3. 群里显式“记住：...”写入群作用域且为热记忆，不污染用户私聊域。
    model.push_text("记下了");
    let group_remember = group_ctx(1001, 5001, "记住：周六下午三点群内联机");
    runtime
        .submit_text(group_remember)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let group_memories = db
        .list_hot_memories(&[("group".into(), group.group_scope_key().unwrap())], 20)
        .await
        .unwrap();
    assert!(
        group_memories
            .iter()
            .any(|m| m.content.contains("周六下午三点群内联机") && m.tier == "hot")
    );
    let user_memories = db
        .list_agent_memories(
            Some("user"),
            Some(&personal.user_scope_key()),
            None,
            false,
            20,
        )
        .await
        .unwrap();
    assert!(
        !user_memories
            .iter()
            .any(|m| m.content.contains("周六下午三点群内联机"))
    );

    // 4. 群聊中记忆工具尝试越权访问 user 作用域应直接被拒绝。
    let tools = BuiltinToolRegistry::read_only();
    let err = tools
        .get("memory.read")
        .unwrap()
        .call(
            AgentToolContext::with_db(group.clone(), db.clone()),
            json!({"scope_type": "user", "scope_key": personal.user_scope_key()}),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, NuonoError::PermissionDenied(_)));
}

#[tokio::test]
async fn hot_memory_is_injected_directly_while_cold_memory_is_recalled_on_demand() {
    let db = test_support::test_db(3).await;
    let (runtime, model) = setup_runtime(&db, "low_risk_tools", None).await;
    let ctx = private_ctx(2002, "早安呀");

    db.upsert_agent_memory(AgentMemoryRecord {
        scope_type: "user".into(),
        scope_key: ctx.user_scope_key(),
        memory_key: "core.profile".into(),
        content: "HOT_CORE_PROFILE".into(),
        tier: MemoryTier::Hot,
        tags_json: None,
        enabled: true,
        expires_at: None,
        actor: None,
    })
    .await
    .unwrap();
    db.upsert_agent_memory(AgentMemoryRecord {
        scope_type: "user".into(),
        scope_key: ctx.user_scope_key(),
        memory_key: "archive.book".into(),
        content: "COLD_ARCHIVE_RUST_BOOK_DETAILS".into(),
        tier: MemoryTier::Cold,
        tags_json: None,
        enabled: true,
        expires_at: None,
        actor: None,
    })
    .await
    .unwrap();

    // 第一轮模型先不查冷记忆直接回复：确认前缀只有热记忆，绝不自动塞冷记忆。
    model.push_text("早安！");
    runtime
        .submit_text(ctx.clone())
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let first_req = model.take_requests().pop().unwrap();
    let system_text: String = first_req
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(system_text.contains("HOT_CORE_PROFILE"));
    assert!(
        !system_text.contains("COLD_ARCHIVE_RUST_BOOK_DETAILS"),
        "冷记忆不应每句自动注入前缀"
    );

    // 第二轮模型主动调用 memory.read 按需检索冷记忆，再给出最终回复。
    model.push_tool_call("memory.read", json!({"query": "RUST_BOOK", "tier": "cold"}));
    model.push_text("我查到了之前的冷记忆记录");
    let ask = private_ctx(2002, "我以前记过哪本 Rust 书？");
    let reply = runtime
        .submit_text(ask)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    assert_eq!(reply.content, "我查到了之前的冷记忆记录");
    let reqs = model.take_requests();
    assert_eq!(reqs.len(), 2);
    let tool_msg = reqs[1]
        .messages
        .iter()
        .find(|m| m.role == MessageRole::Tool)
        .expect("第二轮应带回 memory.read 工具结果");
    assert!(tool_msg.content.contains("COLD_ARCHIVE_RUST_BOOK_DETAILS"));
    assert!(!tool_msg.content.contains("HOT_CORE_PROFILE"));
}

#[tokio::test]
async fn online_compaction_rolls_summary_flushes_cold_memories_and_advances_cursor() {
    let db = test_support::test_db(3).await;
    // 使用 2048 窗口，输入上限约 1536，75% 压缩触发线约 1152 tokens。
    let (runtime, model) = setup_runtime(&db, "reply_only", Some(2048)).await;
    let ctx = private_ctx(3003, "现在总结一下下一步计划");
    let session_id = ctx.session_id();

    // 写入 10 条较长历史消息（每条约 165 tokens），总计超过 1650 tokens 必然触发压缩，压缩后保留 6 条正好放进窗口。
    for idx in 1..=10 {
        let role = if idx % 2 == 1 { "user" } else { "assistant" };
        let body = format!("历史第{idx}条标记_{}", "详细技术讨论内容".repeat(30));
        db.save_ai_conversation(&session_id, role, &body)
            .await
            .unwrap();
    }
    let all_before = db.recent_ai_conversations(&session_id, 50).await.unwrap();
    assert_eq!(all_before.len(), 10);
    let expected_cursor = all_before[3].id; // 保留最近 6 条（索引 4..10），压缩前 4 条（索引 0..4）

    // 第 1 次模型请求：在线滚动压缩 + 压缩前记忆沉淀。
    model.push_text(
        r#"{"summary":"前四轮确认了使用 Rust 与 SQLite 双端存储架构。","memories":[{"key":"arch.storage","content":"项目同时支持 PostgreSQL 和 SQLite 持久化"}]}"#,
    );
    // 第 2 次模型请求：主力对话回复。
    model.push_text("好的，我们继续推进架构实施。");

    let reply = runtime
        .submit_text(ctx.clone())
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    assert_eq!(reply.content, "好的，我们继续推进架构实施。");

    let reqs = model.take_requests();
    assert_eq!(reqs.len(), 2, "应先调用一次压缩模型，再调用一次主对话模型");

    // 1. 滚动摘要已落库且游标推进到第 4 条，原始消息未物理删除。
    let summary = db
        .session_summary(&session_id)
        .await
        .unwrap()
        .expect("应已持久化会话滚动摘要");
    assert_eq!(summary.compacted_through_message_id, expected_cursor);
    assert_eq!(summary.compacted_message_count, 4);
    assert!(summary.summary.contains("Rust 与 SQLite"));
    assert_eq!(
        db.recent_ai_conversations(&session_id, 50)
            .await
            .unwrap()
            .len(),
        12,
        "原有 10 条消息加本轮一问一答共 12 条应完整保留"
    );

    // 2. 压缩前沉淀的事实已落为冷记忆，归属个人作用域。
    let user_memories = db
        .list_agent_memories(
            Some("user"),
            Some(&ctx.user_scope_key()),
            Some(true),
            true,
            20,
        )
        .await
        .unwrap();
    let flushed = user_memories
        .iter()
        .find(|m| m.memory_key == "arch.storage")
        .expect("压缩前沉淀的长期事实应已写入数据库");
    assert_eq!(flushed.tier, "cold");
    assert!(flushed.content.contains("PostgreSQL 和 SQLite"));

    // 3. 主力模型收到的上下文包含滚动摘要 + 最近 6 条原文，不含已被压缩的前 4 条原文。
    let chat_req = &reqs[1];
    let joined: String = chat_req
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("前四轮确认了使用 Rust 与 SQLite 双端存储架构"));
    assert!(!joined.contains("历史第1条标记_"));
    assert!(!joined.contains("历史第4条标记_"));
    assert!(joined.contains("历史第5条标记_"));
    assert!(joined.contains("历史第10条标记_"));
}

#[tokio::test]
async fn compaction_failure_degrades_gracefully_and_context_overflow_retries_once() {
    let db = test_support::test_db(3).await;
    let (runtime, model) = setup_runtime(&db, "reply_only", Some(2048)).await;
    let ctx = private_ctx(4004, "请简短回答");
    let session_id = ctx.session_id();

    for idx in 1..=10 {
        let role = if idx % 2 == 1 { "user" } else { "assistant" };
        let body = format!("降级测试第{idx}条_{}", "长文本内容".repeat(45));
        db.save_ai_conversation(&session_id, role, &body)
            .await
            .unwrap();
    }

    // 场景 A：前置压缩模型返回非法 JSON → 不阻塞主流程，优雅降级裁剪后正常回复。
    model.push_text("这不是合法 JSON");
    model.push_text("降级后照常回复");
    let reply = runtime
        .submit_text(ctx.clone())
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    assert_eq!(reply.content, "降级后照常回复");
    assert!(db.session_summary(&session_id).await.unwrap().is_none());
    model.take_requests();

    // 场景 B：模拟上游主模型返回 ContextLengthExceeded → 自动应急压缩/裁减并重试一次后成功。
    let ctx2 = private_ctx(4004, "再问一次");
    // 1) 前置压缩先返回非法 JSON，让较多消息进入主请求；
    model.push_text("bad-json-skip");
    // 2) 主模型第一次返回 ContextLengthExceeded；
    model.push_error(AiError::ContextLengthExceeded(4096, 2048));
    // 3) 应急压缩调用返回合法滚动摘要；
    model.push_text(r#"{"summary":"应急压缩后的上下文摘要","memories":[]}"#);
    // 4) 重试主模型成功！
    model.push_text("应急压缩重试后成功回复");

    let reply2 = runtime
        .submit_text(ctx2)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    assert_eq!(reply2.content, "应急压缩重试后成功回复");
    let reqs = model.take_requests();
    assert_eq!(reqs.len(), 4);
    assert!(
        reqs[3]
            .messages
            .iter()
            .any(|m| m.content.contains("应急压缩后的上下文摘要"))
    );
}
