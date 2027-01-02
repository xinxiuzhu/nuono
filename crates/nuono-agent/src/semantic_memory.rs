//! 长期记忆语义召回与向量索引预热。
//!
//! 默认使用内置数据库向量缓存（零外部依赖）；当配置外部 Qdrant 向量库时，
//! 召回阶段优先查询 Qdrant 突破单作用域 4096 条候选池上限并回查主库核验权威状态，
//! 异常或超时自动回退内置向量与 BM25 关键词检索。

use super::{
    memory::{MemoryPolicy, MemoryScope},
    runtime::AgentRuntime,
    store::{MemoryEmbeddingRecord, MemoryEntry},
};
use nuono_ai::embedding::{EmbeddingModel, validate_vectors};
use nuono_app::vector_store::{VectorMemoryPoint, VectorStoreSettings};
use nuono_error::{NuonoError, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tokio::sync::Mutex;

const CALL_BUDGET: Duration = Duration::from_secs(5);
const CANDIDATES: u64 = 4096;
const QDRANT_SYNC_BATCH: usize = 64;

#[derive(Default)]
pub(super) struct SemanticMemoryState {
    job: Mutex<()>,
    cursor: Mutex<Option<MemoryScope>>,
    // 记录当前向量模型及其输出维度；一旦观测到维度变化则使旧维度的缓存失效。
    dimensions: Mutex<Option<(EmbeddingModel, usize)>>,
    // 记录已同步至当前外部向量库目标（endpoint|collection|model_revision）的记忆 ID，
    // 便于从内置库切换至 Qdrant 时把已有本地向量免重算同步过去。
    external_synced: Mutex<HashMap<String, HashSet<i64>>>,
}

fn content_fingerprint(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}

fn external_sync_key(cfg: &VectorStoreSettings, model: &EmbeddingModel) -> String {
    format!(
        "{}|{}|{}|{}",
        cfg.endpoint.trim().trim_end_matches('/'),
        cfg.effective_collection(),
        model.id,
        model.revision
    )
}

fn cache_for_candidates(
    rows: &[MemoryEntry],
    model: &EmbeddingModel,
    cached: Vec<MemoryEmbeddingRecord>,
) -> HashMap<i64, Vec<f32>> {
    let source: HashMap<_, _> = rows.iter().map(|row| (row.id, row)).collect();
    cached
        .into_iter()
        .filter_map(|cache| {
            let row = source.get(&cache.memory_id)?;
            if cache.model != *model
                || cache.content_fingerprint != content_fingerprint(&row.content)
                || validate_vectors(std::slice::from_ref(&cache.vector), 1).is_err()
            {
                return None;
            }
            Some((cache.memory_id, cache.vector))
        })
        .collect()
}

// 重排开启时先扩大粗排候选池，再保证不少于调用方请求的条数。
// 旧实现 `clamp(limit, 24)` 在 `limit > 24` 时因下限大于上限而触发 panic。
fn coarse_candidate_limit(limit: usize, can_rerank: bool) -> usize {
    if can_rerank {
        limit.saturating_mul(3).min(24).max(limit)
    } else {
        limit
    }
}

impl std::fmt::Debug for AgentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRuntime").finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl super::contracts::MemoryRecaller for AgentRuntime {
    async fn recall(
        &self,
        scopes: &[(String, String)],
        query: &str,
        policy: &MemoryPolicy,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>> {
        self.recall_memories(scopes, query, policy, limit).await
    }
}

impl AgentRuntime {
    /// 尽力清理外部向量库中已删除或失效的记忆点位；失败仅记录告警，不阻塞主库删除流程。
    pub async fn delete_external_vector_memories(&self, memory_ids: &[i64]) {
        if memory_ids.is_empty() {
            return;
        }
        let cfg = self.config.ai_settings().await;
        if !cfg.vector_store.is_external_qdrant() {
            return;
        }
        let Some(vector_store) = &self.memory_vector_store else {
            return;
        };
        if tokio::time::timeout(
            CALL_BUDGET,
            vector_store.delete_points(&cfg.vector_store, memory_ids),
        )
        .await
        .is_err()
        {
            tracing::warn!("清理外部向量库记忆点位超时");
        } else {
            let mut synced = self.semantic_memory.external_synced.lock().await;
            for ids in synced.values_mut() {
                for id in memory_ids {
                    ids.remove(id);
                }
            }
        }
    }

    pub async fn recall_memories(
        &self,
        scopes: &[(String, String)],
        query: &str,
        _policy: &MemoryPolicy,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>> {
        if limit == 0 || scopes.is_empty() || query.trim().is_empty() {
            return Ok(Vec::new());
        }
        // 在发起任何数据库查询或模型请求前，先校验查询文本格式并确认其包含有效检索词。
        let query_shape = nuono_rag::Bm25Index::new(&[""])
            .and_then(|index| index.scores(query))
            .map_err(|_| NuonoError::Validation("记忆查询超过预算或包含无效字符".into()))?;
        if query_shape.iter().all(|score| score.query_terms == 0) {
            return Ok(Vec::new());
        }
        let mut rows = self.db.recall_memory_candidates(scopes, CANDIDATES).await?;
        rows.retain(|row| {
            row.enabled
                && row.expires_at.is_none_or(|at| at > chrono::Utc::now())
                && scopes
                    .iter()
                    .any(|(kind, key)| *kind == row.scope_type && *key == row.scope_key)
        });
        let initial_cfg = self.config.ai_settings().await;
        let initial_embedding_model_id = initial_cfg.embedding_model_id;
        let rerank_enabled_hint =
            initial_cfg.rerank_model_id.is_some() && self.memory_reranker.is_some();
        let search_limit = if rerank_enabled_hint {
            limit.saturating_mul(4).clamp(16, 64)
        } else {
            limit.saturating_mul(2).clamp(12, 48)
        };
        let semantic = if let Some(model_id) = initial_embedding_model_id {
            match tokio::time::timeout(
                CALL_BUDGET,
                self.compute_semantic_scores(
                    scopes,
                    &mut rows,
                    query,
                    model_id,
                    &initial_cfg,
                    search_limit,
                ),
            )
            .await
            {
                Ok(Ok(scores)) => Some(scores),
                _ => {
                    // 底层错误可能携带敏感凭据或内部地址，日志中仅输出固定的降级提示。
                    tracing::warn!("记忆语义召回不可用，本次使用关键词检索");
                    None
                }
            }
        } else {
            None
        };
        let current = self.config.ai_settings().await;
        if !current.agent_memory_enabled {
            return Ok(Vec::new());
        }
        // 若异步请求期间全局配置的向量模型已切换，则丢弃基于旧模型计算的相似度分数。
        let semantic =
            semantic.filter(|_| current.embedding_model_id == initial_embedding_model_id);
        let rerank_model_id = current.rerank_model_id;
        let can_rerank = rerank_model_id.is_some() && self.memory_reranker.is_some();
        let coarse_limit = coarse_candidate_limit(limit, can_rerank);
        let mut ranked = super::memory::rank_recall_candidates(
            self.db.as_ref(),
            scopes,
            query,
            &current.agent_memory_policy,
            coarse_limit,
            rows,
            semantic.as_ref(),
        )
        .await?;
        if let Some(model_id) = rerank_model_id
            && let Some(reranker) = &self.memory_reranker
            && ranked.len() > 1
        {
            let docs: Vec<String> = ranked
                .iter()
                .map(|row| format!("{}: {}", row.memory_key, row.content))
                .collect();
            match tokio::time::timeout(CALL_BUDGET, reranker.rerank(model_id, query, &docs, limit))
                .await
            {
                Ok(Ok(batch)) => {
                    let after = self.config.ai_settings().await;
                    if after.rerank_model_id == Some(model_id) {
                        let reordered: Vec<_> = batch
                            .hits
                            .into_iter()
                            .filter_map(|hit| ranked.get(hit.index).cloned())
                            .take(limit)
                            .collect();
                        if !reordered.is_empty() {
                            ranked = reordered;
                        }
                    }
                }
                _ => {
                    tracing::warn!("记忆重排序不可用，本次保留粗排召回顺序");
                }
            }
        }
        ranked.truncate(limit);
        // 计算向量与查询图谱期间，部分记忆可能已被并发修改、禁用、过期或变更了作用域；
        // 在注入提示词前，对最终入选的少量记忆逐条回查数据库核实最新状态。
        let mut current_rows = Vec::new();
        for row in ranked {
            if let Some(current) = self.db.get_agent_memory(row.id).await?
                && current.enabled
                && current.expires_at.is_none_or(|at| at > chrono::Utc::now())
                && current.content == row.content
                && current.memory_key == row.memory_key
                && current.scope_type == row.scope_type
                && current.scope_key == row.scope_key
            {
                current_rows.push(current);
            }
        }
        let latest = self.config.ai_settings().await;
        if !latest.agent_memory_enabled {
            return Ok(Vec::new());
        }
        // 已在二次核查中被剔除或被并发修改的记忆不计入有效召回；
        // 强化计数更新放在排序函数外部，确保仅在最终权威核验通过后执行一次。
        if latest.agent_memory_policy.forgetting_enabled && !current_rows.is_empty() {
            self.db
                .reinforce_memories(
                    &current_rows
                        .iter()
                        .map(|memory| memory.id)
                        .collect::<Vec<_>>(),
                    chrono::Utc::now(),
                )
                .await?;
        }
        Ok(current_rows)
    }

    async fn compute_semantic_scores(
        &self,
        scopes: &[(String, String)],
        rows: &mut Vec<MemoryEntry>,
        query: &str,
        model_id: i64,
        cfg: &nuono_app::settings::AIConfig,
        search_limit: usize,
    ) -> Result<HashMap<i64, f64>> {
        let embeddings = self
            .memory_embeddings
            .as_ref()
            .ok_or_else(|| NuonoError::Validation("记忆 Embedding 服务未装配".into()))?;
        if query.trim().is_empty() {
            return Ok(HashMap::new());
        }
        let use_external =
            cfg.vector_store.is_external_qdrant() && self.memory_vector_store.is_some();
        if rows.is_empty() && !use_external {
            return Ok(HashMap::new());
        }
        let selected = embeddings.describe(model_id).await?;
        let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
        let cached = if ids.is_empty() {
            HashMap::new()
        } else {
            cache_for_candidates(
                rows,
                &selected,
                self.db.memory_embeddings(&ids, &selected).await?,
            )
        };
        if !use_external && cached.is_empty() {
            return Ok(HashMap::new());
        }

        let batch = embeddings.embed(model_id, vec![query.to_string()]).await?;
        validate_vectors(&batch.vectors, 1)?;
        if batch.model != selected || embeddings.describe(model_id).await? != selected {
            return Err(NuonoError::Validation("记忆 Embedding 模型已改变".into()));
        }
        let query_vector = &batch.vectors[0];
        *self.semantic_memory.dimensions.lock().await =
            Some((selected.clone(), query_vector.len()));

        let mut scores = HashMap::new();
        let mut external_succeeded = false;

        if use_external && let Some(vector_store) = &self.memory_vector_store {
            match vector_store
                .search_points(
                    &cfg.vector_store,
                    scopes,
                    &selected,
                    query_vector,
                    search_limit,
                    cfg.agent_memory_policy.semantic_threshold,
                )
                .await
            {
                Ok(hits) => {
                    external_succeeded = true;
                    let mut existing_ids: HashSet<i64> = rows.iter().map(|r| r.id).collect();
                    let now = chrono::Utc::now();
                    for hit in hits {
                        if !existing_ids.contains(&hit.memory_id) {
                            // 外部向量库命中的记忆可能落在本地 4096 候选窗之外，需从主库权威回查后再纳入排序。
                            if let Some(entry) = self.db.get_agent_memory(hit.memory_id).await?
                                && entry.enabled
                                && entry.expires_at.is_none_or(|at| at > now)
                                && scopes.iter().any(|(kind, key)| {
                                    *kind == entry.scope_type && *key == entry.scope_key
                                })
                            {
                                existing_ids.insert(entry.id);
                                rows.push(entry);
                                scores.insert(hit.memory_id, hit.score);
                            }
                        } else {
                            scores.insert(hit.memory_id, hit.score);
                        }
                    }
                }
                Err(_) => {
                    tracing::warn!("外部向量库检索不可用，本次自动回退内置向量缓存");
                }
            }
        }

        // 若未启用外部向量库、外部库查询失败、或刚切换尚未完成全量同步时，使用同一 query_vector 计算本地缓存得分补齐。
        if (!external_succeeded || scores.is_empty()) && !cached.is_empty() {
            let mut local_ids = Vec::new();
            let mut vectors = Vec::new();
            for (id, vector) in cached {
                if vector.len() == query_vector.len() && !scores.contains_key(&id) {
                    local_ids.push(id);
                    vectors.push(vector);
                }
            }
            if !vectors.is_empty() {
                let local_scores = nuono_rag::cosine_scores(&vectors, query_vector)
                    .map_err(|_| NuonoError::Validation("记忆向量缓存无效".into()))?;
                for (id, score) in local_ids.into_iter().zip(local_scores) {
                    scores.insert(id, score);
                }
            }
        }

        Ok(scores)
    }

    /// 在系统空闲时预热一批记忆的向量缓存（单次最多处理 32 条），并在启用 Qdrant 时同步推送至外部向量库。
    pub async fn maintain_semantic_memories(&self, require_idle: bool) -> Result<usize> {
        let Some(_job) = self.semantic_memory.job.try_lock().ok() else {
            return Ok(0);
        };
        let cfg = self.config.ai_settings().await;
        let policy = &cfg.agent_memory_policy;
        let Some(model_id) = cfg.embedding_model_id else {
            return Ok(0);
        };
        let Some(embeddings) = &self.memory_embeddings else {
            return Ok(0);
        };
        if !cfg.enabled
            || !cfg.agent_memory_enabled
            || !self.runs.is_empty()
            || !self
                .memory_activity
                .idle_for(if require_idle { policy.idle_secs } else { 0 })
        {
            return Ok(0);
        }
        policy.validate().map_err(NuonoError::Validation)?;
        let generation = self.memory_activity.generation();
        let changed = self.memory_activity.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let selected = tokio::time::timeout(CALL_BUDGET, embeddings.describe(model_id))
            .await
            .map_err(|_| NuonoError::Validation("记忆 Embedding 请求超时".into()))??;
        let mut scopes = self.db.memory_scopes().await?;
        scopes.sort();
        let previous = self.semantic_memory.cursor.lock().await.clone();
        // 按游标轮询各个作用域，避免单个大体量用户的作用域长期独占预热配额。
        let scope = scopes
            .iter()
            .find(|scope| previous.as_ref().is_none_or(|p| *scope > p))
            .or(scopes.first())
            .cloned();
        let Some(scope) = scope else {
            return Ok(0);
        };
        *self.semantic_memory.cursor.lock().await = Some(scope.clone());
        let mut rows = self
            .db
            .recall_memory_candidates(
                &[(scope.scope_type.clone(), scope.scope_key.clone())],
                CANDIDATES,
            )
            .await?;
        rows.retain(|row| {
            row.scope_type == scope.scope_type
                && row.scope_key == scope.scope_key
                && row.enabled
                && row.expires_at.is_none_or(|at| at > chrono::Utc::now())
        });
        let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
        let mut cached = cache_for_candidates(
            &rows,
            &selected,
            self.db.memory_embeddings(&ids, &selected).await?,
        );
        if let Some((model, dimensions)) = self.semantic_memory.dimensions.lock().await.as_ref()
            && *model == selected
        {
            cached.retain(|_, vector| vector.len() == *dimensions);
        }

        // 若启用了外部 Qdrant 向量库，先将本地已有缓存中尚未同步的向量免重算批量推送至 Qdrant。
        let mut synced_existing = 0usize;
        if cfg.vector_store.is_external_qdrant()
            && let Some(vector_store) = &self.memory_vector_store
            && !cached.is_empty()
        {
            let key = external_sync_key(&cfg.vector_store, &selected);
            let already = self
                .semantic_memory
                .external_synced
                .lock()
                .await
                .get(&key)
                .cloned()
                .unwrap_or_default();
            let backfill: Vec<VectorMemoryPoint> = rows
                .iter()
                .filter_map(|row| {
                    if already.contains(&row.id) {
                        return None;
                    }
                    let vector = cached.get(&row.id)?;
                    Some(VectorMemoryPoint {
                        memory_id: row.id,
                        scope_type: row.scope_type.clone(),
                        scope_key: row.scope_key.clone(),
                        model: selected.clone(),
                        content_fingerprint: content_fingerprint(&row.content),
                        vector: vector.clone(),
                    })
                })
                .take(QDRANT_SYNC_BATCH)
                .collect();
            if !backfill.is_empty() {
                match tokio::time::timeout(
                    Duration::from_secs(20),
                    vector_store.upsert_points(&cfg.vector_store, &backfill),
                )
                .await
                {
                    Ok(Ok(count)) => {
                        synced_existing = count;
                        let mut guard = self.semantic_memory.external_synced.lock().await;
                        let entry = guard.entry(key).or_default();
                        for p in &backfill {
                            entry.insert(p.memory_id);
                        }
                    }
                    _ => {
                        tracing::warn!("同步历史向量缓存到外部向量库失败，稍后重试");
                    }
                }
            }
        }

        let mut input = Vec::new();
        let mut source = Vec::new();
        let mut bytes = 0;
        for row in rows {
            if cached.contains_key(&row.id)
                || row.content.trim().is_empty()
                || row.content.len() > 8192
                || row.content.contains('\0')
            {
                continue;
            }
            if input.len() == 32 || bytes + row.content.len() > 128 * 1024 {
                break;
            }
            bytes += row.content.len();
            input.push(row.content.clone());
            source.push(row);
        }
        if input.is_empty() {
            return Ok(synced_existing);
        }
        let current = self.config.ai_settings().await;
        if self.memory_activity.generation() != generation
            || !current.enabled
            || !current.agent_memory_enabled
            || current.embedding_model_id != Some(model_id)
        {
            return Ok(synced_existing);
        }
        let batch = tokio::select! {
            _ = &mut changed => return Ok(synced_existing),
            result = tokio::time::timeout(Duration::from_secs(35), embeddings.embed(model_id, input)) => {
                result.map_err(|_| NuonoError::Validation("记忆 Embedding 请求超时".into()))??
            }
        };
        validate_vectors(&batch.vectors, source.len())?;
        let confirmed = tokio::select! {
            _ = &mut changed => return Ok(synced_existing),
            result = tokio::time::timeout(CALL_BUDGET, embeddings.describe(model_id)) => {
                result.map_err(|_| NuonoError::Validation("记忆 Embedding 请求超时".into()))??
            }
        };
        let latest = self.config.ai_settings().await;
        if batch.model != selected
            || confirmed != selected
            || self.memory_activity.generation() != generation
            || !latest.enabled
            || !latest.agent_memory_enabled
            || latest.embedding_model_id != Some(model_id)
        {
            return Ok(synced_existing);
        }
        *self.semantic_memory.dimensions.lock().await =
            Some((selected.clone(), batch.vectors[0].len()));
        let mut external_points = Vec::with_capacity(source.len());
        let mut records = Vec::with_capacity(source.len());
        for (row, vector) in source.into_iter().zip(batch.vectors) {
            let fingerprint = content_fingerprint(&row.content);
            if latest.vector_store.is_external_qdrant() {
                external_points.push(VectorMemoryPoint {
                    memory_id: row.id,
                    scope_type: row.scope_type,
                    scope_key: row.scope_key,
                    model: selected.clone(),
                    content_fingerprint: fingerprint.clone(),
                    vector: vector.clone(),
                });
            }
            records.push(MemoryEmbeddingRecord {
                memory_id: row.id,
                model: selected.clone(),
                content_fingerprint: fingerprint,
                vector,
            });
        }
        let saved = self.db.save_memory_embeddings(&records).await?;

        if latest.vector_store.is_external_qdrant()
            && let Some(vector_store) = &self.memory_vector_store
            && !external_points.is_empty()
        {
            match tokio::time::timeout(
                Duration::from_secs(20),
                vector_store.upsert_points(&latest.vector_store, &external_points),
            )
            .await
            {
                Ok(Ok(_)) => {
                    let key = external_sync_key(&latest.vector_store, &selected);
                    let mut guard = self.semantic_memory.external_synced.lock().await;
                    let entry = guard.entry(key).or_default();
                    for p in &external_points {
                        entry.insert(p.memory_id);
                    }
                }
                _ => {
                    tracing::warn!("外部向量库写入失败，已保留本地向量缓存并将在下次预热重试");
                }
            }
        }

        Ok(saved + synced_existing)
    }
}

#[cfg(test)]
mod tests {
    use super::coarse_candidate_limit;

    #[test]
    fn coarse_candidate_limit_keeps_requested_limit_above_rerank_cap() {
        // limit > 24 时旧实现 clamp(limit, 24) 因下限大于上限而 panic。
        assert_eq!(coarse_candidate_limit(50, true), 50);
        assert_eq!(coarse_candidate_limit(usize::MAX, true), usize::MAX);
    }

    #[test]
    fn coarse_candidate_limit_expands_candidates_within_cap() {
        assert_eq!(coarse_candidate_limit(10, true), 24);
        assert_eq!(coarse_candidate_limit(24, true), 24);
        assert_eq!(coarse_candidate_limit(0, true), 0);
    }

    #[test]
    fn coarse_candidate_limit_does_not_expand_without_rerank() {
        assert_eq!(coarse_candidate_limit(10, false), 10);
        assert_eq!(coarse_candidate_limit(50, false), 50);
        assert_eq!(coarse_candidate_limit(0, false), 0);
    }
}
