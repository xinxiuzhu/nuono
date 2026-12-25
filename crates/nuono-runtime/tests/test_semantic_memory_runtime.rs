//! 使用固定解析向量对真实存储与运行时进行语义记忆回归测试（非模型效果评测）。
//! 测试中 "Cycling" 与 "commute" 固定共用向量 [1, 0]，无关测试数据使用 [0, 1]。
use async_trait::async_trait;
use chrono::{Duration, Utc};
use nuono_agent::{
    AgentContext,
    memory::MemoryPolicy,
    ports::{AgentConfiguration, ModelProviderFactory},
    runtime::AgentRuntime,
    store::{AgentMemoryRecord, AgentMemoryUpdateRecord, MemoryEntry},
    tool::BuiltinToolRegistry,
};
use nuono_ai::embedding::{EmbeddingBatch, EmbeddingModel, EmbeddingPort};
use nuono_app::{
    ai::{
        AiConfig, AiError, AiService, ChatRequest, ChatResponse, ChatStreamChunk, MessageRole,
        UsageInfo,
    },
    settings::AIConfig,
};
use nuono_error::{NuonoError, Result};
use nuono_runtime::{db::Database, entity::agent_memory_embeddings, test_support};
use sea_orm::{EntityTrait, PaginatorTrait, Set};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::{Notify, RwLock};

const SOURCE: &str = "Cycling is my regular way of travelling.";
const QUERY: &str = "commute";

struct Config(RwLock<AIConfig>);
#[async_trait]
impl AgentConfiguration for Config {
    async fn ai_settings(&self) -> AIConfig {
        self.0.read().await.clone()
    }
}

