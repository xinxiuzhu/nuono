//! 宿主侧 Agent 回复投递实现；平台网络 I/O 期间不阻塞模型推理任务。
use std::sync::OnceLock;

use crate::{
    agent::alerts::{OwnerErrorAlert, notify_owner_ai_error},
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
/// 群聊智能自动引用兜底阈值：无人插话时正常推理直接自然接话，仅超过该时长才补附引用避免脱节。
const AUTO_QUOTE_GROUP_SLOW_SECS: u64 = 120;

/// 进程级会话入站活跃序号表：每次收到聊天消息 O(1) 自增，零数据库开销，用于判断 AI 思考期间群内是否有人插话。
fn session_activity_map() -> &'static DashMap<String, u64> {
    static MAP: OnceLock<DashMap<String, u64>> = OnceLock::new();
    MAP.get_or_init(DashMap::new)
}

/// 记录某会话收到一条新的入站消息，并返回最新递增序号。
pub(crate) fn record_session_message(session_id: &str) -> u64 {
    if session_id.is_empty() {
        return 0;
    }
    let map = session_activity_map();
    let mut entry = map.entry(session_id.to_owned()).or_insert(0);
    *entry = entry.saturating_add(1);
    *entry
}

/// 读取某会话当前的入站消息序号。
pub(crate) fn current_session_activity(session_id: &str) -> u64 {
    if session_id.is_empty() {
        return 0;
    }
    session_activity_map()
        .get(session_id)
        .map_or(0, |entry| *entry)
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
        self.should_quote_at(current_session_activity(&self.session_id), Instant::now())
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
impl ReplyOutput for RuntimeEventContext<'_> {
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
        if let (Some(transport), Some(event)) = (&self.action_transport, &self.domain_event) {
            return transport
                .call_raw("text_stream", params, Some(&event.bot))
                .await
                .map_err(|error| NuonoError::MessageSend(error.to_string()));
        }
        if let Some(sink) = &self.action_sink {
            return sink
                .call_action(json!({"action":"text_stream","params":params}))
                .await;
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
    next_send: Instant,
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
            next_send: Instant::now(),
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
    async fn flush(&mut self, content: &str, final_segment: bool) -> Result<()> {
        if content.trim().is_empty() || self.failed {
            return Ok(());
        }
        if !content.starts_with(&self.sent) {
            return Err(NuonoError::MessageSend(
                "流式输出不能修改已发送的前缀".into(),
            ));
        }
        match self.policy.mode {
            OutputMode::Complete => {}
            OutputMode::Native => {
                if content != self.sent && self.open().await {
                    self.command("update", Some(content)).await?;
                    self.sent = content.into();
                }
            }
            OutputMode::Segmented => {
                let remaining = &content[self.sent.len()..];
                if remaining.trim().is_empty() {
                    if final_segment {
                        self.sent.push_str(remaining);
                    }
                    return Ok(());
                }
                let end = remaining
                    .char_indices()
                    .nth(self.policy.segment_chars)
                    .map(|(index, _)| index);
                let end = match end {
                    Some(end) => end,
                    None if final_segment => remaining.len(),
                    _ => return Ok(()),
                };
                if end == 0 {
                    return Ok(());
                }
                // 纯空白片段不单独发往平台，仅推进源文本游标并继续等待下一段可见内容。
                if remaining[..end].trim().is_empty() {
                    self.sent.push_str(&remaining[..end]);
                    return Ok(());
                }
                if self.segments >= MAX_SEGMENTS {
                    return Err(NuonoError::MessageSend("AI 回复超过 32 段投递上限".into()));
                }
                tokio::time::sleep_until(self.next_send).await;
                // 分段连发时仅首段按实时语境策略决定是否引用，后续段落一律直接连发避免重复刷屏引用条。
                let quote = self.segments == 0 && self.quote_plan.should_quote_now();
                if !self.output.text(remaining[..end].into(), quote).await {
                    return Err(NuonoError::MessageSend("AI 分段回复投递失败".into()));
                }
                self.sent.push_str(&remaining[..end]);
                self.segments += 1;
                self.next_send = Instant::now() + Duration::from_millis(self.policy.interval_ms);
            }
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
    pub config: std::sync::Arc<ConfigManager>,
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
    context: RuntimeEventContext<'_>,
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
    if snapshot.complete
        && final_content == snapshot.content
        && !final_content.trim().is_empty()
        && delivery.policy.mode != OutputMode::Complete
    {
        let result = match delivery.policy.mode {
            OutputMode::Native => {
                if delivery.open().await {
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
                }
            }
            OutputMode::Segmented => {
                async {
                    while delivery.sent.len() < final_content.len() {
                        delivery.flush(&final_content, true).await?;
                    }
                    Ok(())
                }
                .await
            }
            OutputMode::Complete => unreachable!("complete delivery handled below"),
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
