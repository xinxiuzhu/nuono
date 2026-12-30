//! 宿主侧 Agent 回复投递实现；平台网络 I/O 期间不阻塞模型推理任务。
use std::sync::Arc;

use crate::{
    agent::alerts::{OwnerAlertThrottle, OwnerErrorAlert, notify_owner_ai_error},
    config::ConfigManager,
    core::event_kernel::RuntimeEventContext,
    db::Database,
    error::{NuonoError, Result},
};
use dashmap::DashMap;
use nuono_agent::{
    AgentContext,
    output::{OutputMode, OutputPolicy, OutputProgress, QuoteReplyMode},
    run::{AgentRunErrorInfo, AgentRunTask},
};
use serde_json::{Value, json};
use tokio::{
    sync::watch,
    time::{Duration, Instant},
};

const MAX_SEGMENTS: usize = 32;
/// 自然多气泡分段的上限：常规闲聊拆成 2–4 条短气泡更像真人打字，长回复自动合并避免在群里刷屏。
const MAX_NATURAL_CHAT_BUBBLES: usize = 4;
/// 单行正文达到该字数后才按句末标点拆分成多条气泡，极短句保持完整不切碎。
const MIN_PROSE_SPLIT_CHARS: usize = 16;
/// 群聊智能自动引用兜底阈值：无人插话时正常推理直接自然接话，仅超过该时长才补附引用避免脱节。
const AUTO_QUOTE_GROUP_SLOW_SECS: u64 = 120;

#[derive(Debug)]
enum ContentBlock {
    /// 代码块、列表或表格等结构化内容，保持整体不被句号拆散。
    Structured(String),
    /// 常规自然语言段落，可按句末标点拆成拟人短气泡。
    Prose(String),
}

