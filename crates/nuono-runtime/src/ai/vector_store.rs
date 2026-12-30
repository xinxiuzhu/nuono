//! 外部向量存储（Qdrant HTTP REST API）客户端实现。
//!
//! 同时兼容 Qdrant Cloud 托管集群（HTTPS 域名 + `api-key` 请求头）与自部署 Qdrant 实例；
//! 不引入额外 gRPC 依赖，直接复用 `reqwest`，所有网络异常均由上层安全降级。

use async_trait::async_trait;
use nuono_ai::embedding::EmbeddingModel;
use nuono_app::vector_store::{
    MemoryVectorStorePort, VectorMemoryPoint, VectorSearchHit, VectorStoreSettings,
    VectorStoreTestReport, normalize_endpoint, validate_collection_name,
};
use nuono_error::{NuonoError, Result};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::RwLock;

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_VERIFIED_COLLECTIONS: usize = 128;

pub struct QdrantVectorStore {
    /// 记录已经核验或创建完成的 `(endpoint, collection, dim)`，避免每次批量写入重复探测集合。
    verified_collections: RwLock<HashSet<(String, String, usize)>>,
}

pub fn for_memory() -> Arc<dyn MemoryVectorStorePort> {
    Arc::new(QdrantVectorStore::new())
}

impl Default for QdrantVectorStore {
    fn default() -> Self {
        Self::new()
    }
}

impl QdrantVectorStore {
    pub fn new() -> Self {
        Self {
            verified_collections: RwLock::new(HashSet::new()),
        }
    }

    fn client(&self) -> Result<&'static reqwest::Client> {
        crate::ai::shared_strict_http_client()
            .map_err(|_| NuonoError::Internal("向量库 HTTP 客户端不可用".into()))
    }

    async fn record_verified_collection(&self, cache_key: (String, String, usize)) {
        let mut verified = self.verified_collections.write().await;
        if verified.len() >= MAX_VERIFIED_COLLECTIONS {
            verified.clear();
            verified.shrink_to_fit();
        }
        verified.insert(cache_key);
    }

    fn apply_headers(
        builder: reqwest::RequestBuilder,
        cfg: &VectorStoreSettings,
    ) -> reqwest::RequestBuilder {
        let builder = builder.timeout(Duration::from_secs(cfg.effective_timeout_secs()));
        if let Some(key) = cfg
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            builder.header("api-key", key)
        } else {
            builder
        }
    }

    async fn read_json_bounded(response: reqwest::Response) -> Result<Value> {
        let mut response = response;
        let mut buf = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| NuonoError::Internal("读取 Qdrant 响应流失败".into()))?
        {
            if buf.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(NuonoError::Validation("Qdrant 响应体积超过限制".into()));
            }
            buf.extend_from_slice(&chunk);
        }
        if buf.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&buf)
            .map_err(|_| NuonoError::Validation("Qdrant 返回了无法解析的 JSON 响应".into()))
    }

    fn map_http_error(status: reqwest::StatusCode, body: &Value) -> NuonoError {
        let detail = body
            .pointer("/status/error")
            .and_then(Value::as_str)
            .or_else(|| body.get("error").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match status.as_u16() {
            401 | 403 => NuonoError::Validation("Qdrant 鉴权失败，请检查 API Key 是否正确".into()),
            404 => NuonoError::Validation("Qdrant 目标集合或接口不存在".into()),
            code => {
                if let Some(msg) = detail {
                    let short: String = msg.chars().take(160).collect();
                    NuonoError::Validation(format!("Qdrant 请求失败（HTTP {code}）：{short}"))
                } else {
                    NuonoError::Validation(format!("Qdrant 请求失败（HTTP {code}）"))
                }
            }
        }
    }

    /// 核验目标集合是否存在且维度匹配；若集合不存在则按 Cosine 距离自动创建并建立筛选字段索引。
    async fn ensure_collection(
        &self,
        cfg: &VectorStoreSettings,
        endpoint: &str,
        collection: &str,
        dim: usize,
    ) -> Result<()> {
        if dim == 0 {
            return Err(NuonoError::Validation("向量维度不能为 0".into()));
        }
        let cache_key = (endpoint.to_string(), collection.to_string(), dim);
        if self.verified_collections.read().await.contains(&cache_key) {
            return Ok(());
        }

        let client = self.client()?;
        let url = format!("{endpoint}/collections/{collection}");
        let resp = Self::apply_headers(client.get(&url), cfg)
            .send()
            .await
            .map_err(|_| NuonoError::Validation("连接 Qdrant 服务失败或超时".into()))?;
        let status = resp.status();
        let body = Self::read_json_bounded(resp).await.unwrap_or(Value::Null);

        if status.is_success() {
            if let Some(existing_size) = extract_collection_vector_size(&body)
                && existing_size != dim
            {
                return Err(NuonoError::Validation(format!(
                    "Qdrant 集合「{collection}」维度为 {existing_size}，与当前嵌入模型维度 {dim} 不一致；请更换新集合名或重建集合"
                )));
            }
            self.record_verified_collection(cache_key).await;
            return Ok(());
        }

        if status != reqwest::StatusCode::NOT_FOUND {
            return Err(Self::map_http_error(status, &body));
        }

        // 集合不存在时自动创建，采用余弦相似度距离。
        let create_resp = Self::apply_headers(client.put(&url), cfg)
            .json(&json!({
                "vectors": {
                    "size": dim,
                    "distance": "Cosine"
                }
            }))
            .send()
            .await
            .map_err(|_| NuonoError::Validation("创建 Qdrant 集合失败或超时".into()))?;
        let create_status = create_resp.status();
        let create_body = Self::read_json_bounded(create_resp)
            .await
            .unwrap_or(Value::Null);
        if !create_status.is_success() && create_status != reqwest::StatusCode::CONFLICT {
            return Err(Self::map_http_error(create_status, &create_body));
        }

        // 为作用域与模型版本字段创建 payload 索引（尽力而为，兼容 Qdrant Cloud 严格索引过滤要求）。
        for (field_name, field_schema) in [
            ("scope_type", "keyword"),
            ("scope_key", "keyword"),
            ("model_revision", "keyword"),
            ("model_id", "integer"),
        ] {
            let index_url = format!("{endpoint}/collections/{collection}/index?wait=true");
            let _ = Self::apply_headers(client.put(&index_url), cfg)
                .json(&json!({
                    "field_name": field_name,
                    "field_schema": field_schema,
                }))
                .send()
                .await;
        }

        self.record_verified_collection(cache_key).await;
        Ok(())
    }
}

