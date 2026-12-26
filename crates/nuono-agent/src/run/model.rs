//! Agent 运行检查点、对外视图投影、输入校验与轨迹/自治等级辅助函数。

use std::{collections::VecDeque, future::Future, pin::Pin, time::Duration};

use nuono_app::ai::{ChatMessage, ChatToolCall};
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};

use crate::{
    AgentContext, AutonomyLevel,
    children::{ChildScope, PendingDelegation, SubAgentLimits},
    input::trim_history_images,
    store::AgentRunRecord,
    tool::{ToolExecutionStatus, trim_tool_images},
};

use super::guard::SteeringInput;

const MAX_INPUT_BYTES: usize = 16_384;
const MAX_CHECKPOINT_BYTES: usize = 1_048_576;
const MAX_TRACE_STEPS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunLimits {
    pub max_rounds: u32,
    pub max_tool_calls: u32,
    pub max_tokens: u64,
    pub timeout: Duration,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            max_rounds: 25,
            max_tool_calls: 64,
            max_tokens: 128_000,
            timeout: Duration::from_secs(180),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunDiagnostics {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub autonomy: String,
    #[serde(default)]
    pub available_tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTraceStep {
    pub round: u32,
    /// 步骤类型：`thinking` / `tool_call` / `reply` / `error`。
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Checkpoint {
    /// 最近一次 running 声明的随机所有者；绝不作为权限暴露给工具。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) execution_owner: Option<String>,
    pub(crate) context: AgentContext,
    pub(crate) messages: Vec<ChatMessage>,
    pub(crate) pending: VecDeque<ChatToolCall>,
    pub(crate) steering: Vec<SteeringInput>,
    #[serde(default)]
    pub(crate) memory_enabled: Option<bool>,
    pub(crate) rounds: u32,
    pub(crate) tool_calls: u32,
    pub(crate) tokens: u64,
    #[serde(default)]
    pub(crate) prompt_tokens: u64,
    #[serde(default)]
    pub(crate) cached_tokens: u64,
    #[serde(default)]
    pub(crate) prep_ms: u64,
    pub(crate) active_ms: u64,
    pub(crate) reply: Option<String>,
    #[serde(default)]
    pub(crate) limits: Option<RunLimits>,
    #[serde(default)]
    pub(crate) child_limits: Option<SubAgentLimits>,
    #[serde(default)]
    pub(crate) child_scope: Option<ChildScope>,
    #[serde(default)]
    pub(crate) delegation: Option<PendingDelegation>,
    #[serde(default)]
    pub(crate) children_spawned: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) diagnostics: Option<RunDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) trace: Vec<RunTraceStep>,
    /// 本次运行中由内置文生图工具生成的图片文件名列表（随回复自动投递至 QQ 或 Web 对话）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) generated_images: Vec<String>,
    /// 本次运行中由内置语音合成工具生成的音频文件名列表（随回复自动投递至 QQ 或 Web 对话）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) generated_audio: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunView {
    pub id: String,
    pub title: String,
    pub task: String,
    pub platform: String,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub bot_id: i64,
    pub parent_id: Option<String>,
    pub node_id: Option<String>,
    pub depends_on: Vec<String>,
    pub session_id: String,
    pub status: String,
    pub rounds: u32,
    pub tool_calls: u32,
    pub tokens: u64,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    pub elapsed_ms: u64,
    pub prep_ms: u64,
    pub llm_ms: u64,
    pub tool_ms: u64,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[serde(default)]
    pub approval_id: Option<i64>,
    pub reply: Option<String>,
    pub limits: RunLimits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<RunDiagnostics>,
    #[serde(default)]
    pub trace: Vec<RunTraceStep>,
    pub children: Vec<ChildRunView>,
}

/// Dashboard 列表投影：检查点、会话或完整回复都不会离开此视图对外暴露。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRunSummary {
    pub id: String,
    pub title: String,
    pub status: String,
    pub platform: String,
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub bot_id: i64,
    pub rounds: u32,
    pub tool_calls: u32,
    pub tokens: u64,
    pub elapsed_ms: u64,
    pub prep_ms: u64,
    pub llm_ms: u64,
    pub tool_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[serde(default)]
    pub approval_id: Option<i64>,
    pub child_count: u64,
    pub updated_at: String,
    pub reply_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildRunView {
    pub id: String,
    pub node_id: Option<String>,
    pub depends_on: Vec<String>,
    pub title: String,
    pub status: String,
    pub rounds: u32,
    pub tool_calls: u32,
    pub tokens: u64,
    #[serde(with = "nuono_domain::scalar::optional_i64_string")]
    #[serde(default)]
    pub approval_id: Option<i64>,
    pub reply: Option<String>,
}

/// Agent 运行失败或超时时的诊断信息（仅用于站长告警与轨迹展示，绝不直接发给普通聊天用户）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunErrorInfo {
    pub status: String,
    pub model: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct AgentRunReply {
    pub run_id: String,
    pub context: AgentContext,
    pub content: String,
    pub sticker: Option<nuono_app::persona::PersonaSticker>,
    pub generated_images: Vec<String>,
    pub generated_audio: Vec<String>,
    pub error: Option<AgentRunErrorInfo>,
}

/// 供管理台「按会话查看」窗口聚合与耗时剖析使用的单次运行投影。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRunSnapshot {
    pub id: String,
    pub history_session_id: String,
    pub platform: String,
    pub bot_id: i64,
    pub message_type: String,
    pub group_id: Option<i64>,
    pub user_id: i64,
    pub persona_name: Option<String>,
    pub status: String,
    pub title: String,
    pub task: String,
    pub reply: Option<String>,
    pub rounds: u32,
    pub tool_calls: u32,
    pub tokens: u64,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    pub elapsed_ms: u64,
    pub prep_ms: u64,
    pub llm_ms: u64,
    pub tool_ms: u64,
    pub model: Option<String>,
    pub approval_id: Option<i64>,
    pub child_count: u64,
    pub updated_at: String,
    pub trigger_message_id: Option<String>,
    pub trace: Vec<RunTraceStep>,
}

