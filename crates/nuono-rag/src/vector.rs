use std::collections::BTreeMap;

use crate::{Chunk, RagError, Result};

/// 单篇文档的最佳匹配分块结果；具体的展示与分页由调用方控制。
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit<'a> {
    pub document_id: &'a str,
    pub score: f64,
    pub matched_section: usize,
}

/// 精确余弦相似度检索，按文档 ID 去重（保留最高分分块），平局时按文档 ID 确定性排序。
pub fn cosine_search<'a>(
    chunks: &'a [Chunk],
    vectors: &[Vec<f32>],
    query: &[f32],
    limit: usize,
    threshold: f64,
) -> Result<Vec<SearchHit<'a>>> {
    if limit == 0 || !threshold.is_finite() || !(-1.0..=1.0).contains(&threshold) {
        return Err(RagError::InvalidQuery);
    }
    if vectors.len() != chunks.len() {
        return Err(RagError::InvalidVectors);
    }
    let scores = cosine_scores(vectors, query)?;
    let mut best = BTreeMap::<&str, (f64, usize)>::new();
    for (chunk, score) in chunks.iter().zip(scores) {
        if score >= threshold {
            let entry = best.entry(&chunk.id).or_insert((score, chunk.section));
            if score > entry.0 {
                *entry = (score, chunk.section);
            }
        }
    }
    let mut best = best.into_iter().collect::<Vec<_>>();
    best.sort_by(|(a, (sa, _)), (b, (sb, _))| sb.total_cmp(sa).then_with(|| a.cmp(b)));
    Ok(best
        .into_iter()
        .take(limit)
        .map(|(document_id, (score, matched_section))| SearchHit {
            document_id,
            score,
            matched_section,
        })
        .collect())
}

/// 按输入顺序计算每行向量与查询向量的精确余弦相似度。
///
/// 语料向量与查询向量均须为有限浮点数且范数非零；调用方需在调用前自行校验向量配额。
/// 单遍扫描同时完成有限性校验、范数平方与点积累积，消除多余的内存遍扫。
pub fn cosine_scores(vectors: &[Vec<f32>], query: &[f32]) -> Result<Vec<f64>> {
    let dimensions = vectors.first().map_or(0, Vec::len);
    if vectors.is_empty() || !(1..=4096).contains(&dimensions) {
        return Err(RagError::InvalidVectors);
    }

    let query_valid_len = query.len() == dimensions;
    let mut query_norm_sq = 0.0f64;
    let mut query_finite = true;
    if query_valid_len {
        for &value in query {
            if !value.is_finite() {
                query_finite = false;
                break;
            }
            let q = f64::from(value);
            query_norm_sq += q * q;
        }
    }
    if !query_valid_len || !query_finite || query_norm_sq <= f64::EPSILON {
        // 保持既有错误优先级：先确认语料向量自身合法，再报告查询向量无效。
        nuono_ai::embedding::validate_vectors(vectors, vectors.len())
            .map_err(|_| RagError::InvalidVectors)?;
        return Err(RagError::InvalidQueryVector);
    }
    let query_norm = query_norm_sq.sqrt();

    let mut scores = Vec::with_capacity(vectors.len());
    for vector in vectors {
        if vector.len() != dimensions {
            return Err(RagError::InvalidVectors);
        }
        let mut norm_sq = 0.0f64;
        let mut dot = 0.0f64;
        for (&q_raw, &v_raw) in query.iter().zip(vector.iter()) {
            if !v_raw.is_finite() {
                return Err(RagError::InvalidVectors);
            }
            let v = f64::from(v_raw);
            let q = f64::from(q_raw);
            norm_sq += v * v;
            dot += q * v;
        }
        if norm_sq <= f64::EPSILON {
            return Err(RagError::InvalidVectors);
        }
        let score = (dot / (query_norm * norm_sq.sqrt())).clamp(-1.0, 1.0);
        if !score.is_finite() {
            return Err(RagError::InvalidSimilarity);
        }
        scores.push(score);
    }
    Ok(scores)
}

/// 预归一化连续平坦矩阵，面向重复检索同一语料块的场景：
/// 连续内存布局利于编译器自动向量化，检索时只需单次点积，无需重复开方或逐行解引用。
#[derive(Clone, Debug)]
pub struct NormalizedFlatVectors {
    dimensions: usize,
    rows: usize,
    data: Vec<f32>,
}