fn is_code_fence_line(trimmed: &str) -> bool {
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

fn is_structured_line(trimmed: &str) -> bool {
    if trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || trimmed.starts_with("• ")
        || trimmed.starts_with("|")
        || trimmed.starts_with("> ")
        || trimmed.starts_with('#')
    {
        return true;
    }
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && digits <= 3 {
        let rest = &trimmed[digits..];
        if rest.starts_with(". ") || rest.starts_with("、") || rest.starts_with(") ") {
            return true;
        }
    }
    false
}

fn partition_content_blocks(text: &str) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    let mut fence_marker: Option<&'static str> = None;
    let mut fence_buf = Vec::new();
    let mut structured_buf = Vec::new();

    let flush_structured = |buf: &mut Vec<&str>, out: &mut Vec<ContentBlock>| {
        if !buf.is_empty() {
            out.push(ContentBlock::Structured(buf.join("\n")));
            buf.clear();
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(marker) = fence_marker {
            fence_buf.push(line);
            if trimmed.starts_with(marker) {
                blocks.push(ContentBlock::Structured(fence_buf.join("\n")));
                fence_buf.clear();
                fence_marker = None;
            }
            continue;
        }
        if is_code_fence_line(trimmed) {
            flush_structured(&mut structured_buf, &mut blocks);
            let marker = if trimmed.starts_with("~~~") {
                "~~~"
            } else {
                "```"
            };
            fence_buf.push(line);
            fence_marker = Some(marker);
            continue;
        }
        if trimmed.is_empty() {
            flush_structured(&mut structured_buf, &mut blocks);
            continue;
        }
        if is_structured_line(trimmed) {
            structured_buf.push(trimmed);
            continue;
        }
        flush_structured(&mut structured_buf, &mut blocks);
        blocks.push(ContentBlock::Prose(trimmed.to_owned()));
    }
    if !fence_buf.is_empty() {
        blocks.push(ContentBlock::Structured(fence_buf.join("\n")));
    }
    flush_structured(&mut structured_buf, &mut blocks);
    blocks
}

fn is_sentence_terminator(ch: char) -> bool {
    matches!(ch, '。' | '！' | '？' | '!' | '?' | '…' | '～' | '~')
}

fn is_sentence_closing(ch: char) -> bool {
    matches!(
        ch,
        '”' | '’' | '」' | '』' | '）' | ')' | '】' | ']' | '"' | '\''
    )
}

/// 将单行自然语言按中英文句末标点拆分为自然短句，避开 URL 参数中的 `?` 与重复标点切碎。
fn split_prose_sentences(line: &str) -> Vec<String> {
    if line.chars().count() < MIN_PROSE_SPLIT_CHARS {
        return vec![line.to_owned()];
    }
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut idx = 0usize;

    while idx < chars.len() {
        let (_, ch) = chars[idx];
        if !is_sentence_terminator(ch) {
            idx += 1;
            continue;
        }
        // 保护 URL 里的查询符（如 https://example.com/?a=1）以及英文内嵌符号，不在紧跟字母数字/路径符前切句。
        if matches!(ch, '?' | '!' | '~')
            && let Some((_, next)) = chars.get(idx + 1)
            && (next.is_ascii_alphanumeric() || matches!(next, '=' | '&' | '/' | '_' | '-'))
        {
            idx += 1;
            continue;
        }
        // 连续句末标点（如 `！？`、`……`、`~~~`）与紧跟的闭合引号/括号归入当前句。
        let mut end_idx = idx + 1;
        while let Some((_, next)) = chars.get(end_idx) {
            if is_sentence_terminator(*next) || is_sentence_closing(*next) {
                end_idx += 1;
            } else {
                break;
            }
        }
        let byte_end = chars
            .get(end_idx)
            .map_or(line.len(), |(byte_pos, _)| *byte_pos);
        let piece = line[start..byte_end].trim();
        if !piece.is_empty() {
            sentences.push(piece.to_owned());
        }
        start = byte_end;
        idx = end_idx;
    }

    if start < line.len() {
        let tail = line[start..].trim();
        if !tail.is_empty() {
            sentences.push(tail.to_owned());
        }
    }

    // 合并极短的尾部残片（≤ 4 字），避免出现孤零零的语气助词气泡。
    if sentences.len() > 1
        && sentences
            .last()
            .is_some_and(|last| last.chars().count() <= 4)
    {
        let tail = sentences.pop().unwrap_or_default();
        if let Some(prev) = sentences.last_mut() {
            prev.push_str(&tail);
        }
    }
    if sentences.is_empty() {
        vec![line.to_owned()]
    } else {
        sentences
    }
}

/// 按字数上限硬切超长段落，优先在换行符处断开以保持阅读整洁。
fn hard_split_by_chars(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(1);
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.chars().count() <= limit {
            if !rest.trim().is_empty() {
                out.push(rest.to_owned());
            }
            break;
        }
        let hard_end = rest
            .char_indices()
            .nth(limit)
            .map_or(rest.len(), |(index, _)| index);
        let window = &rest[..hard_end];
        let cut = window
            .rfind('\n')
            .filter(|pos| *pos > hard_end / 3)
            .map(|pos| pos + 1)
            .unwrap_or(hard_end);
        let chunk = rest[..cut].trim_end_matches('\n');
        if !chunk.trim().is_empty() {
            out.push(chunk.to_owned());
        }
        rest = rest[cut..].trim_start_matches('\n');
    }
    out
}

/// 将完整回复拆分为符合真人聊天习惯的多条气泡：
/// - 保留代码块、列表、表格等结构化片段完整不被切碎；
/// - 常规口语回复按段落与句末标点自然拆成 2–4 条短气泡；
/// - 长文本自动均衡归并至最多 4 个自然气泡，避免群聊刷屏，同时保证任意单条不超过 `max_chars`。
pub(crate) fn split_chat_bubbles(text: &str, max_chars: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let limit = max_chars.max(1);
    // (气泡文本, 是否与前一段之间应保留换行)
    let mut units: Vec<(String, bool)> = Vec::new();
    for block in partition_content_blocks(trimmed) {
        match block {
            ContentBlock::Structured(s) => {
                units.push((s, true));
            }
            ContentBlock::Prose(line) => {
                for (idx, sentence) in split_prose_sentences(&line).into_iter().enumerate() {
                    units.push((sentence, idx == 0));
                }
            }
        }
    }

    // 超过 4 条自然短句时，按均衡长度合并相邻片段，防止长回复拆出十来条消息刷屏。
    let grouped = if units.len() > MAX_NATURAL_CHAT_BUBBLES {
        let total_chars: usize = units.iter().map(|(s, _)| s.chars().count()).sum();
        let target_chars = (total_chars / MAX_NATURAL_CHAT_BUBBLES).max(24).min(limit);
        let mut merged: Vec<String> = Vec::with_capacity(MAX_NATURAL_CHAT_BUBBLES);
        let mut current = String::new();
        for (idx, (unit, newline_before)) in units.into_iter().enumerate() {
            let cur_len = current.chars().count();
            let unit_len = unit.chars().count();
            let sep = if current.is_empty() {
                ""
            } else if newline_before {
                "\n"
            } else {
                ""
            };
            let would_len = cur_len + sep.chars().count() + unit_len;
            let remaining_slots = MAX_NATURAL_CHAT_BUBBLES.saturating_sub(merged.len() + 1);
            let should_break = !current.is_empty()
                && (would_len > limit
                    || (remaining_slots > 0 && cur_len >= target_chars && idx > 0));
            if should_break {
                merged.push(std::mem::take(&mut current));
                current.push_str(&unit);
            } else {
                current.push_str(sep);
                current.push_str(&unit);
            }
        }
        if !current.trim().is_empty() {
            merged.push(current);
        }
        merged
    } else {
        units.into_iter().map(|(s, _)| s).collect()
    };

    let mut bubbles = Vec::new();
    for piece in grouped {
        bubbles.extend(hard_split_by_chars(&piece, limit));
    }
    if bubbles.len() > MAX_SEGMENTS {
        let tail = bubbles.split_off(MAX_SEGMENTS - 1).join("\n");
        bubbles.push(tail);
    }
    bubbles
}

