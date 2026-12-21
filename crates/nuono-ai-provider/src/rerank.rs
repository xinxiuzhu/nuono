//! 通用重排序（Rerank）HTTP 传输层，兼容 OpenAI / Cohere / Jina / SiliconFlow / vLLM 标准 `/rerank` 接口。
use nuono_ai::AiError;
use nuono_ai::rerank::{RerankHit, validate_and_sort_hits};
use serde_json::{Value, json};
use std::time::Duration;

const RESPONSE_LIMIT: usize = 2 * 1024 * 1024;

fn invalid() -> AiError {
    AiError::RequestFailed("重排序模型配置或响应无效".into())
}

pub fn endpoint(base: &str) -> Result<reqwest::Url, AiError> {
    let base = base.trim().trim_end_matches('/');
    let base = base
        .strip_suffix("/chat/completions")
        .or_else(|| base.strip_suffix("/responses"))
        .or_else(|| base.strip_suffix("/embeddings"))
        .unwrap_or(base);
    let path = if base.ends_with("/rerank") {
        base.to_owned()
    } else {
        format!("{base}/rerank")
    };
    validate_endpoint_url(&path)
}

pub fn endpoint_for_protocol(base: &str, protocol: &str) -> Result<reqwest::Url, AiError> {
    match protocol {
        "openai_compatible" | "responses" => endpoint(base),
        _ => Err(AiError::RequestFailed(
            "当前协议不支持重排序接口，请改用 OpenAI 兼容渠道".into(),
        )),
    }
}

fn validate_endpoint_url(path: &str) -> Result<reqwest::Url, AiError> {
    let url = reqwest::Url::parse(path).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    Ok(url)
}

/// 按接口协议执行重排序请求并上报用量统计。
#[allow(clippy::too_many_arguments)]
pub async fn rerank_for_protocol_with_usage(
    client: &reqwest::Client,
    base: &str,
    protocol: &str,
    model: &str,
    api_key: &str,
    query: &str,
    documents: &[String],
    top_n: usize,
    tracking: Option<crate::usage::UsageTracking>,
) -> Result<Vec<RerankHit>, AiError> {
    let url = endpoint_for_protocol(base, protocol)?;
    let bounded_top_n = top_n.clamp(1, documents.len());
    let mut attempt =
        crate::usage::Attempt::new(tracking, model, nuono_ai::usage::UsageOperation::Rerank);
    let result = async {
        let mut response = client
            .post(url)
            .bearer_auth(api_key)
            .json(&json!({
                "model": model,
                "query": query,
                "documents": documents,
                "top_n": bounded_top_n,
                "return_documents": false,
            }))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|_| invalid())?;
        if response.status() != reqwest::StatusCode::OK
            || response
                .content_length()
                .is_some_and(|bytes| bytes > RESPONSE_LIMIT as u64)
        {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
            if chunk.len() > RESPONSE_LIMIT.saturating_sub(bytes.len()) {
                return Err(invalid());
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        attempt.report(crate::usage::embedding_usage(&value));
        parse_rerank_response(&value, documents.len())
    }
    .await;
    attempt.finish(if result.is_ok() {
        nuono_ai::usage::UsageOutcome::Succeeded
    } else {
        nuono_ai::usage::UsageOutcome::Failed
    });
    result
}

fn parse_rerank_response(value: &Value, doc_count: usize) -> Result<Vec<RerankHit>, AiError> {
    let items = value
        .get("results")
        .or_else(|| value.get("data"))
        .or_else(|| value.pointer("/output/results"))
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let mut hits = Vec::with_capacity(items.len());
    for item in items {
        let index = item
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(invalid)?;
        let score = item
            .get("relevance_score")
            .or_else(|| item.get("score"))
            .and_then(Value::as_f64)
            .ok_or_else(invalid)?;
        hits.push(RerankHit { index, score });
    }
    validate_and_sort_hits(hits, doc_count).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_normalizes_common_base_paths() {
        assert_eq!(
            endpoint("https://api.siliconflow.cn/v1").unwrap().as_str(),
            "https://api.siliconflow.cn/v1/rerank"
        );
        assert_eq!(
            endpoint("https://api.example.com/v1/chat/completions")
                .unwrap()
                .as_str(),
            "https://api.example.com/v1/rerank"
        );
        assert_eq!(
            endpoint("https://api.example.com/v1/rerank")
                .unwrap()
                .as_str(),
            "https://api.example.com/v1/rerank"
        );
        assert!(endpoint_for_protocol("https://api.example.com/v1", "anthropic").is_err());
    }

    #[test]
    fn parses_standard_and_score_alias_responses() {
        let std_resp = json!({
            "results": [
                {"index": 1, "relevance_score": 0.25},
                {"index": 0, "relevance_score": 0.91}
            ]
        });
        let hits = parse_rerank_response(&std_resp, 2).unwrap();
        assert_eq!(hits[0].index, 0);
        assert_eq!(hits[1].index, 1);

        let alias_resp = json!({
            "output": {
                "results": [
                    {"index": 0, "score": 0.77}
                ]
            }
        });
        let hits = parse_rerank_response(&alias_resp, 2).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].index, 0);
    }
}
