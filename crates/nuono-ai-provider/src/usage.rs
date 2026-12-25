//! 在 HTTP 传输层边界记录每次模型调用的 Token 用量，不影响原有的 Agent 上下文预算统计。
use nuono_ai::usage::{
    ReportedUsage, UsageContext, UsageEvent, UsageObserver, UsageOperation, UsageOutcome,
};
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub struct UsageTracking {
    pub observer: Arc<dyn UsageObserver>,
    pub context: UsageContext,
}

pub(crate) struct Attempt {
    tracking: Option<UsageTracking>,
    event: UsageEvent,
    started: Instant,
}
impl Attempt {
    pub(crate) fn new(
        tracking: Option<UsageTracking>,
        model: &str,
        operation: UsageOperation,
    ) -> Self {
        let context = tracking
            .as_ref()
            .map(|t| t.context.clone())
            .unwrap_or_default();
        Self {
            tracking,
            started: Instant::now(),
            event: UsageEvent {
                request_id: uuid::Uuid::new_v4().to_string(),
                started_at_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
                elapsed_ms: 0,
                context,
                model: model.into(),
                operation,
                outcome: UsageOutcome::Cancelled,
                usage: ReportedUsage::default(),
            },
        }
    }
    pub(crate) fn report(&mut self, usage: ReportedUsage) {
        // 流式响应中的用量数据是累计快照，而非增量值，直接覆盖最新值即可。
        if usage.input_tokens.is_some() {
            self.event.usage.input_tokens = usage.input_tokens;
        }
        if usage.output_tokens.is_some() {
            self.event.usage.output_tokens = usage.output_tokens;
        }
        if usage.total_tokens.is_some() {
            self.event.usage.total_tokens = usage.total_tokens;
        }
        if usage.cached_input_tokens.is_some() {
            self.event.usage.cached_input_tokens = usage.cached_input_tokens;
        }
        if usage.reasoning_output_tokens.is_some() {
            self.event.usage.reasoning_output_tokens = usage.reasoning_output_tokens;
        }
    }
    pub(crate) fn finish(&mut self, outcome: UsageOutcome) {
        self.emit(outcome);
    }
    fn emit(&mut self, outcome: UsageOutcome) {
        if let Some(tracking) = self.tracking.take() {
            self.event.outcome = outcome;
            self.event.elapsed_ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            tracking.observer.observe(self.event.clone());
        }
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        self.emit(UsageOutcome::Cancelled);
    }
}

fn count(value: &Value) -> Option<u64> {
    value.as_u64().filter(|value| *value <= i64::MAX as u64)
}
pub(crate) fn chat_usage(value: &Value) -> ReportedUsage {
    let usage = &value["usage"];
    ReportedUsage {
        input_tokens: count(&usage["prompt_tokens"]),
        output_tokens: count(&usage["completion_tokens"]),
        total_tokens: count(&usage["total_tokens"]),
        cached_input_tokens: count(&usage["prompt_tokens_details"]["cached_tokens"])
            .or_else(|| count(&usage["prompt_cache_hit_tokens"]))
            .or_else(|| count(&usage["cache_read_input_tokens"])),
        reasoning_output_tokens: count(&usage["completion_tokens_details"]["reasoning_tokens"]),
    }
}
pub(crate) fn responses_usage(value: &Value) -> ReportedUsage {
    let usage = &value["usage"];
    ReportedUsage {
        input_tokens: count(&usage["input_tokens"]),
        output_tokens: count(&usage["output_tokens"]),
        total_tokens: count(&usage["total_tokens"]),
        cached_input_tokens: count(&usage["input_tokens_details"]["cached_tokens"]),
        reasoning_output_tokens: count(&usage["output_tokens_details"]["reasoning_tokens"]),
    }
}
pub(crate) fn anthropic_usage(usage: &Value) -> ReportedUsage {
    let base_input = count(&usage["input_tokens"]);
    let cache_creation = count(&usage["cache_creation_input_tokens"]);
    let cache_read = count(&usage["cache_read_input_tokens"]);
    let input_tokens = base_input.map(|base| {
        base.saturating_add(cache_creation.unwrap_or(0))
            .saturating_add(cache_read.unwrap_or(0))
    });
    let output_tokens = count(&usage["output_tokens"]);
    let total_tokens = match (input_tokens, output_tokens) {
        (Some(input), Some(output)) => Some(input.saturating_add(output)),
        _ => None,
    };
    ReportedUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens: cache_read,
        reasoning_output_tokens: None,
    }
}
pub(crate) fn gemini_usage(value: &Value) -> ReportedUsage {
    let usage = &value["usageMetadata"];
    let input_tokens = count(&usage["promptTokenCount"]);
    let candidates = count(&usage["candidatesTokenCount"]);
    let thoughts = count(&usage["thoughtsTokenCount"]);
    let output_tokens = match (candidates, thoughts) {
        (Some(cand), Some(thought)) => Some(cand.saturating_add(thought)),
        (Some(cand), None) => Some(cand),
        (None, Some(thought)) => Some(thought),
        (None, None) => None,
    };
    let total_tokens =
        count(&usage["totalTokenCount"]).or_else(|| match (input_tokens, output_tokens) {
            (Some(input), Some(output)) => Some(input.saturating_add(output)),
            _ => None,
        });
    ReportedUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens: count(&usage["cachedContentTokenCount"]),
        reasoning_output_tokens: thoughts,
    }
}
pub(crate) fn embedding_usage(value: &Value) -> ReportedUsage {
    let usage = &value["usage"];
    ReportedUsage {
        input_tokens: count(&usage["prompt_tokens"]).or_else(|| count(&usage["input_tokens"])),
        total_tokens: count(&usage["total_tokens"]),
        ..Default::default()
    }
}