/// 根据下一条气泡的字数与平台基准间隔计算拟人打字停顿（毫秒）；首条气泡立即发送。
pub(crate) fn bubble_delay_ms(bubble: &str, base_interval_ms: u64, index: usize) -> u64 {
    if index == 0 {
        return 0;
    }
    let min_ms = (base_interval_ms / 2).clamp(300, 1_200);
    let max_ms = base_interval_ms
        .saturating_mul(2)
        .clamp(1_200, 3_200)
        .max(base_interval_ms);
    let chars = bubble.chars().count() as u64;
    let typed_ms = min_ms.saturating_add(chars.saturating_mul(45));
    // 叠加轻度确定性节拍抖动（±12%），避免连续气泡像节拍器一样机械。
    let jitter_pct =
        (((chars.wrapping_mul(17) ^ ((index as u64).wrapping_mul(31))) % 25) as i64) - 12;
    let adjusted = (typed_ms as i64 * (100 + jitter_pct) / 100).max(0) as u64;
    adjusted.clamp(min_ms, max_ms)
}

/// 会话入站活跃表的最大驻留条目数与不活跃过期时间，避免长驻进程内存无限增长。
const MAX_SESSION_ACTIVITY_ENTRIES: usize = 8_192;
const SESSION_ACTIVITY_TTL: Duration = Duration::from_secs(3600);
const SESSION_ACTIVITY_SHARD_AMOUNT: usize = 16;

#[derive(Debug, Clone, Copy)]
struct SessionActivityEntry {
    seq: u64,
    last_seen: Instant,
}

/// 实例级会话入站活跃序号表：每次收到聊天消息 O(1) 自增，零数据库开销，用于判断 AI 思考期间群内是否有人插话。
#[derive(Debug)]
pub(crate) struct SessionActivityTracker {
    entries: DashMap<String, SessionActivityEntry>,
}

impl Default for SessionActivityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionActivityTracker {
    pub(crate) fn new() -> Self {
        Self {
            entries: DashMap::with_shard_amount(SESSION_ACTIVITY_SHARD_AMOUNT),
        }
    }

    /// 记录某会话收到一条新的入站消息，并返回最新递增序号。
    pub(crate) fn record(&self, session_id: &str) -> u64 {
        if session_id.is_empty() {
            return 0;
        }
        let now = Instant::now();
        if let Some(mut existing) = self.entries.get_mut(session_id) {
            existing.seq = existing.seq.saturating_add(1);
            existing.last_seen = now;
            return existing.seq;
        }
        if self.entries.len() >= MAX_SESSION_ACTIVITY_ENTRIES {
            evict_stale_session_activities(&self.entries, now);
        }
        let mut entry = self
            .entries
            .entry(session_id.to_owned())
            .or_insert(SessionActivityEntry {
                seq: 0,
                last_seen: now,
            });
        entry.seq = entry.seq.saturating_add(1);
        entry.last_seen = now;
        entry.seq
    }

