//! 阶段二端到端测试：定时睡眠窗口调度、前台让位中断、冷热记忆巩固与会话级人格演化层（不可变内核 + 隔离 + 锁定 + 回滚）。
use async_trait::async_trait;
use chrono::{Local, TimeZone};
use nuono_agent::{
    AgentContext,
    memory::MemoryPolicy,
    ports::{AgentConfiguration, ModelProviderFactory},
    runtime::AgentRuntime,
    sleep::SleepTrigger,
    store::{AgentMemoryRecord, MemoryTier},
    tool::BuiltinToolRegistry,
};
use nuono_app::{
    ai::{
        AiConfig, AiError, AiService, ChatRequest, ChatResponse, ChatStreamChunk, MessageRole,
        UsageInfo,
    },
    persona::{PersonaBinding, PersonaInput, PersonaScope},
    settings::AIConfig,
};
use nuono_runtime::{db::Database, test_support};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, RwLock};

struct StaticConfig(RwLock<AIConfig>);

#[async_trait]
impl AgentConfiguration for StaticConfig {
    async fn ai_settings(&self) -> AIConfig {
        self.0.read().await.clone()
    }
}

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

#[derive(Default)]
struct ScriptedModel {
    requests: Mutex<Vec<ChatRequest>>,
    replies: Mutex<VecDeque<String>>,
    gate: Mutex<Option<Arc<Gate>>>,
}

impl ScriptedModel {
    fn push(&self, content: impl Into<String>) {
        self.replies.lock().unwrap().push_back(content.into());
    }