/// 从检查点记录与轨迹步骤中汇总总耗时、准备阶段耗时、模型推理耗时与工具执行耗时。
pub(crate) fn trace_latency_breakdown(
    prep_ms: u64,
    active_ms: u64,
    trace: &[RunTraceStep],
) -> (u64, u64, u64, u64) {
    let mut trace_prep_ms = 0u64;
    let mut llm_ms = 0u64;
    let mut tool_ms = 0u64;
    for step in trace {
        let ms = step.elapsed_ms.unwrap_or(0);
        match step.kind.as_str() {
            "prepare" | "compaction" => trace_prep_ms = trace_prep_ms.saturating_add(ms),
            "thinking" | "reply" => llm_ms = llm_ms.saturating_add(ms),
            "tool_call" => tool_ms = tool_ms.saturating_add(ms),
            _ => {}
        }
    }
    let effective_prep = prep_ms.max(trace_prep_ms);
    let total_ms = effective_prep.saturating_add(active_ms).max(
        effective_prep
            .saturating_add(llm_ms)
            .saturating_add(tool_ms),
    );
    (total_ms, effective_prep, llm_ms, tool_ms)
}

pub(crate) fn resolve_run_model(
    diagnostics: Option<&RunDiagnostics>,
    trace: &[RunTraceStep],
) -> Option<String> {
    trace
        .iter()
        .rev()
        .find_map(|step| {
            step.model
                .as_ref()
                .filter(|m| !m.trim().is_empty())
                .cloned()
        })
        .or_else(|| {
            diagnostics
                .map(|d| d.model.trim().to_owned())
                .filter(|m| !m.is_empty())
        })
}

/// 已通过准入的 Agent 运行任务句柄，调用方可直接 `.await` 或交由宿主后台调度，避免阻塞入站事件处理。
pub type AgentRunTask = Pin<Box<dyn Future<Output = Result<AgentRunReply>> + Send>>;

pub(crate) fn decode(run: &AgentRunRecord) -> Result<Checkpoint> {
    if run.state_json.len() > MAX_CHECKPOINT_BYTES {
        return Err(NuonoError::Validation("Agent 上下文超过 1 MiB".into()));
    }
    let mut state: Checkpoint = serde_json::from_str(&run.state_json)
        .map_err(|e| NuonoError::Validation(format!("Agent checkpoint: {e}")))?;
    trim_tool_images(&mut state.messages);
    trim_history_images(&mut state.messages);
    Ok(state)
}

pub(crate) fn encode(state: &Checkpoint) -> Result<String> {
    let json = serde_json::to_string(state).map_err(|e| NuonoError::Internal(e.to_string()))?;
    if json.len() > MAX_CHECKPOINT_BYTES {
        return Err(NuonoError::Validation("Agent 上下文超过 1 MiB".into()));
    }
    Ok(json)
}

pub(crate) fn run_session(ctx: &AgentContext) -> String {
    use sha2::Digest;
    let identity = serde_json::to_vec(&(ctx.bot_id, ctx.base_session_id(), &ctx.channel_id))
        .expect("identity serializes");
    format!("run:{}", hex::encode(sha2::Sha256::digest(identity)))
}

pub(crate) fn validate_input(text: &str) -> Result<()> {
    if text.trim().is_empty() || text.len() > MAX_INPUT_BYTES {
        return Err(NuonoError::Validation(
            "Agent 输入须为 1 至 16384 字节".into(),
        ));
    }
    Ok(())
}

pub(super) fn checkpoint_used_memory(state: &Checkpoint) -> bool {
    state.memory_enabled.unwrap_or_else(|| {
        state.messages.iter().any(|message| {
            (message.role == nuono_app::ai::MessageRole::System
                && message
                    .content
                    .starts_with("Persistent memory that may be relevant"))
                || message
                    .tool_calls
                    .iter()
                    .any(|call| call.name.starts_with("memory."))
        })
    })
}