    /// 读取某会话当前的入站消息序号。
    pub(crate) fn current(&self, session_id: &str) -> u64 {
        if session_id.is_empty() {
            return 0;
        }
        self.entries.get(session_id).map_or(0, |entry| entry.seq)
    }
}

fn evict_stale_session_activities(map: &DashMap<String, SessionActivityEntry>, now: Instant) {
    map.retain(|_, entry| now.saturating_duration_since(entry.last_seen) < SESSION_ACTIVITY_TTL);
    if map.len() >= MAX_SESSION_ACTIVITY_ENTRIES {
        let mut entries: Vec<(String, Instant)> = map
            .iter()
            .map(|item| (item.key().clone(), item.value().last_seen))
            .collect();
        if entries.len() >= MAX_SESSION_ACTIVITY_ENTRIES {
            entries.sort_by_key(|(_, ts)| *ts);
            let drop_count = entries.len() - (MAX_SESSION_ACTIVITY_ENTRIES / 2);
            for (key, _) in entries.into_iter().take(drop_count) {
                map.remove(&key);
            }
        }
    }
    if map.capacity() > 256 && map.len() * 4 < map.capacity() {
        map.shrink_to_fit();
    }
}

/// 单次 AI 回复的实时引用决策计划。
#[derive(Debug, Clone)]
pub(crate) struct QuoteDeliveryPlan {
    pub mode: QuoteReplyMode,
    pub session_id: String,
    pub trigger_seq: u64,
    pub triggered_at: Instant,
    pub is_group: bool,
    pub user_replied_to_history: bool,
    pub activity: Arc<SessionActivityTracker>,
}

impl QuoteDeliveryPlan {
    pub(crate) fn should_quote_at(&self, latest_seq: u64, now: Instant) -> bool {
        match self.mode {
            QuoteReplyMode::Always => true,
            QuoteReplyMode::Never => false,
            QuoteReplyMode::Auto => {
                let interrupted = latest_seq > self.trigger_seq;
                if !self.is_group {
                    // 私聊默认直接接话，仅当对方回复历史消息或思考期间又发了新消息时附带引用。
                    return self.user_replied_to_history || interrupted;
                }
                let slow_reply = now.saturating_duration_since(self.triggered_at)
                    >= Duration::from_secs(AUTO_QUOTE_GROUP_SLOW_SECS);
                interrupted || self.user_replied_to_history || slow_reply
            }
        }
    }

    pub(crate) fn should_quote_now(&self) -> bool {
        self.should_quote_at(self.activity.current(&self.session_id), Instant::now())
    }
}

pub(crate) fn supports_native(ctx: &AgentContext) -> bool {
    ctx.native.as_ref().is_some_and(|native| {
        native.bot.platform() == &nuono_domain::Platform::QqOfficial
            && matches!(
                native.conversation,
                Some(nuono_domain::ConversationRef::Direct { .. })
            )
    }) && ctx.message_id.as_ref().is_some_and(|id| !id.is_empty())
}

#[async_trait::async_trait]
trait ReplyOutput: Sync {
    async fn text(&self, text: String, quote: bool) -> bool;
    async fn image(&self, _bytes: &[u8]) -> bool {
        true
    }
    async fn image_with_quote(&self, bytes: &[u8], _quote: bool) -> bool {
        self.image(bytes).await
    }
    async fn audio(&self, _bytes: &[u8]) -> bool {
        true
    }
    async fn control(&self, params: Value) -> Result<Value>;
    fn native_request(&self) -> Option<Value>;
}

#[async_trait::async_trait]
impl ReplyOutput for RuntimeEventContext {
    async fn text(&self, text: String, quote: bool) -> bool {
        self.send_reply_text_with_quote(text, "AgentRuntime", quote)
            .await
    }
    async fn image(&self, bytes: &[u8]) -> bool {
        self.send_reply_image(bytes, "AgentRuntime").await
    }
    async fn image_with_quote(&self, bytes: &[u8], quote: bool) -> bool {
        self.send_reply_image_with_quote(bytes, "AgentRuntime", quote)
            .await
    }
    async fn audio(&self, bytes: &[u8]) -> bool {
        self.send_reply_audio(bytes, "AgentRuntime").await
    }
    async fn control(&self, params: Value) -> Result<Value> {
        if let Some(transport) = &self.action_transport {
            let bot = self.domain_event.as_ref().map(|event| &event.bot);
            return transport
                .call_raw("text_stream", params, bot)
                .await
                .map_err(|error| NuonoError::MessageSend(error.to_string()));
        }
        Err(NuonoError::NotImplemented(
            "当前连接不支持原生流式回复".into(),
        ))
    }
    fn native_request(&self) -> Option<Value> {
        let event = self.domain_event.as_ref()?;
        let ctx = AgentContext::from_domain_event(event)?;
        if !supports_native(&ctx) {
            return None;
        }
        Some(
            json!({"target":{"type":"conversation","conversation":ctx.native?.conversation?},"message_id":ctx.message_id?}),
        )
    }
}