/// 将传输层解析出的累计用量转换为统一的 [`nuono_ai::UsageInfo`]，保留缓存命中 Token 指标。
pub(crate) fn usage_info_from_reported(reported: &ReportedUsage) -> Option<nuono_ai::UsageInfo> {
    if reported.input_tokens.is_none()
        && reported.output_tokens.is_none()
        && reported.total_tokens.is_none()
        && reported.cached_input_tokens.is_none()
    {
        return None;
    }
    let prompt_tokens = reported.input_tokens.unwrap_or(0).min(u32::MAX as u64) as u32;
    let completion_tokens = reported.output_tokens.unwrap_or(0).min(u32::MAX as u64) as u32;
    let total_tokens = reported
        .total_tokens
        .unwrap_or_else(|| u64::from(prompt_tokens).saturating_add(u64::from(completion_tokens)))
        .min(u32::MAX as u64) as u32;
    let cached_input_tokens = reported
        .cached_input_tokens
        .map(|value| value.min(u32::MAX as u64) as u32);
    Some(nuono_ai::UsageInfo {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        cached_input_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Capture(Mutex<Vec<UsageEvent>>);
    impl UsageObserver for Capture {
        fn observe(&self, event: UsageEvent) {
            self.0.lock().unwrap().push(event);
        }
    }
    #[test]
    fn cumulative_reports_merge_without_adding_and_finish_or_drop_emits_once() {
        let capture = Arc::new(Capture::default());
        let tracking = || {
            Some(UsageTracking {
                observer: capture.clone(),
                context: UsageContext::default(),
            })
        };
        let mut attempt = Attempt::new(tracking(), "model", UsageOperation::ChatStream);
        attempt.report(ReportedUsage {
            input_tokens: Some(10),
            total_tokens: Some(12),
            ..Default::default()
        });
        attempt.report(ReportedUsage {
            output_tokens: Some(3),
            total_tokens: Some(13),
            ..Default::default()
        });
        attempt.finish(UsageOutcome::Succeeded);
        drop(Attempt::new(tracking(), "model", UsageOperation::Chat));
        let events = capture.0.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].usage.input_tokens, Some(10));
        assert_eq!(events[0].usage.output_tokens, Some(3));
        assert_eq!(events[0].usage.total_tokens, Some(13));
        assert_eq!(events[0].outcome, UsageOutcome::Succeeded);
        assert_eq!(events[1].outcome, UsageOutcome::Cancelled);
        assert!(!events[1].usage.is_reported());
        assert_ne!(events[0].request_id, events[1].request_id);
    }
    #[test]
    fn malformed_and_oversized_reports_are_unknown_while_real_zero_is_known() {
        let usage = chat_usage(
            &json!({"usage":{"prompt_tokens":-1,"completion_tokens":"4","total_tokens":u64::MAX}}),
        );
        assert!(!usage.is_reported());
        let zero = embedding_usage(&json!({"usage":{"prompt_tokens":0,"total_tokens":0}}));
        assert!(zero.is_reported());
        assert_eq!(zero.input_tokens, Some(0));
        assert_eq!(zero.output_tokens, None);
        let cached = chat_usage(&json!({"usage":{"prompt_cache_hit_tokens":20}}));
        assert_eq!(cached.cached_input_tokens, Some(20));
        assert_eq!(cached.input_tokens, None);
        let relay_cached =
            chat_usage(&json!({"usage":{"prompt_tokens":100,"cache_read_input_tokens":60}}));
        assert_eq!(relay_cached.input_tokens, Some(100));
        assert_eq!(relay_cached.cached_input_tokens, Some(60));
        let info = usage_info_from_reported(&relay_cached).expect("usage info");
        assert_eq!(info.prompt_tokens, 100);
        assert_eq!(info.cached_input_tokens, Some(60));
        assert!(usage_info_from_reported(&ReportedUsage::default()).is_none());
    }
}