pub(super) fn preview(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

pub(super) fn run_title(task: &str) -> String {
    let first_line = task.lines().next().unwrap_or_default().trim();
    if first_line.is_empty() {
        "未命名任务".to_string()
    } else {
        preview(first_line, 96)
    }
}

pub(crate) fn is_active(status: &str) -> bool {
    matches!(
        status,
        "queued" | "running" | "waiting_approval" | "waiting_children"
    )
}

pub(super) fn push_trace_step(trace: &mut Vec<RunTraceStep>, step: RunTraceStep) {
    if trace.len() >= MAX_TRACE_STEPS {
        trace.remove(0);
    }
    trace.push(step);
}

pub(super) fn truncate_trace_text(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

pub(super) fn current_time_tag() -> String {
    use chrono::Datelike;
    let now = chrono::Local::now();
    let weekday = match now.weekday() {
        chrono::Weekday::Mon => "星期一",
        chrono::Weekday::Tue => "星期二",
        chrono::Weekday::Wed => "星期三",
        chrono::Weekday::Thu => "星期四",
        chrono::Weekday::Fri => "星期五",
        chrono::Weekday::Sat => "星期六",
        chrono::Weekday::Sun => "星期日",
    };
    format!(
        "[当前本地时间：{}（{}，UTC{}）]",
        now.format("%Y-%m-%d %H:%M"),
        weekday,
        now.format("%:z"),
    )
}

pub(super) fn autonomy_code(level: AutonomyLevel) -> &'static str {
    match level {
        AutonomyLevel::ReplyOnly => "reply_only",
        AutonomyLevel::LowRiskTools => "low_risk_tools",
        AutonomyLevel::ApprovedTools => "approved_tools",
        AutonomyLevel::AdminApproved => "admin_approved",
    }
}

pub(super) fn tool_status_code(status: ToolExecutionStatus) -> &'static str {
    match status {
        ToolExecutionStatus::Started => "started",
        ToolExecutionStatus::Succeeded => "succeeded",
        ToolExecutionStatus::Failed => "failed",
        ToolExecutionStatus::Timeout => "timeout",
        ToolExecutionStatus::Rejected => "rejected",
        ToolExecutionStatus::PendingApproval => "pending_approval",
    }
}

pub(super) fn history_session(run: &AgentRunRecord, state: &Checkpoint) -> String {
    if run.parent_id.is_some() {
        run.session_id.clone()
    } else {
        state.context.session_id()
    }
}

/// 解析本次推理与工具执行生效的自治等级：
/// - 网页对话与个人助手上限为 `LowRiskTools`；若全局自治仍为 `ReplyOnly`，但在开启长期记忆或联网能力时，
///   自动放开只读检索工具（`memory.read`、`web.search`、`web.fetch`）以保持与外部平台一致的按需检索体验。
/// - 第三方插件发起的账号对话保持 `ReplyOnly` 隔离。
pub(super) fn effective_run_autonomy(
    ctx: &AgentContext,
    child_scope: Option<&ChildScope>,
    cfg: &nuono_app::settings::AIConfig,
) -> AutonomyLevel {
    if let Some(chat) = &ctx.account_chat {
        if chat.assistant {
            let capped = cfg.agent_autonomy_level().min(AutonomyLevel::LowRiskTools);
            if capped == AutonomyLevel::ReplyOnly
                && (cfg.agent_memory_enabled
                    || cfg.web.search.enabled
                    || cfg.web.fetch.enabled
                    || cfg.image_gen_model_id.is_some()
                    || cfg.tts_model_id.is_some())
            {
                AutonomyLevel::LowRiskTools
            } else {
                capped
            }
        } else {
            AutonomyLevel::ReplyOnly
        }
    } else {
        let base = child_scope
            .map(|scope| scope.autonomy.min(cfg.agent_autonomy_level()))
            .unwrap_or_else(|| cfg.agent_autonomy_level());
        match ctx.persona.as_ref().map(|persona| persona.capability_tier) {
            Some(nuono_app::persona::PersonaCapabilityTier::ChatOnly) => AutonomyLevel::ReplyOnly,
            Some(nuono_app::persona::PersonaCapabilityTier::LowRisk) => {
                base.min(AutonomyLevel::LowRiskTools)
            }
            Some(nuono_app::persona::PersonaCapabilityTier::FollowGlobal) | None => base,
        }
    }
}

/// 当个人助手因开启长期记忆、联网能力或文生图而在 `ReplyOnly` 下获得内置工具权限时，
/// 仅放行受控内置工具，不放开其他外部低风险工具。
pub(super) fn assistant_readonly_subset(
    ctx: &AgentContext,
    cfg: &nuono_app::settings::AIConfig,
) -> bool {
    ctx.account_chat.as_ref().is_some_and(|chat| chat.assistant)
        && cfg.agent_autonomy_level() == AutonomyLevel::ReplyOnly
        && (cfg.agent_memory_enabled
            || cfg.web.search.enabled
            || cfg.web.fetch.enabled
            || cfg.image_gen_model_id.is_some()
            || cfg.tts_model_id.is_some())
}