struct Delivery<'a, T> {
    output: &'a T,
    policy: OutputPolicy,
    quote_plan: QuoteDeliveryPlan,
    native: Option<Value>,
    opened: bool,
    failed: bool,
    sent: String,
    segments: usize,
}
impl<'a, T: ReplyOutput> Delivery<'a, T> {
    fn new(output: &'a T, mut policy: OutputPolicy, quote_plan: QuoteDeliveryPlan) -> Self {
        let native = output.native_request().map(|mut value| {
            value["stream_id"] = json!(uuid::Uuid::new_v4().simple().to_string());
            value["interval_ms"] = json!(policy.interval_ms);
            value["protocol"] = json!(1);
            value
        });
        if policy.mode == OutputMode::Native && native.is_none() {
            policy.mode = OutputMode::Complete;
        }
        Self {
            output,
            policy,
            quote_plan,
            native,
            opened: false,
            failed: false,
            sent: String::new(),
            segments: 0,
        }
    }
    async fn command(&self, operation: &str, content: Option<&str>) -> Result<Value> {
        let mut params = self
            .native
            .clone()
            .ok_or_else(|| NuonoError::NotImplemented("原生流式不可用".into()))?;
        params["operation"] = json!(operation);
        if let Some(content) = content {
            params["content"] = json!(content);
        }
        self.output.control(params).await
    }
    async fn open(&mut self) -> bool {
        if self.opened {
            return true;
        }
        // open 指令仅用于本地探测适配器是否支持流式输出，不会实际向平台发消息。
        match self.command("open", None).await {
            Ok(value)
                if value["protocol"] == 1
                    && self
                        .native
                        .as_ref()
                        .is_some_and(|params| value["stream_id"] == params["stream_id"]) =>
            {
                self.opened = true;
                true
            }
            result => {
                tracing::warn!(error=?result.err(), "原生流式不可用，使用完整回复");
                let _ = self.command("cancel", None).await;
                self.policy.mode = OutputMode::Complete;
                false
            }
        }
    }
    async fn flush(&mut self, content: &str, _final_segment: bool) -> Result<()> {
        if content.trim().is_empty() || self.failed {
            return Ok(());
        }
        if !content.starts_with(&self.sent) {
            return Err(NuonoError::MessageSend(
                "流式输出不能修改已发送的前缀".into(),
            ));
        }
        if self.policy.mode == OutputMode::Native && content != self.sent && self.open().await {
            self.command("update", Some(content)).await?;
            self.sent = content.into();
        }
        Ok(())
    }
    async fn interrupted(&mut self, error: &NuonoError) {
        self.failed = true;
        tracing::warn!(%error, "AI 输出投递中断，不自动重放正文");
        if self.opened {
            let _ = self.command("cancel", None).await;
        }
    }
}

/// 后台回复投递与站长异常告警所需的上下文快照。
#[derive(Clone)]
pub(crate) struct DeliveryAlertMeta {
    pub db: Database,
    pub config: Arc<ConfigManager>,
    pub throttle: Arc<OwnerAlertThrottle>,
    pub platform: String,
    pub bot_id: i64,
    pub group_id: Option<i64>,
    pub user_id: i64,
    pub persona_name: Option<String>,
    pub error_reply: Option<String>,
}

impl DeliveryAlertMeta {
    pub(crate) fn build_alert(
        &self,
        status: impl Into<String>,
        model: Option<String>,
        detail: impl Into<String>,
    ) -> OwnerErrorAlert {
        OwnerErrorAlert {
            platform: self.platform.clone(),
            bot_id: self.bot_id,
            group_id: self.group_id,
            user_id: self.user_id,
            persona_name: self.persona_name.clone(),
            model,
            status: status.into(),
            detail: detail.into(),
        }
    }
}