/// 构造严格的 Qdrant 过滤条件：限定当前嵌入模型及修订版本，且仅匹配允许的作用域列表。
pub(crate) fn build_search_filter(scopes: &[(String, String)], model: &EmbeddingModel) -> Value {
    let scope_clauses: Vec<Value> = scopes
        .iter()
        .map(|(scope_type, scope_key)| {
            json!({
                "must": [
                    { "key": "scope_type", "match": { "value": scope_type } },
                    { "key": "scope_key", "match": { "value": scope_key } }
                ]
            })
        })
        .collect();
    json!({
        "must": [
            { "key": "model_id", "match": { "value": model.id } },
            { "key": "model_revision", "match": { "value": model.revision } },
            { "should": scope_clauses }
        ]
    })
}

pub(crate) fn extract_collection_vector_size(body: &Value) -> Option<usize> {
    body.pointer("/result/config/params/vectors/size")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
}

pub(crate) fn extract_collection_points_count(body: &Value) -> Option<u64> {
    body.pointer("/result/points_count")
        .and_then(Value::as_u64)
        .or_else(|| {
            body.pointer("/result/vectors_count")
                .and_then(Value::as_u64)
        })
}

pub(crate) fn parse_search_hits(body: &Value) -> Vec<VectorSearchHit> {
    let Some(items) = body.get("result").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let memory_id = item.get("id").and_then(|id| {
                id.as_i64()
                    .or_else(|| id.as_u64().and_then(|u| i64::try_from(u).ok()))
                    .or_else(|| id.as_str().and_then(|s| s.parse::<i64>().ok()))
            })?;
            if memory_id <= 0 {
                return None;
            }
            let score = item.get("score").and_then(Value::as_f64)?;
            if !score.is_finite() {
                return None;
            }
            Some(VectorSearchHit { memory_id, score })
        })
        .collect()
}