impl NormalizedFlatVectors {
    /// 将一组经校验的向量预归一化并打包为连续 `Vec<f32>` 缓冲。
    pub fn from_vectors(vectors: &[Vec<f32>]) -> Result<Self> {
        let dimensions = vectors.first().map_or(0, Vec::len);
        if vectors.is_empty() || !(1..=4096).contains(&dimensions) {
            return Err(RagError::InvalidVectors);
        }
        let mut data = Vec::with_capacity(vectors.len() * dimensions);
        for vector in vectors {
            if vector.len() != dimensions {
                return Err(RagError::InvalidVectors);
            }
            let mut norm_sq = 0.0f64;
            for &value in vector {
                if !value.is_finite() {
                    return Err(RagError::InvalidVectors);
                }
                let v = f64::from(value);
                norm_sq += v * v;
            }
            if norm_sq <= f64::EPSILON {
                return Err(RagError::InvalidVectors);
            }
            let inv_norm = 1.0 / norm_sq.sqrt();
            for &value in vector {
                data.push((f64::from(value) * inv_norm) as f32);
            }
        }
        Ok(Self {
            dimensions,
            rows: vectors.len(),
            data,
        })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.rows
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    #[must_use]
    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    /// 以单次连续内存点积计算查询向量与所有预归一化向量的余弦相似度。
    pub fn scores(&self, query: &[f32]) -> Result<Vec<f64>> {
        if query.len() != self.dimensions {
            return Err(RagError::InvalidQueryVector);
        }
        let mut query_norm_sq = 0.0f64;
        for &value in query {
            if !value.is_finite() {
                return Err(RagError::InvalidQueryVector);
            }
            let q = f64::from(value);
            query_norm_sq += q * q;
        }
        if query_norm_sq <= f64::EPSILON {
            return Err(RagError::InvalidQueryVector);
        }
        let inv_q_norm = 1.0 / query_norm_sq.sqrt();
        let q_unit: Vec<f64> = query.iter().map(|&v| f64::from(v) * inv_q_norm).collect();

        let mut scores = Vec::with_capacity(self.rows);
        for row in self.data.chunks_exact(self.dimensions) {
            let dot: f64 = row
                .iter()
                .zip(q_unit.iter())
                .map(|(&v, &q)| f64::from(v) * q)
                .sum();
            let score = dot.clamp(-1.0, 1.0);
            if !score.is_finite() {
                return Err(RagError::InvalidSimilarity);
            }
            scores.push(score);
        }
        Ok(scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: &str, section: usize) -> Chunk {
        Chunk {
            id: id.into(),
            kind: "text".into(),
            title: id.into(),
            subtitle: "".into(),
            source_key: "test".into(),
            section,
            sections: 2,
            text: "text".into(),
            embedding_text: "text".into(),
            metadata: serde_json::Value::Null,
        }
    }

    #[test]
    fn analytical_cosine_scores_deduplicate_documents_and_keep_deterministic_ties() {
        let chunks = [chunk("a", 1), chunk("a", 2), chunk("b", 1), chunk("c", 1)];
        let vectors = vec![
            vec![0.0, 1.0],
            vec![1.0, 0.0],
            vec![1.0, 0.0],
            vec![-1.0, 0.0],
        ];
        let result = cosine_search(&chunks, &vectors, &[1.0, 0.0], 4, -1.0).unwrap();
        assert_eq!(
            result,
            [
                SearchHit {
                    document_id: "a",
                    score: 1.0,
                    matched_section: 2
                },
                SearchHit {
                    document_id: "b",
                    score: 1.0,
                    matched_section: 1
                },
                SearchHit {
                    document_id: "c",
                    score: -1.0,
                    matched_section: 1
                }
            ]
        );
        assert_eq!(
            cosine_search(&chunks, &vectors, &[1.0, 0.0], 1, 0.5)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn normalized_flat_vectors_match_cosine_scores_within_f32_precision() {
        let vectors = vec![
            vec![1.5, -2.25, 0.75, 4.0],
            vec![-3.0, 0.5, 2.0, -1.0],
            vec![0.25, 0.25, 0.25, 0.25],
        ];
        let query = [0.8, -1.2, 0.5, 2.1];
        let expected = cosine_scores(&vectors, &query).unwrap();
        let flat = NormalizedFlatVectors::from_vectors(&vectors).unwrap();
        assert!(!flat.is_empty());
        assert_eq!(flat.len(), 3);
        assert_eq!(flat.dimensions(), 4);
        let actual = flat.scores(&query).unwrap();
        for (a, b) in actual.iter().zip(expected.iter()) {
            assert!(
                (a - b).abs() < 1e-6,
                "平坦矩阵分数 {a} 与精确余弦 {b} 偏差过大"
            );
        }
    }

    #[test]
    fn malformed_query_and_vectors_are_rejected_without_substitute_values() {
        let chunks = [chunk("a", 1)];
        let vectors = vec![vec![1.0, 0.0]];
        for query in [vec![0.0, 0.0], vec![f32::NAN, 0.0], vec![1.0]] {
            assert!(matches!(
                cosine_search(&chunks, &vectors, &query, 1, 0.0),
                Err(RagError::InvalidQueryVector)
            ));
        }
        assert!(cosine_search(&chunks, &vectors, &[1.0, 0.0], 1, f64::NAN).is_err());
        assert!(matches!(
            cosine_search(&chunks, &[vec![0.0, 0.0]], &[1.0, 0.0], 1, 0.0),
            Err(RagError::InvalidVectors)
        ));
        assert!(matches!(
            cosine_search(&chunks, &[], &[1.0, 0.0], 1, 0.0),
            Err(RagError::InvalidVectors)
        ));
    }
}