pub(crate) async fn deliver(
    context: RuntimeEventContext,
    task: AgentRunTask,
    progress: watch::Receiver<OutputProgress>,
    policy: OutputPolicy,
    quote_plan: QuoteDeliveryPlan,
    alert_meta: DeliveryAlertMeta,
) {
    let outcome = tokio::time::timeout(
        Duration::from_secs(300),
        deliver_to(
            &context,
            task,
            progress,
            policy,
            quote_plan.clone(),
            alert_meta.error_reply.as_deref(),
        ),
    )
    .await;
    match outcome {
        Ok(Some(err)) => {
            notify_owner_ai_error(
                &alert_meta.throttle,
                &alert_meta.db,
                &alert_meta.config,
                &context,
                alert_meta.build_alert(err.status, err.model, err.detail),
            )
            .await;
        }
        Ok(None) => {}
        Err(_) => {
            tracing::warn!("AI 回复生成与投递总时限已到，不自动重放正文");
            if let Some(fallback) = alert_meta
                .error_reply
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                context
                    .send_reply_text_with_quote(
                        fallback.to_owned(),
                        "AgentRuntime",
                        quote_plan.should_quote_now(),
                    )
                    .await;
            }
            notify_owner_ai_error(
                &alert_meta.throttle,
                &alert_meta.db,
                &alert_meta.config,
                &context,
                alert_meta.build_alert(
                    "timed_out",
                    None,
                    "AI 回复生成与投递总时限（300 秒）已到，任务已中止",
                ),
            )
            .await;
        }
    }
}

