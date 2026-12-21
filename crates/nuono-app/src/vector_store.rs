//! 长期记忆向量存储引擎配置与抽象端口。
//!
//! 默认使用内置数据库（零外部依赖）；可选接入外部 Qdrant HTTP REST API（兼容 Qdrant Cloud 与自部署实例）。

use async_trait::async_trait;
use nuono_ai::embedding::EmbeddingModel;
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};

pub const VECTOR_STORE_API_KEY_SECRET: &str = "ai.vector_store.api_key";
pub const DEFAULT_QDRANT_COLLECTION: &str = "nuono_memories";
pub const DEFAULT_VECTOR_STORE_TIMEOUT_SECS: u64 = 5;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorStoreProvider {
    /// 内置数据库向量缓存表（默认，零外部依赖）。
    #[default]
    Builtin,
    /// 外部 Qdrant HTTP API（支持 Qdrant Cloud 域名或自部署）。
    Qdrant,
}

impl VectorStoreProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Qdrant => "qdrant",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VectorStoreSettings {
    pub provider: VectorStoreProvider,
    /// Qdrant 服务地址，例如 `https://<cluster>.cloud.qdrant.io:6333` 或 `http://127.0.0.1:6333`。
    pub endpoint: String,
    /// 存放记忆向量的集合名称（默认 `nuono_memories`）。
    pub collection: String,
    /// 可选访问密钥（持久化于 `runtime_secrets`，永不回写 `nuono.toml`）。
    pub api_key: Option<String>,
    /// 单次外部向量请求超时上限（秒，默认 5，范围 1..=60）。
    pub timeout_secs: u64,
}

impl Default for VectorStoreSettings {
    fn default() -> Self {
        Self {
            provider: VectorStoreProvider::Builtin,
            endpoint: String::new(),
            collection: DEFAULT_QDRANT_COLLECTION.to_string(),
            api_key: None,
            timeout_secs: DEFAULT_VECTOR_STORE_TIMEOUT_SECS,
        }
    }
}

impl std::fmt::Debug for VectorStoreSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorStoreSettings")
            .field("provider", &self.provider)
            .field("endpoint", &redact_endpoint(&self.endpoint))
            .field("collection", &self.collection)
            .field(
                "api_key",
                &self
                    .api_key
                    .as_deref()
                    .filter(|v| !v.trim().is_empty())
                    .map(|_| "[REDACTED]"),
            )
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

fn redact_endpoint(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match url::Url::parse(trimmed) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => "[REDACTED_ENDPOINT]".to_string(),
    }
}

