//! 通用文档重排序（Rerank）端口与输入/输出契约校验。
use nuono_error::{NuonoError, Result};
use std::collections::HashSet;

pub const MAX_RERANK_DOCUMENTS: usize = 64;
pub const MAX_RERANK_QUERY_BYTES: usize = 4096;
pub const MAX_RERANK_DOC_BYTES: usize = 8192;
pub const MAX_RERANK_BATCH_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RerankModel {
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub id: i64,
    pub model: String,
    /// 由宿主生成的端点与模型配置修订标识，不含任何敏感凭据。
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RerankHit {
    pub index: usize,
    pub score: f64,
}

#[derive(Clone, Debug)]
pub struct RerankBatch {
    pub model: RerankModel,
    /// 已按相关度从高到低排好序的命中索引与分数。
    pub hits: Vec<RerankHit>,
}

/// 由宿主提供的重排序模型调用接口，调用方不会接触到模型的 API Key。
#[async_trait::async_trait]
pub trait RerankPort: Send + Sync {
    async fn describe(&self, model_id: i64) -> Result<RerankModel>;
    async fn rerank(
        &self,
        model_id: i64,
        query: &str,
        documents: &[String],
        top_n: usize,
    ) -> Result<RerankBatch>;
}

pub fn validate_input(
    model_id: i64,
    query: &str,
    documents: &[String],
    top_n: usize,
) -> Result<()> {
    if model_id <= 0
        || top_n == 0
        || query.trim().is_empty()
        || query.len() > MAX_RERANK_QUERY_BYTES
        || query.contains('\0')
        || documents.is_empty()
        || documents.len() > MAX_RERANK_DOCUMENTS
        || documents.iter().any(|doc| {
            doc.trim().is_empty() || doc.len() > MAX_RERANK_DOC_BYTES || doc.contains('\0')
        })
        || documents.iter().map(String::len).sum::<usize>() > MAX_RERANK_BATCH_BYTES
    {
        return Err(NuonoError::Validation(
            "重排序输入超出批量约束或包含无效字符".into(),
        ));
    }
    Ok(())
}

pub fn validate_and_sort_hits(
    mut hits: Vec<RerankHit>,
    doc_count: usize,
) -> Result<Vec<RerankHit>> {
    if hits.is_empty() || hits.len() > doc_count {
        return Err(NuonoError::Validation("重排序响应条目数量无效".into()));
    }
    let mut seen = HashSet::with_capacity(hits.len());
    for hit in &hits {
        if hit.index >= doc_count || !hit.score.is_finite() || !seen.insert(hit.index) {
            return Err(NuonoError::Validation(
                "重排序响应包含无效索引或分数".into(),
            ));
        }
    }
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.index.cmp(&b.index))
    });
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_input_bounds_and_sorts_hits_deterministically() {
        assert!(validate_input(1, "咖啡", &["拿铁".into(), "乌龙茶".into()], 2).is_ok());
        assert!(validate_input(0, "咖啡", &["拿铁".into()], 1).is_err());
        assert!(validate_input(1, "   ", &["拿铁".into()], 1).is_err());
        assert!(validate_input(1, "咖啡", &[], 1).is_err());
        assert!(validate_input(1, "咖啡", &["拿铁".into()], 0).is_err());

        let sorted = validate_and_sort_hits(
            vec![
                RerankHit {
                    index: 1,
                    score: 0.4,
                },
                RerankHit {
                    index: 0,
                    score: 0.9,
                },
            ],
            2,
        )
        .unwrap();
        assert_eq!(sorted[0].index, 0);
        assert_eq!(sorted[1].index, 1);

        // 越界、重复与 NaN 分数必须被拒绝。
        assert!(
            validate_and_sort_hits(
                vec![RerankHit {
                    index: 2,
                    score: 0.5
                }],
                2
            )
            .is_err()
        );
        assert!(
            validate_and_sort_hits(
                vec![
                    RerankHit {
                        index: 0,
                        score: 0.5
                    },
                    RerankHit {
                        index: 0,
                        score: 0.8
                    },
                ],
                2,
            )
            .is_err()
        );
        assert!(
            validate_and_sort_hits(
                vec![RerankHit {
                    index: 0,
                    score: f64::NAN
                }],
                2
            )
            .is_err()
        );
    }
}