async fn deliver_to<T: ReplyOutput>(
    output: &T,
    task: AgentRunTask,
    progress: watch::Receiver<OutputProgress>,
    policy: OutputPolicy,
    quote_plan: QuoteDeliveryPlan,
    error_reply: Option<&str>,
) -> Option<AgentRunErrorInfo> {
    let mut delivery = Delivery::new(output, policy, quote_plan);
    let (done, mut finished) = watch::channel(None);
    let compute = async {
        let result = task.await;
        let keep_stream = result.as_ref().is_ok_and(|reply| {
            let snapshot = progress.borrow();
            snapshot.complete && snapshot.content == reply.content
        });
        done.send_replace(Some(keep_stream));
        result
    };
    let consume = async {
        // 仅原生流式模式（如 QQ 官方私聊）在生成期间实时增量刷新；
        // 分段连发模式等完整正文（含工具轮次与表情包标记剥离）就绪后，按自然句边界与打字节奏逐条投递。
        if delivery.policy.mode != OutputMode::Native {
            let _ = finished.wait_for(|done| done.is_some()).await;
            return;
        }
        let mut interval =
            tokio::time::interval(Duration::from_millis(delivery.policy.interval_ms));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            if finished.borrow().is_some() {
                break;
            }
            tokio::select! {
                biased;
                _ = finished.changed() => break,
                _ = interval.tick() => {
                    let snapshot = progress.borrow().clone();
                    // 推理被取消或失败时不再等待缓慢的平台发送调用；
                    // 若推理正常完成，则仍需等待在途消息发送确认（ACK）。
                    let result=tokio::select! {
                        biased;
                        _=finished.wait_for(|done|*done==Some(false))=>None,
                        result=delivery.flush(&snapshot.content, false)=>Some(result),
                    };
                    match result {
                        None=>break,
                        Some(Err(error))=>delivery.interrupted(&error).await,
                        Some(Ok(()))=>{},
                    }
                }
            }
        }
    };
    let (result, ()) = tokio::join!(compute, consume);
    let snapshot = progress.borrow().clone();
    let (final_content, sticker_ref, generated_images, generated_audio, mut run_error) =
        match result {
            Ok(reply) => {
                let sticker_ref = reply.sticker.and_then(|sticker| {
                    reply
                        .context
                        .persona
                        .as_ref()
                        .map(|persona| (persona.id.clone(), sticker))
                });
                (
                    reply.content,
                    sticker_ref,
                    reply.generated_images,
                    reply.generated_audio,
                    reply.error,
                )
            }
            Err(error) => {
                tracing::warn!(%error, "Background Agent run failed");
                (
                    error_reply.unwrap_or_default().to_owned(),
                    None,
                    Vec::new(),
                    Vec::new(),
                    Some(AgentRunErrorInfo {
                        status: "failed".into(),
                        model: None,
                        detail: format!("Agent 后台执行异常：{error}"),
                    }),
                )
            }
        };
    if delivery.failed {
        if let Some(fallback) = error_reply.filter(|s| !s.trim().is_empty()) {
            let quote = delivery.segments == 0 && delivery.quote_plan.should_quote_now();
            output.text(fallback.to_owned(), quote).await;
        }
        return run_error.or_else(|| {
            Some(AgentRunErrorInfo {
                status: "delivery_failed".into(),
                model: None,
                detail: "AI 流式回复投递中断，平台发送失败".into(),
            })
        });
    }
    if delivery.policy.mode == OutputMode::Segmented
        && run_error.is_none()
        && !final_content.trim().is_empty()
    {
        let bubbles = split_chat_bubbles(&final_content, delivery.policy.segment_chars);
        for (idx, bubble) in bubbles.into_iter().enumerate() {
            let delay = bubble_delay_ms(&bubble, delivery.policy.interval_ms, idx);
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let quote = idx == 0 && delivery.quote_plan.should_quote_now();
            if !output.text(bubble, quote).await {
                let error = NuonoError::MessageSend("AI 分段回复投递失败".into());
                delivery.interrupted(&error).await;
                if let Some(fallback) = error_reply.filter(|s| !s.trim().is_empty()) {
                    let quote = delivery.segments == 0 && delivery.quote_plan.should_quote_now();
                    output.text(fallback.to_owned(), quote).await;
                }
                return Some(AgentRunErrorInfo {
                    status: "delivery_failed".into(),
                    model: None,
                    detail: format!("AI 回复投递失败：{error}"),
                });
            }
            delivery.segments += 1;
        }
        let sent_any_text = delivery.segments > 0;
        send_generated_images(output, &generated_images).await;
        send_generated_audio(output, &generated_audio).await;
        if sent_any_text && sticker_ref.is_some() {
            // 表情包紧跟最后一条文字后稍作停顿再发出，更接近真人切图发送的节奏。
            let beat = (delivery.policy.interval_ms / 2).clamp(350, 850);
            tokio::time::sleep(Duration::from_millis(beat)).await;
        }
        send_persona_sticker(
            output,
            sticker_ref,
            !sent_any_text && delivery.quote_plan.should_quote_now(),
        )
        .await;
        return None;
    }
    if snapshot.complete
        && final_content == snapshot.content
        && !final_content.trim().is_empty()
        && delivery.policy.mode == OutputMode::Native
    {
        let result = if delivery.open().await {
            delivery
                .command("complete", Some(&final_content))
                .await
                .map(|_| ())
        } else {
            let quote = delivery.quote_plan.should_quote_now();
            let sent_text = !final_content.trim().is_empty();
            output.text(final_content, quote).await;
            send_generated_images(output, &generated_images).await;
            send_generated_audio(output, &generated_audio).await;
            send_persona_sticker(
                output,
                sticker_ref,
                !sent_text && delivery.quote_plan.should_quote_now(),
            )
            .await;
            return run_error;
        };
        if let Err(error) = result {
            delivery.interrupted(&error).await;
            if let Some(fallback) = error_reply.filter(|s| !s.trim().is_empty()) {
                let quote = delivery.segments == 0 && delivery.quote_plan.should_quote_now();
                output.text(fallback.to_owned(), quote).await;
            }
            return run_error.or_else(|| {
                Some(AgentRunErrorInfo {
                    status: "delivery_failed".into(),
                    model: None,
                    detail: format!("AI 回复投递失败：{error}"),
                })
            });
        }
    } else {
        // 首轮推理被取消、失败或进入后续工具轮次时，
        // 绝不能重复发送首轮流式输出中已经发出的内容；留空兜底时保持静默。
        if delivery.opened {
            let _ = delivery.command("cancel", None).await;
        }
        let has_final_text = !final_content.trim().is_empty();
        if delivery.sent != final_content && has_final_text {
            let quote = delivery.segments == 0 && delivery.quote_plan.should_quote_now();
            output.text(final_content, quote).await;
        }
        let sent_any_text = has_final_text || delivery.segments > 0;
        send_generated_images(output, &generated_images).await;
        send_generated_audio(output, &generated_audio).await;
        // 紧跟正文发出的表情包不重复带引用条，只有纯甩表情包时才按语境引用计划决定是否引用。
        send_persona_sticker(
            output,
            sticker_ref,
            !sent_any_text && delivery.quote_plan.should_quote_now(),
        )
        .await;
        return run_error.take();
    }
    let sent_any_text = !final_content.trim().is_empty() || delivery.segments > 0;
    send_generated_images(output, &generated_images).await;
    send_generated_audio(output, &generated_audio).await;
    // 紧跟正文发出的表情包不重复带引用条，只有纯甩表情包时才按语境引用计划决定是否引用。
    send_persona_sticker(
        output,
        sticker_ref,
        !sent_any_text && delivery.quote_plan.should_quote_now(),
    )
    .await;
    run_error.take()
}