#[async_trait]
impl MemoryVectorStorePort for QdrantVectorStore {
    async fn upsert_points(
        &self,
        cfg: &VectorStoreSettings,
        points: &[VectorMemoryPoint],
    ) -> Result<usize> {
        let valid_points: Vec<&VectorMemoryPoint> = points
            .iter()
            .filter(|p| p.memory_id > 0 && !p.vector.is_empty())
            .collect();
        if valid_points.is_empty() {
            return Ok(0);
        }
        let endpoint = normalize_endpoint(&cfg.endpoint)?;
        let collection = validate_collection_name(cfg.effective_collection())?;
        let dim = valid_points[0].vector.len();
        self.ensure_collection(cfg, &endpoint, &collection, dim)
            .await?;

        let payload_points: Vec<Value> = valid_points
            .iter()
            .filter(|p| p.vector.len() == dim)
            .map(|p| {
                json!({
                    "id": p.memory_id as u64,
                    "vector": p.vector,
                    "payload": {
                        "memory_id": p.memory_id,
                        "scope_type": p.scope_type,
                        "scope_key": p.scope_key,
                        "model_id": p.model.id,
                        "model_name": p.model.model,
                        "model_revision": p.model.revision,
                        "content_fingerprint": p.content_fingerprint,
                    }
                })
            })
            .collect();
        let count = payload_points.len();
        if count == 0 {
            return Ok(0);
        }

        let client = self.client()?;
        let url = format!("{endpoint}/collections/{collection}/points?wait=true");
        let resp = Self::apply_headers(client.put(&url), cfg)
            .json(&json!({ "points": payload_points }))
            .send()
            .await
            .map_err(|_| NuonoError::Validation("向 Qdrant 写入记忆向量失败或超时".into()))?;
        let status = resp.status();
        let body = Self::read_json_bounded(resp).await.unwrap_or(Value::Null);
        if status == reqwest::StatusCode::NOT_FOUND {
            // 集合可能在外部被重建，清理缓存后重试一次。
            self.verified_collections.write().await.remove(&(
                endpoint.clone(),
                collection.clone(),
                dim,
            ));
            self.ensure_collection(cfg, &endpoint, &collection, dim)
                .await?;
            let retry = Self::apply_headers(client.put(&url), cfg)
                .json(&json!({ "points": payload_points }))
                .send()
                .await
                .map_err(|_| NuonoError::Validation("向 Qdrant 写入记忆向量失败或超时".into()))?;
            let retry_status = retry.status();
            let retry_body = Self::read_json_bounded(retry).await.unwrap_or(Value::Null);
            if !retry_status.is_success() {
                return Err(Self::map_http_error(retry_status, &retry_body));
            }
            return Ok(count);
        }
        if !status.is_success() {
            return Err(Self::map_http_error(status, &body));
        }
        Ok(count)
    }

    async fn search_points(
        &self,
        cfg: &VectorStoreSettings,
        scopes: &[(String, String)],
        model: &EmbeddingModel,
        query_vector: &[f32],
        limit: usize,
        min_score: f64,
    ) -> Result<Vec<VectorSearchHit>> {
        if scopes.is_empty() || query_vector.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let endpoint = normalize_endpoint(&cfg.endpoint)?;
        let collection = validate_collection_name(cfg.effective_collection())?;
        let client = self.client()?;
        let url = format!("{endpoint}/collections/{collection}/points/search");
        let mut request = json!({
            "vector": query_vector,
            "limit": limit.min(128),
            "with_payload": false,
            "with_vector": false,
            "filter": build_search_filter(scopes, model),
        });
        if min_score.is_finite() && min_score > 0.0 {
            request["score_threshold"] = json!(min_score);
        }

        let resp = Self::apply_headers(client.post(&url), cfg)
            .json(&request)
            .send()
            .await
            .map_err(|_| NuonoError::Validation("查询 Qdrant 向量失败或超时".into()))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        let body = Self::read_json_bounded(resp).await?;
        if !status.is_success() {
            return Err(Self::map_http_error(status, &body));
        }
        Ok(parse_search_hits(&body))
    }

    async fn delete_points(&self, cfg: &VectorStoreSettings, memory_ids: &[i64]) -> Result<()> {
        let ids: Vec<u64> = memory_ids
            .iter()
            .copied()
            .filter(|id| *id > 0)
            .map(|id| id as u64)
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let endpoint = normalize_endpoint(&cfg.endpoint)?;
        let collection = validate_collection_name(cfg.effective_collection())?;
        let client = self.client()?;
        let url = format!("{endpoint}/collections/{collection}/points/delete?wait=false");
        let resp = Self::apply_headers(client.post(&url), cfg)
            .json(&json!({ "points": ids }))
            .send()
            .await
            .map_err(|_| NuonoError::Validation("删除 Qdrant 向量点位失败或超时".into()))?;
        let status = resp.status();
        if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        let body = Self::read_json_bounded(resp).await.unwrap_or(Value::Null);
        Err(Self::map_http_error(status, &body))
    }