#[derive(Default)]
struct ChatRecorder(Mutex<Vec<ChatRequest>>);
#[async_trait]
impl AiService for ChatRecorder {
    async fn chat(&self, request: ChatRequest) -> std::result::Result<ChatResponse, AiError> {
        self.0.lock().unwrap().push(request);
        Ok(ChatResponse {
            id: "fixture-response".into(),
            model: "fixture-chat".into(),
            content: "收到".into(),
            reasoning: None,
            usage: UsageInfo {
                prompt_tokens: 1,
                completion_tokens: 1,
                total_tokens: 2,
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
    ) -> std::result::Result<
        tokio::sync::mpsc::Receiver<std::result::Result<ChatStreamChunk, AiError>>,
        AiError,
    > {
        Err(AiError::Other("fixture uses complete messages".into()))
    }
    fn service_name(&self) -> &str {
        "semantic-memory-fixture"
    }
}
struct Factory(Arc<ChatRecorder>);
impl ModelProviderFactory for Factory {
    fn create(&self, _: &AiConfig) -> std::result::Result<Arc<dyn AiService>, AiError> {
        Ok(self.0.clone())
    }
}

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

struct Embeddings {
    selected: RwLock<EmbeddingModel>,
    descriptions: AtomicUsize,
    inputs: Mutex<Vec<Vec<String>>>,
    unsupported: AtomicBool,
    fail_embed: AtomicBool,
    next_gate: Mutex<Option<Arc<Gate>>>,
}
impl Embeddings {
    fn new() -> Self {
        Self {
            selected: RwLock::new(EmbeddingModel {
                id: 7,
                model: "analytic-fixture".into(),
                revision: "revision-a".into(),
            }),
            descriptions: AtomicUsize::new(0),
            inputs: Mutex::new(Vec::new()),
            unsupported: AtomicBool::new(false),
            fail_embed: AtomicBool::new(false),
            next_gate: Mutex::new(None),
        }
    }
    fn calls(&self) -> usize {
        self.inputs.lock().unwrap().len()
    }
    fn pause_next(&self) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        *self.next_gate.lock().unwrap() = Some(gate.clone());
        gate
    }
}
#[async_trait]
impl EmbeddingPort for Embeddings {
    async fn describe(&self, model_id: i64) -> Result<EmbeddingModel> {
        self.descriptions.fetch_add(1, Ordering::SeqCst);
        if self.unsupported.load(Ordering::SeqCst) || model_id != 7 {
            return Err(NuonoError::Validation("fixture unsupported model".into()));
        }
        Ok(self.selected.read().await.clone())
    }
    async fn embed(&self, model_id: i64, input: Vec<String>) -> Result<EmbeddingBatch> {
        assert_eq!(model_id, 7);
        self.inputs.lock().unwrap().push(input.clone());
        let model = self.selected.read().await.clone();
        let gate = self.next_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        if self.fail_embed.load(Ordering::SeqCst) {
            return Err(NuonoError::Validation("fixture embedding failure".into()));
        }
        Ok(EmbeddingBatch {
            model,
            vectors: input
                .iter()
                .map(|text| {
                    if text.contains("Cycling") || text == QUERY {
                        vec![1.0, 0.0]
                    } else {
                        vec![0.0, 1.0]
                    }
                })
                .collect(),
        })
    }
}

struct Harness {
    db: Database,
    config: Arc<Config>,
    chat: Arc<ChatRecorder>,
    embeddings: Arc<Embeddings>,
    runtime: AgentRuntime,
}
impl Harness {
    async fn new(model_id: Option<i64>) -> Self {
        let db = test_support::test_db(3).await;
        let config = Arc::new(Config(RwLock::new(AIConfig {
            enabled: true,
            reply_enabled: true,
            provider: "fixture".into(),
            model: "fixture-chat".into(),
            api_key: Some("fixture".into()),
            provider_health_fuse_enabled: false,
            embedding_model_id: model_id,
            agent_memory_enabled: true,
            agent_memory_auto_extract_enabled: false,
            agent_memory_policy: MemoryPolicy::default(),
            ..Default::default()
        })));
        let chat = Arc::new(ChatRecorder::default());
        let embeddings = Arc::new(Embeddings::new());
        let runtime = AgentRuntime::with_ports(
            Arc::new(db.clone()),
            config.clone(),
            Arc::new(Factory(chat.clone())),
            BuiltinToolRegistry::reply_only(),
        )
        .with_memory_embeddings(embeddings.clone());
        Self {
            db,
            config,
            chat,
            embeddings,
            runtime,
        }
    }
    async fn seed(&self, scope: &str, key: &str, content: &str) -> MemoryEntry {
        self.db
            .upsert_agent_memory(AgentMemoryRecord {
                scope_type: "user".into(),
                scope_key: scope.into(),
                memory_key: key.into(),
                content: content.into(),
                tier: nuono_app::agent::store::MemoryTier::Cold,
                tags_json: None,
                enabled: true,
                expires_at: None,
                actor: None,
            })
            .await
            .unwrap()
            .0
            .into()
    }
    async fn warm(&self, expected: usize) {
        let mut count = 0;
        for _ in 0..128 {
            count += self
                .runtime
                .maintain_semantic_memories(false)
                .await
                .unwrap();
            if count >= expected {
                break;
            }
        }
        assert_eq!(count, expected);
        assert_eq!(
            agent_memory_embeddings::Entity::find()
                .count(self.db.orm())
                .await
                .unwrap(),
            expected as u64
        );
    }
    async fn recall_text(&self, query: &str) -> String {
        let ctx = context(query);
        let scopes = ctx.readable_memory_scopes();
        let policy = self.config.0.read().await.agent_memory_policy.clone();
        let rows = self
            .runtime
            .recall_memories(&scopes, query, &policy, 12)
            .await
            .unwrap();
        rows.into_iter()
            .map(|row| row.content)
            .collect::<Vec<_>>()
            .join("\n")
    }
    async fn ask(&self, query: &str) -> ChatRequest {
        ask(self.runtime.clone(), query).await;
        self.last_request()
    }
    fn last_request(&self) -> ChatRequest {
        self.chat.0.lock().unwrap().last().unwrap().clone()
    }
}

fn context(query: &str) -> AgentContext {
    AgentContext {
        account_chat: None,
        persona: None,
        native: None,
        bot_id: 1,
        platform: "onebot".into(),
        message_type: "private".into(),
        user_id: 1,
        group_id: None,
        channel_id: None,
        message_id: None,
        raw_message: query.into(),
        content: query.into(),
        images: Vec::new(),
        reply_to_message_id: None,
        reply_to_snapshot: None,
        quota_account_id: None,
        quota_group_id: None,
        speaker_name: None,
        speaker_role: None,
    }
}
async fn ask(runtime: AgentRuntime, query: &str) {
    let response = runtime
        .submit_text(context(query))
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    assert_eq!(response.content, "收到");
}
fn memory_prompt(request: &ChatRequest) -> String {
    request
        .messages
        .iter()
        .filter(|message| {
            message.role == MessageRole::System
                && message
                    .content
                    .starts_with("以下是当前对话常驻的核心热记忆")
        })
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
async fn entered(gate: &Gate) {
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.entered.notified())
        .await
        .expect("fixture port was not entered");
}

#[tokio::test]
async fn default_lexical_memory_makes_no_embedding_requests() {
    let h = Harness::new(None).await;
    let fact = "ZX42 requires annual calibration.";
    h.seed("onebot:1", "equipment", fact).await;
    assert_eq!(
        h.runtime.maintain_semantic_memories(false).await.unwrap(),
        0
    );
    assert!(h.recall_text("ZX42").await.contains(fact));
    assert!(memory_prompt(&h.ask("ZX42").await).is_empty());
    assert_eq!(h.embeddings.descriptions.load(Ordering::SeqCst), 0);
    assert_eq!(h.embeddings.calls(), 0);
    assert_eq!(
        agent_memory_embeddings::Entity::find()
            .count(h.db.orm())
            .await
            .unwrap(),
        0
    );
    h.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn warmed_semantics_recalls_an_old_fact_beyond_the_recent_candidate_window() {
    use nuono_runtime::entity::agent_memories as memories;
    let h = Harness::new(Some(7)).await;
    h.config
        .0
        .write()
        .await
        .agent_memory_policy
        .forgetting_enabled = true;
    let source = h.seed("onebot:1", "transport", SOURCE).await;
    h.db.pin_memory(source.id, false).await.unwrap();
    let now = Utc::now();
    memories::Entity::insert_many((0..320).map(|number| memories::ActiveModel {
        scope_type: Set("user".into()),
        scope_key: Set("onebot:1".into()),
        memory_key: Set(format!("inventory-{number}")),
        content: Set(format!("Unrelated inventory item {number}")),
        tags_json: Set(None),
        enabled: Set(true),
        expires_at: Set(None),
        created_by: Set(None),
        updated_by: Set(None),
        created_at: Set(nuono_runtime::clock::store_time(
            now + Duration::seconds(number),
        )),
        updated_at: Set(nuono_runtime::clock::store_time(
            now + Duration::seconds(number),
        )),
        ..Default::default()
    }))
    .exec(h.db.orm())
    .await
    .unwrap();
    assert!(
        !h.db
            .recall_memory_candidates(&[("user".into(), "onebot:1".into())], 256)
            .await
            .unwrap()
            .iter()
            .any(|memory| memory.id == source.id)
    );
    // 前台冷启动按需召回不得同步触发全量语料的向量化计算。
    assert!(h.recall_text(QUERY).await.is_empty());
    assert_eq!(h.embeddings.calls(), 0);
    h.warm(321).await;
    let warm_calls = h.embeddings.calls();
    assert_eq!(warm_calls, 11);
    assert!(
        h.embeddings
            .inputs
            .lock()
            .unwrap()
            .iter()
            .all(|batch| batch.len() <= 32)
    );
    let recalled = h.recall_text(QUERY).await;
    assert!(recalled.contains(SOURCE), "recalled={recalled}");
    assert!(!recalled.contains("Unrelated inventory item"));
    assert_eq!(h.embeddings.calls(), warm_calls + 1);
    // 普通聊天回合不会对冷记忆发起多余的向量查询。
    assert!(memory_prompt(&h.ask(QUERY).await).is_empty());
    assert_eq!(h.embeddings.calls(), warm_calls + 1);
    let profile = h.db.memory_profiles(&[source.id]).await.unwrap().remove(0);
    assert_eq!(
        profile.recall_count, 1,
        "one prompt inclusion reinforces exactly once"
    );
    assert!(profile.last_recalled_at.is_some());
    assert_eq!(
        h.embeddings.inputs.lock().unwrap().last().unwrap(),
        &[QUERY.to_string()]
    );
    h.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn semantics_never_injects_foreign_disabled_or_expired_cached_facts() {
    let h = Harness::new(Some(7)).await;
    h.seed("onebot:1", "allowed", SOURCE).await;
    h.seed("onebot:2", "foreign", "Cycling ForeignScopeSentinel")
        .await;
    let disabled = h
        .seed("onebot:1", "disabled", "Cycling DisabledSentinel")
        .await;
    let expired = h
        .seed("onebot:1", "expired", "Cycling ExpiredSentinel")
        .await;
    h.warm(4).await;
    h.db.update_agent_memory(
        disabled.id,
        AgentMemoryUpdateRecord {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    h.db.update_agent_memory(
        expired.id,
        AgentMemoryUpdateRecord {
            expires_at: Some(Some(Utc::now() - Duration::seconds(1))),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let prompt = h.recall_text(QUERY).await;
    assert!(prompt.contains(SOURCE));
    for forbidden in [
        "ForeignScopeSentinel",
        "DisabledSentinel",
        "ExpiredSentinel",
    ] {
        assert!(!prompt.contains(forbidden), "prompt={prompt}");
    }
    h.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn unsupported_or_failed_embedding_models_keep_lexical_recall() {
    let h = Harness::new(Some(7)).await;
    let fact = "ZX42 requires annual calibration.";
    h.seed("onebot:1", "equipment", fact).await;
    h.embeddings.unsupported.store(true, Ordering::SeqCst);
    assert!(h.runtime.maintain_semantic_memories(false).await.is_err());
    assert!(h.recall_text("ZX42").await.contains(fact));
    assert_eq!(h.embeddings.calls(), 0);
    h.embeddings.unsupported.store(false, Ordering::SeqCst);
    h.warm(1).await;
    h.embeddings.fail_embed.store(true, Ordering::SeqCst);
    assert!(h.recall_text("ZX42").await.contains(fact));
    assert_eq!(h.embeddings.calls(), 2);
    h.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_edit_during_query_embedding_drops_the_old_content_before_prompt_assembly() {
    let h = Harness::new(Some(7)).await;
    h.config
        .0
        .write()
        .await
        .agent_memory_policy
        .forgetting_enabled = true;
    let source = h.seed("onebot:1", "transport", SOURCE).await;
    h.db.pin_memory(source.id, false).await.unwrap();
    h.warm(1).await;
    let gate = h.embeddings.pause_next();
    let runtime = h.runtime.clone();
    let scopes = context(QUERY).readable_memory_scopes();
    let policy = h.config.0.read().await.agent_memory_policy.clone();
    let task = tokio::spawn(async move {
        runtime
            .recall_memories(&scopes, QUERY, &policy, 12)
            .await
            .unwrap()
    });
    entered(&gate).await;
    h.db.update_agent_memory(
        source.id,
        AgentMemoryUpdateRecord {
            content: Some("Now stays home; ChangedBodySentinel".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    gate.release.notify_one();
    let hits = task.await.unwrap();
    let prompt: String = hits
        .into_iter()
        .map(|row| row.content)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!prompt.contains(SOURCE));
    assert!(!prompt.contains("ChangedBodySentinel"));
    let profile = h.db.memory_profiles(&[source.id]).await.unwrap().remove(0);
    assert_eq!(
        profile.recall_count, 0,
        "an edited, discarded hit must not be reinforced"
    );
    assert!(profile.last_recalled_at.is_none());
    let selected = h.embeddings.selected.read().await.clone();
    assert!(
        h.db.memory_embeddings(&[source.id], &selected)
            .await
            .unwrap()
            .is_empty()
    );
    h.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn changed_model_revision_requires_rewarming_and_does_not_reuse_old_vectors() {
    let h = Harness::new(Some(7)).await;
    let source = h.seed("onebot:1", "transport", SOURCE).await;
    h.warm(1).await;
    let previous = h.embeddings.selected.read().await.clone();
    h.embeddings.selected.write().await.revision = "revision-b".into();
    assert!(h.recall_text(QUERY).await.is_empty());
    assert_eq!(
        h.embeddings.calls(),
        1,
        "old-revision vectors must not cause a query embedding call"
    );
    h.warm(1).await;
    assert!(h.recall_text(QUERY).await.contains(SOURCE));
    assert_eq!(h.embeddings.calls(), 3);
    assert!(
        h.db.memory_embeddings(&[source.id], &previous)
            .await
            .unwrap()
            .is_empty()
    );
    h.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn new_activity_cancels_idle_warming_without_publishing_the_cache() {
    let h = Harness::new(Some(7)).await;
    h.seed("onebot:1", "transport", SOURCE).await;
    let gate = h.embeddings.pause_next();
    let runtime = h.runtime.clone();
    let task = tokio::spawn(async move { runtime.maintain_semantic_memories(false).await });
    entered(&gate).await;
    h.runtime.notify_activity();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(
        agent_memory_embeddings::Entity::find()
            .count(h.db.orm())
            .await
            .unwrap(),
        0
    );
    h.warm(1).await;
    h.db.shutdown().await.unwrap();
}

#[tokio::test]
async fn disabling_memory_during_query_embedding_prevents_prompt_injection() {
    let h = Harness::new(Some(7)).await;
    h.seed("onebot:1", "transport", SOURCE).await;
    h.warm(1).await;
    let gate = h.embeddings.pause_next();
    let runtime = h.runtime.clone();
    let scopes = context(QUERY).readable_memory_scopes();
    let policy = h.config.0.read().await.agent_memory_policy.clone();
    let task = tokio::spawn(async move {
        runtime
            .recall_memories(&scopes, QUERY, &policy, 12)
            .await
            .unwrap()
    });
    entered(&gate).await;
    h.config.0.write().await.agent_memory_enabled = false;
    gate.release.notify_one();
    let recalled = task.await.unwrap();
    assert!(
        recalled.is_empty(),
        "关闭长期记忆开关后按需语义召回必须丢弃结果"
    );
    assert!(h.chat.0.lock().unwrap().is_empty());
    h.db.shutdown().await.unwrap();
}

struct ScriptedReranker {
    fail: std::sync::atomic::AtomicBool,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl nuono_app::ai::rerank::RerankPort for ScriptedReranker {
    async fn describe(
        &self,
        model_id: i64,
    ) -> nuono_runtime::Result<nuono_app::ai::rerank::RerankModel> {
        Ok(nuono_app::ai::rerank::RerankModel {
            id: model_id,
            model: "bge-reranker-v2-m3".into(),
            revision: "rev-1".into(),
        })
    }

    async fn rerank(
        &self,
        model_id: i64,
        _query: &str,
        documents: &[String],
        top_n: usize,
    ) -> nuono_runtime::Result<nuono_app::ai::rerank::RerankBatch> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(nuono_runtime::NuonoError::Http("rerank unavailable".into()));
        }
        // 将包含「精准目标」的文档抬到第一位，模拟重排序精排纠偏。
        let mut hits: Vec<_> = documents
            .iter()
            .enumerate()
            .map(|(index, doc)| nuono_app::ai::rerank::RerankHit {
                index,
                score: if doc.contains("精准目标") {
                    0.98
                } else {
                    0.20
                },
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.index.cmp(&b.index))
        });
        hits.truncate(top_n);
        Ok(nuono_app::ai::rerank::RerankBatch {
            model: self.describe(model_id).await?,
            hits,
        })
    }
}

#[tokio::test]
async fn reranker_reorders_cold_recall_candidates_and_falls_back_on_error() {
    let h = Harness::new(None).await;
    h.seed("onebot:1", "coffee.a", "咖啡咖啡咖啡，普通拿铁记录")
        .await;
    h.seed("onebot:1", "coffee.b", "咖啡偏好精准目标：手冲耶加雪菲少冰")
        .await;

    let reranker = Arc::new(ScriptedReranker {
        fail: std::sync::atomic::AtomicBool::new(false),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let runtime = h.runtime.clone().with_memory_reranker(reranker.clone());
    h.config.0.write().await.rerank_model_id = Some(9);

    let scopes = context("咖啡").readable_memory_scopes();
    let policy = h.config.0.read().await.agent_memory_policy.clone();

    // 1. 重排序可用时，应把更贴合的候选排到第 1 位。
    let top1 = runtime
        .recall_memories(&scopes, "咖啡", &policy, 1)
        .await
        .unwrap();
    assert_eq!(top1.len(), 1);
    assert_eq!(top1[0].memory_key, "coffee.b");
    assert_eq!(reranker.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // 2. 重排序失败时，应无感退回粗排顺序而不报错。
    reranker
        .fail
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let fallback = runtime
        .recall_memories(&scopes, "咖啡", &policy, 1)
        .await
        .unwrap();
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback[0].memory_key, "coffee.a");
    h.db.shutdown().await.unwrap();
}

struct ScriptedVectorStore {
    upserted: Mutex<Vec<nuono_app::vector_store::VectorMemoryPoint>>,
    deleted: Mutex<Vec<i64>>,
    fail_search: AtomicBool,
    search_calls: AtomicUsize,
}

impl ScriptedVectorStore {
    fn new() -> Self {
        Self {
            upserted: Mutex::new(Vec::new()),
            deleted: Mutex::new(Vec::new()),
            fail_search: AtomicBool::new(false),
            search_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl nuono_app::vector_store::MemoryVectorStorePort for ScriptedVectorStore {
    async fn upsert_points(
        &self,
        _cfg: &nuono_app::vector_store::VectorStoreSettings,
        points: &[nuono_app::vector_store::VectorMemoryPoint],
    ) -> Result<usize> {
        self.upserted.lock().unwrap().extend_from_slice(points);
        Ok(points.len())
    }

    async fn search_points(
        &self,
        _cfg: &nuono_app::vector_store::VectorStoreSettings,
        scopes: &[(String, String)],
        model: &EmbeddingModel,
        query_vector: &[f32],
        limit: usize,
        min_score: f64,
    ) -> Result<Vec<nuono_app::vector_store::VectorSearchHit>> {
        self.search_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_search.load(Ordering::SeqCst) {
            return Err(NuonoError::Validation("qdrant down".into()));
        }
        let points = self.upserted.lock().unwrap().clone();
        let mut hits = Vec::new();
        for p in points {
            if p.model != *model
                || !scopes
                    .iter()
                    .any(|(kind, key)| *kind == p.scope_type && *key == p.scope_key)
            {
                continue;
            }
            let dot: f64 = p
                .vector
                .iter()
                .zip(query_vector.iter())
                .map(|(a, b)| (*a as f64) * (*b as f64))
                .sum();
            let norm_a: f64 = p
                .vector
                .iter()
                .map(|v| (*v as f64) * (*v as f64))
                .sum::<f64>()
                .sqrt();
            let norm_b: f64 = query_vector
                .iter()
                .map(|v| (*v as f64) * (*v as f64))
                .sum::<f64>()
                .sqrt();
            let score = if norm_a > 0.0 && norm_b > 0.0 {
                dot / (norm_a * norm_b)
            } else {
                0.0
            };
            if score >= min_score {
                hits.push(nuono_app::vector_store::VectorSearchHit {
                    memory_id: p.memory_id,
                    score,
                });
            }
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(limit);
        Ok(hits)
    }

    async fn delete_points(
        &self,
        _cfg: &nuono_app::vector_store::VectorStoreSettings,
        memory_ids: &[i64],
    ) -> Result<()> {
        self.deleted.lock().unwrap().extend_from_slice(memory_ids);
        Ok(())
    }

    async fn test_connection(
        &self,
        _cfg: &nuono_app::vector_store::VectorStoreSettings,
    ) -> Result<nuono_app::vector_store::VectorStoreTestReport> {
        Ok(nuono_app::vector_store::VectorStoreTestReport {
            latency_ms: 12,
            collection_exists: true,
            points_count: Some(self.upserted.lock().unwrap().len() as u64),
            vector_size: Some(2),
            detail: "ok".into(),
        })
    }
}

#[tokio::test]
async fn external_qdrant_vector_store_syncs_searches_deletes_and_falls_back_on_error() {
    let h = Harness::new(Some(7)).await;
    let entry = h.seed("onebot:1", "habit", SOURCE).await;
    let store = Arc::new(ScriptedVectorStore::new());
    let runtime = h.runtime.clone().with_memory_vector_store(store.clone());

    {
        let mut cfg = h.config.0.write().await;
        cfg.vector_store = nuono_app::vector_store::VectorStoreSettings {
            provider: nuono_app::vector_store::VectorStoreProvider::Qdrant,
            endpoint: "https://demo.cloud.qdrant.io:6333".into(),
            collection: "nuono_memories".into(),
            api_key: Some("qdrant-test-key".into()),
            timeout_secs: 5,
        };
    }

    let indexed = runtime.maintain_semantic_memories(false).await.unwrap();
    assert_eq!(indexed, 1);
    assert_eq!(store.upserted.lock().unwrap().len(), 1);
    assert_eq!(store.upserted.lock().unwrap()[0].memory_id, entry.id);

    let scopes = context(QUERY).readable_memory_scopes();
    let policy = h.config.0.read().await.agent_memory_policy.clone();

    // 1. 外部向量库正常时，通过外部检索命中语义记忆。
    let recalled = runtime
        .recall_memories(&scopes, QUERY, &policy, 3)
        .await
        .unwrap();
    assert_eq!(recalled.len(), 1);
    assert_eq!(recalled[0].id, entry.id);
    assert_eq!(store.search_calls.load(Ordering::SeqCst), 1);

    // 2. 外部向量库异常时，自动回退到本地向量缓存仍能召回同一记忆。
    store.fail_search.store(true, Ordering::SeqCst);
    let fallback = runtime
        .recall_memories(&scopes, QUERY, &policy, 3)
        .await
        .unwrap();
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback[0].id, entry.id);

    // 3. 删除记忆时同步通知外部向量库清理点位。
    runtime.delete_external_vector_memories(&[entry.id]).await;
    assert_eq!(*store.deleted.lock().unwrap(), vec![entry.id]);

    h.db.shutdown().await.unwrap();
}