/// 读取并投递本次对话中由内置文生图工具生成的图片（受文件名规范与 10 MiB 上限保护）。
async fn send_generated_images<T: ReplyOutput>(output: &T, filenames: &[String]) {
    let dir = crate::core::paths::Paths::root().generated_media();
    for filename in filenames {
        if !nuono_ai::image_gen::is_safe_generated_media_filename(filename) {
            continue;
        }
        let path = dir.join(filename);
        let Ok(metadata) = tokio::fs::symlink_metadata(&path).await else {
            tracing::warn!(filename, "生成图片文件不存在，跳过发送");
            continue;
        };
        if !metadata.is_file()
            || metadata.len() > nuono_ai::image_gen::MAX_GENERATED_IMAGE_BYTES as u64
        {
            continue;
        }
        match tokio::fs::read(&path).await {
            Ok(bytes) if !bytes.is_empty() => {
                output.image(&bytes).await;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, filename, "读取生成图片失败");
            }
        }
    }
}

/// 读取并投递本次对话中由内置语音合成工具生成的语音文件（受文件名规范与 10 MiB 上限保护）。
async fn send_generated_audio<T: ReplyOutput>(output: &T, filenames: &[String]) {
    let dir = crate::core::paths::Paths::root().generated_media();
    for filename in filenames {
        if !nuono_ai::image_gen::is_safe_generated_media_filename(filename) {
            continue;
        }
        let path = dir.join(filename);
        let Ok(metadata) = tokio::fs::symlink_metadata(&path).await else {
            tracing::warn!(filename, "生成语音文件不存在，跳过发送");
            continue;
        };
        if !metadata.is_file() || metadata.len() > nuono_ai::tts::MAX_GENERATED_AUDIO_BYTES as u64 {
            continue;
        }
        match tokio::fs::read(&path).await {
            Ok(bytes) if !bytes.is_empty() => {
                output.audio(&bytes).await;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, filename, "读取生成语音失败");
            }
        }
    }
}

/// 读取并投递角色专属表情包图片（受路径规范与 5 MiB 上限保护，读取失败只记日志不中断主回复）。
async fn send_persona_sticker<T: ReplyOutput>(
    output: &T,
    sticker_ref: Option<(String, nuono_app::persona::PersonaSticker)>,
    quote: bool,
) {
    const MAX_STICKER_BYTES: u64 = 5 * 1024 * 1024;
    let Some((persona_id, sticker)) = sticker_ref else {
        return;
    };
    if nuono_app::persona::validate_persona_id(&persona_id).is_err()
        || nuono_app::persona::validate_asset_filename(
            nuono_app::persona::PersonaAssetKind::Sticker,
            &sticker.filename,
        )
        .is_err()
    {
        return;
    }
    let path = crate::core::paths::Paths::root()
        .persona_assets()
        .join(&persona_id)
        .join(&sticker.filename);
    let Ok(metadata) = tokio::fs::symlink_metadata(&path).await else {
        tracing::warn!(persona_id, filename = %sticker.filename, "角色表情包文件不存在，跳过发送");
        return;
    };
    if !metadata.is_file() || metadata.len() > MAX_STICKER_BYTES {
        return;
    }
    match tokio::fs::read(&path).await {
        Ok(bytes) if !bytes.is_empty() => {
            output.image_with_quote(&bytes, quote).await;
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, persona_id, filename = %sticker.filename, "读取角色表情包失败");
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/agent/output.rs"]
mod tests;