    fn pause_next(&self) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        *self.gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    fn take_requests(&self) -> Vec<ChatRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

#[async_trait]
impl AiService for ScriptedModel {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, AiError> {
        self.requests.lock().unwrap().push(request);
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        let content = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "收到".into());
        Ok(ChatResponse {
            id: "sleep-resp".into(),
            model: "fixture-model".into(),
            content,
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
    }

    async fn chat_stream(
        &self,
        _: ChatRequest,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<ChatStreamChunk, AiError>>, AiError> {
        Err(AiError::Other("测试桩仅使用非流式接口".into()))
    }

    fn service_name(&self) -> &str {
        "sleep-fixture"
    }
}

struct ScriptedFactory(Arc<ScriptedModel>);

impl ModelProviderFactory for ScriptedFactory {
    fn create(&self, _: &AiConfig) -> Result<Arc<dyn AiService>, AiError> {
        Ok(self.0.clone())
    }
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

async fn setup_runtime(
    db: &Database,
    policy: MemoryPolicy,
) -> (AgentRuntime, Arc<StaticConfig>, Arc<ScriptedModel>) {
    let cfg = Arc::new(StaticConfig(RwLock::new(AIConfig {
        enabled: true,
        reply_enabled: true,
        provider: "fixture".into(),
        model: "fixture-model".into(),
        api_key: Some("fixture-key".into()),
        provider_health_fuse_enabled: false,
        agent_autonomy: "reply_only".into(),
        agent_memory_enabled: true,
        agent_memory_auto_extract_enabled: true,
        agent_memory_policy: policy,
        ..AIConfig::default()
    })));
    let model = Arc::new(ScriptedModel::default());
    let runtime = AgentRuntime::with_ports(
        Arc::new(db.clone()),
        cfg.clone(),
        Arc::new(ScriptedFactory(model.clone())),
        BuiltinToolRegistry::reply_only(),
    );
    (runtime, cfg, model)
}

#[tokio::test]
async fn sleep_consolidates_hot_and_cold_memories_and_skips_unchanged() {
    let db = test_support::test_db(3).await;
    let (runtime, _, model) = setup_runtime(&db, MemoryPolicy::default()).await;
    let ctx = private_ctx(1001, "今天聊聊茶");
    let scope_key = ctx.user_scope_key();

    let (stale_hot, _) = db
        .upsert_agent_memory(AgentMemoryRecord {
            scope_type: "user".into(),
            scope_key: scope_key.clone(),
            memory_key: "temp.trip".into(),
            content: "STALE_HOT_TEMP_DETAIL".into(),
            tier: MemoryTier::Hot,
            tags_json: None,
            enabled: true,
            expires_at: None,
            actor: None,
        })
        .await
        .unwrap();
    let (rising_cold, _) = db
        .upsert_agent_memory(AgentMemoryRecord {
            scope_type: "user".into(),
            scope_key: scope_key.clone(),
            memory_key: "pref.tea".into(),
            content: "PROMOTED_OOLONG_CORE".into(),
            tier: MemoryTier::Cold,
            tags_json: None,
            enabled: true,
            expires_at: None,
            actor: None,
        })
        .await
        .unwrap();

    model.push(
        json!({
            "promote_ids": [rising_cold.id],
            "demote_ids": [stale_hot.id],
            "upserts": [{"key": "core.style", "content": "SYNTHESIZED_DIRECT_STYLE"}],
            "persona_evolution": null
        })
        .to_string(),
    );

    let outcome = runtime
        .sleep_consolidate(SleepTrigger::Manual)
        .await
        .unwrap();
    assert_eq!(outcome.status, "consolidated");
    assert_eq!(outcome.promoted, 1);
    assert_eq!(outcome.demoted, 1);
    assert_eq!(outcome.upserted, 1);
    assert!(!outcome.evolution_updated);

    // 验证冷热层级已在库中正确翻转，下沉的记忆仍完整保留未删除。
    assert_eq!(
        db.get_agent_memory(rising_cold.id)
            .await
            .unwrap()
            .unwrap()
            .tier,
        "hot"
    );
    assert_eq!(
        db.get_agent_memory(stale_hot.id)
            .await
            .unwrap()
            .unwrap()
            .tier,
        "cold"
    );

    // 白天对话前缀自动带上晋升热记忆与提炼热记忆，不再包含已下沉的冷记忆。
    model.take_requests();
    model.push("泡杯乌龙茶吧");
    runtime
        .submit_text(ctx.clone())
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let req = model.take_requests().pop().unwrap();
    let system_text: String = req
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(system_text.contains("PROMOTED_OOLONG_CORE"));
    assert!(system_text.contains("SYNTHESIZED_DIRECT_STYLE"));
    assert!(!system_text.contains("STALE_HOT_TEMP_DETAIL"));

    // 记忆无新变化时，再次手动触发睡眠整理直接跳过 unchanged，不消耗模型请求。
    let second = runtime
        .sleep_consolidate(SleepTrigger::Manual)
        .await
        .unwrap();
    assert_eq!(second.status, "unchanged");
    assert!(model.take_requests().is_empty());
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn persona_evolution_preserves_immutable_core_isolates_groups_and_supports_lock_and_rollback()
{
    let db = test_support::test_db(3).await;
    let policy = MemoryPolicy {
        persona_evolution_enabled: true,
        ..Default::default()
    };
    let (runtime, _, model) = setup_runtime(&db, policy).await;

    // 创建具名角色卡并绑定到群 5001。
    let persona = db
        .create_ai_persona(
            "00000000-0000-4000-8000-000000000001",
            PersonaInput {
                name: "诺诺助手".into(),
                description: "测试角色".into(),
                system_prompt: "CORE_IMMUTABLE_PERSONA_PROMPT".into(),
                enabled: true,
                scope: PersonaScope::AssignedGroups,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    db.upsert_ai_persona_binding(PersonaBinding {
        platform: "onebot".into(),
        bot_id: "99".into(),
        group_id: "5001".into(),
        namespace: None,
        persona_id: persona.id.clone(),
    })
    .await
    .unwrap();

    let group_a = group_ctx(1001, 5001, "群A打招呼");
    let group_b = group_ctx(1001, 5002, "群B打招呼");
    let group_a_scope = group_a.group_scope_key().unwrap();

    db.upsert_agent_memory(AgentMemoryRecord {
        scope_type: "group".into(),
        scope_key: group_a_scope.clone(),
        memory_key: "group.vibe".into(),
        content: "群A喜欢简洁直接的技术讨论风格".into(),
        tier: MemoryTier::Cold,
        tags_json: None,
        enabled: true,
        expires_at: None,
        actor: None,
    })
    .await
    .unwrap();

    // 第 1 次睡眠整理产出 v1 演化笔记。
    model.push(
        json!({
            "promote_ids": [],
            "demote_ids": [],
            "upserts": [],
            "persona_evolution": {
                "notes": "EVOLUTION_V1_CONCISE_TECH_TONE",
                "reason": "群A偏好直奔主题的技术交流"
            }
        })
        .to_string(),
    );
    let r1 = runtime
        .sleep_consolidate(SleepTrigger::Manual)
        .await
        .unwrap();
    assert_eq!(r1.status, "consolidated");
    assert!(r1.evolution_updated);
    assert_eq!(r1.evolution_version, Some(1));

    // 新增记忆后进行第 2 次睡眠整理产出 v2 演化笔记。
    db.upsert_agent_memory(AgentMemoryRecord {
        scope_type: "group".into(),
        scope_key: group_a_scope.clone(),
        memory_key: "group.code".into(),
        content: "群A平时主要写 Rust".into(),
        tier: MemoryTier::Cold,
        tags_json: None,
        enabled: true,
        expires_at: None,
        actor: None,
    })
    .await
    .unwrap();
    model.push(
        json!({
            "promote_ids": [],
            "demote_ids": [],
            "upserts": [],
            "persona_evolution": {
                "notes": "EVOLUTION_V2_RUST_CONCISE_TONE",
                "reason": "补充 Rust 讨论默契"
            }
        })
        .to_string(),
    );
    let r2 = runtime
        .sleep_consolidate(SleepTrigger::Manual)
        .await
        .unwrap();
    assert_eq!(r2.status, "consolidated");
    assert_eq!(r2.evolution_version, Some(2));

    // 1. 原始角色卡 system_prompt 绝不会被修改。
    let stored_persona = db.get_ai_persona(&persona.id).await.unwrap().unwrap();
    assert_eq!(
        stored_persona.system_prompt,
        "CORE_IMMUTABLE_PERSONA_PROMPT"
    );

    // 2. 群 A 对话前缀包含「不可变内核 + v2 演化补充」，群 B 完全不受群 A 演化污染。
    model.take_requests();
    model.push("群A收到");
    runtime
        .submit_text(group_a.clone())
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let req_a = model.take_requests().pop().unwrap();
    let sys_a = req_a
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(sys_a.contains("CORE_IMMUTABLE_PERSONA_PROMPT"));
    assert!(sys_a.contains("EVOLUTION_V2_RUST_CONCISE_TONE"));

    model.push("群B收到");
    runtime
        .submit_text(group_b.clone())
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let req_b = model.take_requests().pop().unwrap();
    assert!(
        !req_b
            .messages
            .iter()
            .any(|m| m.content.contains("EVOLUTION_V2_RUST_CONCISE_TONE")),
        "群A的演化笔记绝不能串到群B"
    );

    // 3. 管理员锁定后，再次新增记忆并触发睡眠整理，演化层被保护不会更新。
    let locked = db
        .set_persona_evolution_locked(&persona.id, "group", &group_a_scope, true)
        .await
        .unwrap()
        .unwrap();
    assert!(locked.locked);
    db.upsert_agent_memory(AgentMemoryRecord {
        scope_type: "group".into(),
        scope_key: group_a_scope.clone(),
        memory_key: "group.extra".into(),
        content: "群A新约定".into(),
        tier: MemoryTier::Cold,
        tags_json: None,
        enabled: true,
        expires_at: None,
        actor: None,
    })
    .await
    .unwrap();
    model.push(
        json!({
            "promote_ids": [],
            "demote_ids": [],
            "upserts": [],
            "persona_evolution": {
                "notes": "SHOULD_BE_BLOCKED_WHEN_LOCKED",
                "reason": "不应覆盖已锁定演化层"
            }
        })
        .to_string(),
    );
    let r3 = runtime
        .sleep_consolidate(SleepTrigger::Manual)
        .await
        .unwrap();
    assert!(!r3.evolution_updated);
    let after_locked = db
        .agent_persona_evolution(&persona.id, "group", &group_a_scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_locked.notes, "EVOLUTION_V2_RUST_CONCISE_TONE");
    assert_eq!(after_locked.version, 2);

    // 4. 一键回滚到 v1：版本推进为 v3、生效文本恢复 v1、历史保留 v2 快照，下次对话立刻生效。
    let rolled = db
        .rollback_persona_evolution(
            &persona.id,
            "group",
            &group_a_scope,
            Some(1),
            "恢复 v1 语气",
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rolled.version, 3);
    assert_eq!(rolled.notes, "EVOLUTION_V1_CONCISE_TECH_TONE");
    assert!(rolled.history.iter().any(|rev| rev.version == 2));

    model.take_requests();
    model.push("回滚后回复");
    runtime
        .submit_text(group_a)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    let req_after_rollback = model.take_requests().pop().unwrap();
    let sys_after_rollback = req_after_rollback
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(sys_after_rollback.contains("EVOLUTION_V1_CONCISE_TECH_TONE"));
    assert!(!sys_after_rollback.contains("EVOLUTION_V2_RUST_CONCISE_TONE"));
    db.shutdown().await.unwrap();
}

#[tokio::test]
async fn scheduled_sleep_respects_hour_window_completion_and_foreground_interruption() {
    let db = test_support::test_db(3).await;
    let policy = MemoryPolicy {
        sleep_enabled: true,
        sleep_hour: 3,
        idle_secs: 30,
        ..Default::default()
    };
    let (runtime, _, model) = setup_runtime(&db, policy).await;
    let ctx = private_ctx(7007, "hi");
    let (cold, _) = db
        .upsert_agent_memory(AgentMemoryRecord {
            scope_type: "user".into(),
            scope_key: ctx.user_scope_key(),
            memory_key: "pref.music".into(),
            content: "喜欢听纯音乐".into(),
            tier: MemoryTier::Cold,
            tags_json: None,
            enabled: true,
            expires_at: None,
            actor: None,
        })
        .await
        .unwrap();

    // 1. 非睡眠时段（14:00）自动跳过，零模型调用。
    let at_14 = Local.with_ymd_and_hms(2026, 12, 20, 14, 0, 0).unwrap();
    let skip_hour = runtime
        .sleep_consolidate_at(SleepTrigger::Scheduled, at_14)
        .await
        .unwrap();
    assert_eq!(skip_hour.status, "not_sleep_window");
    assert!(model.take_requests().is_empty());

    // 2. 命中睡眠时段（03:00）但刚有前台活动未满 idle_secs → 跳过 active。
    let at_3 = Local.with_ymd_and_hms(2026, 12, 20, 3, 10, 0).unwrap();
    let skip_active = runtime
        .sleep_consolidate_at(SleepTrigger::Scheduled, at_3)
        .await
        .unwrap();
    assert_eq!(skip_active.status, "active");

    // 3. 睡眠整理调用模型期间，前台突然收到新活动通知 → 立即中断让位且不写库。
    let gate = model.pause_next();
    model.push(
        json!({
            "promote_ids": [cold.id],
            "demote_ids": [],
            "upserts": [],
            "persona_evolution": null
        })
        .to_string(),
    );
    let rt = runtime.clone();
    let task = tokio::spawn(async move { rt.sleep_consolidate(SleepTrigger::Manual).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("睡眠整理应已进入模型请求");
    runtime.notify_activity();
    gate.release.notify_one();
    let interrupted = task.await.unwrap().unwrap();
    assert_eq!(interrupted.status, "interrupted");
    assert_eq!(
        db.get_agent_memory(cold.id).await.unwrap().unwrap().tier,
        "cold",
        "被前台中断的睡眠整理绝不能产生半提交写库副作用"
    );
    db.shutdown().await.unwrap();
}