/// 校验集合名称是否符合 Qdrant 命名规范（仅允许字母、数字、下划线与连字符）。
pub fn validate_collection_name(collection: &str) -> Result<String> {
    let trimmed = collection.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(NuonoError::ConfigValidation(
            "向量集合名称不能为空且长度不能超过 128 个字符".into(),
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(NuonoError::ConfigValidation(
            "向量集合名称仅支持英文字母、数字、下划线（_）和连字符（-）".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// 校验并规范化外部向量库 HTTP(S) 服务地址（移除末尾斜杠）。
pub fn normalize_endpoint(endpoint: &str) -> Result<String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err(NuonoError::ConfigValidation(
            "启用 Qdrant 外部向量库时必须填写服务地址（Endpoint）".into(),
        ));
    }
    if trimmed.len() > 1024
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(NuonoError::ConfigValidation(
            "向量库服务地址包含非法空白字符或长度超过 1024".into(),
        ));
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        NuonoError::ConfigValidation("向量库服务地址不是有效的 HTTP/HTTPS URL".into())
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(NuonoError::ConfigValidation(
            "向量库服务地址仅支持 http:// 或 https:// 协议".into(),
        ));
    }
    if parsed.host_str().is_none() {
        return Err(NuonoError::ConfigValidation(
            "向量库服务地址缺少主机名".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(NuonoError::ConfigValidation(
            "请勿在服务地址中嵌入账号密码，认证密钥请填写在 API Key 字段".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(NuonoError::ConfigValidation(
            "向量库服务地址不应包含查询参数或锚点".into(),
        ));
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

impl VectorStoreSettings {
    pub fn is_external_qdrant(&self) -> bool {
        self.provider == VectorStoreProvider::Qdrant
    }

    pub fn effective_collection(&self) -> &str {
        let trimmed = self.collection.trim();
        if trimmed.is_empty() {
            DEFAULT_QDRANT_COLLECTION
        } else {
            trimmed
        }
    }

    pub fn effective_timeout_secs(&self) -> u64 {
        self.timeout_secs.clamp(1, 60)
    }

    pub fn validate(&self) -> Result<()> {
        if !(1..=60).contains(&self.timeout_secs) {
            return Err(NuonoError::ConfigValidation(
                "向量库请求超时时间必须在 1 到 60 秒之间".into(),
            ));
        }
        if !self.collection.trim().is_empty() {
            validate_collection_name(&self.collection)?;
        }
        if self.provider == VectorStoreProvider::Qdrant {
            normalize_endpoint(&self.endpoint)?;
            validate_collection_name(self.effective_collection())?;
        } else if !self.endpoint.trim().is_empty() {
            normalize_endpoint(&self.endpoint)?;
        }
        Ok(())
    }
}

/// 写入外部向量库的记忆点位数据。
#[derive(Debug, Clone)]
pub struct VectorMemoryPoint {
    pub memory_id: i64,
    pub scope_type: String,
    pub scope_key: String,
    pub model: EmbeddingModel,
    pub content_fingerprint: String,
    pub vector: Vec<f32>,
}

/// 外部向量检索返回的候选命中（仅含记忆 ID 与相似度得分，正文与权限仍以主库为准）。
#[derive(Debug, Clone, PartialEq)]
pub struct VectorSearchHit {
    pub memory_id: i64,
    pub score: f64,
}

/// 向量库连通性测试结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VectorStoreTestReport {
    pub latency_ms: u64,
    pub collection_exists: bool,
    pub points_count: Option<u64>,
    pub vector_size: Option<usize>,
    pub detail: String,
}

/// 外部向量存储引擎抽象端口（由宿主侧按 HTTP 客户端实现并注入 AgentRuntime）。
#[async_trait]
pub trait MemoryVectorStorePort: Send + Sync {
    async fn upsert_points(
        &self,
        cfg: &VectorStoreSettings,
        points: &[VectorMemoryPoint],
    ) -> Result<usize>;

    async fn search_points(
        &self,
        cfg: &VectorStoreSettings,
        scopes: &[(String, String)],
        model: &EmbeddingModel,
        query_vector: &[f32],
        limit: usize,
        min_score: f64,
    ) -> Result<Vec<VectorSearchHit>>;

    async fn delete_points(&self, cfg: &VectorStoreSettings, memory_ids: &[i64]) -> Result<()>;

    async fn test_connection(&self, cfg: &VectorStoreSettings) -> Result<VectorStoreTestReport>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_builtin_settings_are_valid() {
        let cfg = VectorStoreSettings::default();
        assert_eq!(cfg.provider, VectorStoreProvider::Builtin);
        assert_eq!(cfg.effective_collection(), "nuono_memories");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn qdrant_requires_valid_http_or_https_endpoint_and_safe_collection() {
        let mut cfg = VectorStoreSettings {
            provider: VectorStoreProvider::Qdrant,
            endpoint: "https://demo-cluster.us-east4-0.gcp.cloud.qdrant.io:6333/".into(),
            collection: "nuono_memories_v1".into(),
            api_key: Some("qdrant-secret".into()),
            timeout_secs: 5,
        };
        assert!(cfg.validate().is_ok());
        assert_eq!(
            normalize_endpoint(&cfg.endpoint).unwrap(),
            "https://demo-cluster.us-east4-0.gcp.cloud.qdrant.io:6333"
        );

        cfg.endpoint = "http://user:pass@127.0.0.1:6333".into();
        assert!(cfg.validate().is_err());

        cfg.endpoint = "http://127.0.0.1:6333".into();
        cfg.collection = "../evil".into();
        assert!(cfg.validate().is_err());
    }
}
