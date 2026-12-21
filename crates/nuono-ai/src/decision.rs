//! 结构化决策模型（TypeSafe AI Jev / System One 风格）端口与输入输出契约。
//!
//! 决策模型不生成自由文本，而是对给定的非结构化状态（`state`）并行回答带类型的结构化问题
//! （`Choice` 单选、`Score` 评分、`Noul` 布尔概率），用于工具安全门控、路由判断等毫秒级决策场景。

use async_trait::async_trait;
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 当前绑定的决策模型标识与修订指纹。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionModel {
    pub id: i64,
    pub model: String,
    pub revision: String,
}

/// Jev System One 三类基础决策原语。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionQuestion {
    /// 多选一判断：返回各选项校准后的概率分布与最佳选项。
    Choice {
        instructions: String,
        criteria: BTreeMap<String, String>,
    },
    /// 有序等级打分：按给定评分标准返回连续分值与置信度。
    Score {
        instructions: String,
        criteria: Vec<String>,
    },
    /// 布尔概率判断（Yes/No）：返回 0..=1 的校准概率值。
    Noul { instructions: String },
}

/// Jev System One 单项问题的结构化返回结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionAnswer {
    Choice {
        choice: String,
        confidence: f64,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
    },
    Score {
        score: f64,
        confidence: f64,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
    },
    Noul {
        noul: f64,
    },
}

/// 一次决策请求的批量返回结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionBatch {
    pub model: DecisionModel,
    pub answers: BTreeMap<String, DecisionAnswer>,
}

/// 宿主装配的决策模型抽象端口。
#[async_trait]
pub trait DecisionPort: Send + Sync {
    async fn describe(&self, model_id: i64) -> Result<DecisionModel>;

    async fn decide(
        &self,
        model_id: i64,
        state: &str,
        questions: BTreeMap<String, DecisionQuestion>,
    ) -> Result<DecisionBatch>;
}

const MAX_STATE_BYTES: usize = 32 * 1024;
const MAX_QUESTIONS: usize = 16;

/// 校验决策请求参数边界，防止空状态或超长上下文拖慢门控链路。
pub fn validate_input(
    model_id: i64,
    state: &str,
    questions: &BTreeMap<String, DecisionQuestion>,
) -> Result<()> {
    if model_id <= 0 {
        return Err(NuonoError::Validation("决策模型编号无效".into()));
    }
    let state = state.trim();
    if state.is_empty() || state.len() > MAX_STATE_BYTES || state.contains('\0') {
        return Err(NuonoError::Validation(
            "决策输入状态为空或超出大小限制".into(),
        ));
    }
    if questions.is_empty() || questions.len() > MAX_QUESTIONS {
        return Err(NuonoError::Validation(
            "决策问题数量必须在 1 到 16 之间".into(),
        ));
    }
    for (key, question) in questions {
        if key.trim().is_empty() || key.len() > 64 {
            return Err(NuonoError::Validation("决策问题键名无效".into()));
        }
        match question {
            DecisionQuestion::Choice {
                instructions,
                criteria,
            } => {
                if instructions.trim().is_empty() || criteria.len() < 2 {
                    return Err(NuonoError::Validation(
                        "Choice 问题必须提供说明且至少包含 2 个选项".into(),
                    ));
                }
            }
            DecisionQuestion::Score {
                instructions,
                criteria,
            } => {
                if instructions.trim().is_empty() || criteria.len() < 2 {
                    return Err(NuonoError::Validation(
                        "Score 问题必须提供说明且至少包含 2 个分级标准".into(),
                    ));
                }
            }
            DecisionQuestion::Noul { instructions } => {
                if instructions.trim().is_empty() {
                    return Err(NuonoError::Validation("Noul 问题必须提供判断说明".into()));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_jev_primitives_to_expected_wire_shape() {
        let mut criteria = BTreeMap::new();
        criteria.insert("allow".into(), "安全放行".into());
        criteria.insert("block".into(), "明确拒绝".into());
        let q = DecisionQuestion::Choice {
            instructions: "评估该工具调用风险".into(),
            criteria,
        };
        let encoded = serde_json::to_value(&q).unwrap();
        assert_eq!(encoded["type"], "choice");
        assert_eq!(encoded["criteria"]["allow"], "安全放行");

        let noul = DecisionQuestion::Noul {
            instructions: "是否包含高风险副作用？".into(),
        };
        let noul_json = serde_json::to_value(&noul).unwrap();
        assert_eq!(noul_json["type"], "noul");
    }
}
