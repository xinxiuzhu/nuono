//! TypeSafe AI Jev（System One）决策模型 HTTP 传输层实现。
//!
//! 对接 `POST /v1/systemone`，支持 `choice` / `score` / `noul` 三种结构化概率决策原语，
//! 并向宿主用量系统上报输入/输出 Token 与调用状态。

use nuono_ai::AiError;
use nuono_ai::decision::{DecisionAnswer, DecisionQuestion};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

const RESPONSE_LIMIT: usize = 1024 * 1024;

fn invalid() -> AiError {
    AiError::RequestFailed("决策模型配置或响应无效".into())
}

/// 将基础地址规范化为 TypeSafe AI `/systemone` 接口地址。
pub fn endpoint(base: &str) -> Result<reqwest::Url, AiError> {
    let base = base.trim().trim_end_matches('/');
    let path = if base.ends_with("/systemone") {
        base.to_owned()
    } else if base.ends_with("/v1") {
        format!("{base}/systemone")
    } else {
        format!("{base}/v1/systemone")
    };
    let url = reqwest::Url::parse(&path).map_err(|_| invalid())?;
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

pub fn endpoint_for_protocol(base: &str, protocol: &str) -> Result<reqwest::Url, AiError> {
    match protocol {
        "systemone" | "openai_compatible" => endpoint(base),
        _ => Err(AiError::RequestFailed(
            "当前协议不支持 SystemOne 决策接口，请使用 SystemOne 决策协议渠道".into(),
        )),
    }
}

/// 调用 Jev System One 接口并上报用量统计。
#[allow(clippy::too_many_arguments)]
pub async fn decide_for_protocol_with_usage(
    client: &reqwest::Client,
    base: &str,
    protocol: &str,
    model: &str,
    api_key: &str,
    state: &str,
    questions: &BTreeMap<String, DecisionQuestion>,
    tracking: Option<crate::usage::UsageTracking>,
) -> Result<BTreeMap<String, DecisionAnswer>, AiError> {
    let url = endpoint_for_protocol(base, protocol)?;
    let mut attempt =
        crate::usage::Attempt::new(tracking, model, nuono_ai::usage::UsageOperation::Decision);
    let result = async {
        let mut response = client
            .post(url)
            .bearer_auth(api_key)
            .json(&json!({
                "model": model,
                "state": state,
                "questions": questions,
            }))
            .timeout(Duration::from_secs(10))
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
        let body: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        attempt.report(crate::usage::chat_usage(&body));
        parse_decision_response(&body)
    }
    .await;

    attempt.finish(if result.is_ok() {
        nuono_ai::usage::UsageOutcome::Succeeded
    } else {
        nuono_ai::usage::UsageOutcome::Failed
    });
    result
}

fn parse_prob_map(value: Option<&Value>) -> BTreeMap<String, f64> {
    let mut map = BTreeMap::new();
    if let Some(obj) = value.and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(p) = v.as_f64().filter(|p| p.is_finite()) {
                map.insert(k.clone(), p);
            }
        }
    }
    map
}

fn parse_decision_response(body: &Value) -> Result<BTreeMap<String, DecisionAnswer>, AiError> {
    let answers_obj = body
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let mut parsed = BTreeMap::new();
    for (key, item) in answers_obj {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let answer = match kind {
            "choice" => {
                let choice = item
                    .get("choice")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?
                    .to_string();
                let confidence = item
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0);
                DecisionAnswer::Choice {
                    choice,
                    confidence,
                    probabilities: parse_prob_map(item.get("probabilities")),
                }
            }
            "score" => {
                let score = item
                    .get("score")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .ok_or_else(invalid)?;
                let confidence = item
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0);
                DecisionAnswer::Score {
                    score,
                    confidence,
                    probabilities: parse_prob_map(item.get("probabilities")),
                }
            }
            "noul" => {
                let noul = item
                    .get("noul")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                    .ok_or_else(invalid)?;
                DecisionAnswer::Noul { noul }
            }
            _ => {
                // 兼容未显式带 type 字段但直接给出 noul 概率的简写响应。
                if let Some(noul) = item
                    .get("noul")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                {
                    DecisionAnswer::Noul { noul }
                } else {
                    return Err(invalid());
                }
            }
        };
        parsed.insert(key.clone(), answer);
    }
    if parsed.is_empty() {
        return Err(invalid());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_systemone_endpoints() {
        assert_eq!(
            endpoint("https://api.typesafe.ai/v1").unwrap().as_str(),
            "https://api.typesafe.ai/v1/systemone"
        );
        assert_eq!(
            endpoint("https://api.us.typesafe.ai").unwrap().as_str(),
            "https://api.us.typesafe.ai/v1/systemone"
        );
        assert_eq!(
            endpoint("https://api.typesafe.ai/v1/systemone/")
                .unwrap()
                .as_str(),
            "https://api.typesafe.ai/v1/systemone"
        );
    }

    #[test]
    fn parses_choice_score_and_noul_answers() {
        let body = json!({
            "model": "jev-latest",
            "answers": {
                "action": {
                    "type": "choice",
                    "choice": "require_approval",
                    "confidence": 0.94,
                    "probabilities": { "allow": 0.04, "require_approval": 0.94, "block": 0.02 }
                },
                "severity": {
                    "type": "score",
                    "score": 1.6,
                    "confidence": 0.81,
                    "probabilities": { "0": 0.1, "1": 0.3, "2": 0.6 }
                },
                "is_risky": {
                    "type": "noul",
                    "noul": 0.88
                }
            }
        });
        let answers = parse_decision_response(&body).unwrap();
        assert!(matches!(
            answers.get("action"),
            Some(DecisionAnswer::Choice { choice, .. }) if choice == "require_approval"
        ));
        assert!(matches!(
            answers.get("is_risky"),
            Some(DecisionAnswer::Noul { noul }) if (*noul - 0.88).abs() < 1e-6
        ));
    }
}