    async fn test_connection(&self, cfg: &VectorStoreSettings) -> Result<VectorStoreTestReport> {
        let endpoint = normalize_endpoint(&cfg.endpoint)?;
        let collection = validate_collection_name(cfg.effective_collection())?;
        let client = self.client()?;
        let started = Instant::now();

        let col_url = format!("{endpoint}/collections/{collection}");
        let resp = Self::apply_headers(client.get(&col_url), cfg)
            .send()
            .await
            .map_err(|_| {
                NuonoError::Validation(
                    "无法连接到 Qdrant 服务，请检查地址、端口与网络连通性".into(),
                )
            })?;
        let status = resp.status();
        let body = Self::read_json_bounded(resp).await.unwrap_or(Value::Null);
        let latency_ms = started.elapsed().as_millis() as u64;

        if status.is_success() {
            let points_count = extract_collection_points_count(&body);
            let vector_size = extract_collection_vector_size(&body);
            let detail = match (vector_size, points_count) {
                (Some(dim), Some(count)) => {
                    format!("集合「{collection}」已就绪（维度 {dim}，当前 {count} 条向量）")
                }
                (Some(dim), None) => format!("集合「{collection}」已就绪（维度 {dim}）"),
                (None, Some(count)) => format!("集合「{collection}」已就绪（当前 {count} 条向量）"),
                (None, None) => format!("集合「{collection}」已就绪"),
            };
            return Ok(VectorStoreTestReport {
                latency_ms,
                collection_exists: true,
                points_count,
                vector_size,
                detail,
            });
        }

        if status == reqwest::StatusCode::NOT_FOUND {
            // 集合尚未创建时，探测 `/collections` 验证地址与 API Key 确实有效。
            let list_url = format!("{endpoint}/collections");
            let list_resp = Self::apply_headers(client.get(&list_url), cfg)
                .send()
                .await
                .map_err(|_| {
                    NuonoError::Validation("无法连接到 Qdrant 集合接口，请检查地址是否正确".into())
                })?;
            let list_status = list_resp.status();
            let list_body = Self::read_json_bounded(list_resp)
                .await
                .unwrap_or(Value::Null);
            let latency_ms = started.elapsed().as_millis() as u64;
            if list_status.is_success() {
                return Ok(VectorStoreTestReport {
                    latency_ms,
                    collection_exists: false,
                    points_count: Some(0),
                    vector_size: None,
                    detail: format!(
                        "服务连接正常；集合「{collection}」尚未创建，首次预热记忆向量时将自动创建"
                    ),
                });
            }
            return Err(Self::map_http_error(list_status, &list_body));
        }

        Err(Self::map_http_error(status, &body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_filter_enforces_model_revision_and_scope_isolation() {
        let model = EmbeddingModel {
            id: 7,
            model: "BAAI/bge-m3".into(),
            revision: "rev-abc".into(),
        };
        let scopes = vec![
            ("group".to_string(), "group:100".to_string()),
            ("user".to_string(), "account:5".to_string()),
        ];
        let filter = build_search_filter(&scopes, &model);
        let must = filter["must"].as_array().expect("must array");
        assert_eq!(must.len(), 3);
        assert_eq!(must[0]["key"], "model_id");
        assert_eq!(must[0]["match"]["value"], 7);
        assert_eq!(must[1]["key"], "model_revision");
        assert_eq!(must[1]["match"]["value"], "rev-abc");
        let should = must[2]["should"].as_array().expect("should array");
        assert_eq!(should.len(), 2);
        assert_eq!(should[0]["must"][0]["match"]["value"], "group");
        assert_eq!(should[0]["must"][1]["match"]["value"], "group:100");
        assert_eq!(should[1]["must"][0]["match"]["value"], "user");
        assert_eq!(should[1]["must"][1]["match"]["value"], "account:5");
    }

    #[test]
    fn parses_qdrant_search_hits_and_collection_metadata() {
        let search_body = json!({
            "result": [
                { "id": 42, "score": 0.91 },
                { "id": "88", "score": 0.76 },
                { "id": -1, "score": 0.99 },
                { "id": 99, "score": null }
            ],
            "status": "ok"
        });
        let hits = parse_search_hits(&search_body);
        assert_eq!(
            hits,
            vec![
                VectorSearchHit {
                    memory_id: 42,
                    score: 0.91
                },
                VectorSearchHit {
                    memory_id: 88,
                    score: 0.76
                },
            ]
        );

        let col_body = json!({
            "result": {
                "points_count": 256,
                "config": {
                    "params": {
                        "vectors": {
                            "size": 1024,
                            "distance": "Cosine"
                        }
                    }
                }
            }
        });
        assert_eq!(extract_collection_vector_size(&col_body), Some(1024));
        assert_eq!(extract_collection_points_count(&col_body), Some(256));
    }
}
