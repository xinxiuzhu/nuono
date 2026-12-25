//! 供插件发起无状态文本补全的宿主大模型能力接口。
//!
//! 插件调用此接口时直接复用宿主管理后台「AI → 模型管理」中已配置的模型槽位与用量统计，
//! 不绑定个人聊天历史或长期记忆，也不向插件暴露任何模型 API Key。

use std::{sync::Arc, time::Duration};

use crate::{NuonoError, NuonoResult, PluginTaskScope};

const MAX_PROMPT_BYTES: usize = 128 * 1024;
const MAX_SYSTEM_PROMPT_BYTES: usize = 16 * 1024;
const MAX_OUTPUT_TOKENS: u32 = 16_384;
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(90);

/// 插件请求宿主大模型时选择的模型槽位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum PluginLlmSlot {
    /// 优先使用「判断/整理」模型槽位；未配置时自动回退「主力对话」模型及备用链。
    #[default]
    Compact,
    /// 优先使用「主力对话」模型槽位及备用链。
    Chat,
}

/// 插件无状态文本补全请求。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PluginLlmRequest {
    /// 可选的系统提示词。
    pub system_prompt: Option<String>,
    /// 本次请求的主输入内容。
    pub prompt: String,
    /// 期望使用的宿主模型槽位，默认优先选用判断/整理槽位。
    pub slot: PluginLlmSlot,
    /// 可选的单次输出最大 Token 数。
    pub max_tokens: Option<u32>,
    /// 可选的采样温度（`0.0..=2.0`）。
    pub temperature: Option<f32>,
}

impl PluginLlmRequest {
    /// 创建一条默认走判断/整理槽位的无状态文本补全请求。
    #[must_use]
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            system_prompt: None,
            prompt: prompt.into(),
            slot: PluginLlmSlot::Compact,
            max_tokens: None,
            temperature: None,
        }
    }

    /// 设置系统提示词。
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// 指定目标模型槽位。
    #[must_use]
    pub fn with_slot(mut self, slot: PluginLlmSlot) -> Self {
        self.slot = slot;
        self
    }

    /// 限制本次响应最大输出 Token 数。
    #[must_use]
    pub fn with_max_tokens(mut self, tokens: u32) -> Self {
        self.max_tokens = Some(tokens);
        self
    }

    /// 指定采样温度（`0.0..=2.0`）。
    #[must_use]
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// 校验请求参数是否在安全边界内。
    ///
    /// # Errors
    /// 当提示词为空、体积超限或采样参数非法时返回校验错误。
    pub fn validate(&self) -> NuonoResult<()> {
        if self.prompt.trim().is_empty() {
            return Err(NuonoError::Validation("大模型请求正文不能为空".into()));
        }
        if self.prompt.len() > MAX_PROMPT_BYTES {
            return Err(NuonoError::Validation(format!(
                "大模型请求正文超过上限（最多 {MAX_PROMPT_BYTES} 字节）"
            )));
        }
        if let Some(system) = self.system_prompt.as_deref()
            && system.len() > MAX_SYSTEM_PROMPT_BYTES
        {
            return Err(NuonoError::Validation(format!(
                "大模型系统提示词超过上限（最多 {MAX_SYSTEM_PROMPT_BYTES} 字节）"
            )));
        }
        if let Some(max_tokens) = self.max_tokens
            && !(1..=MAX_OUTPUT_TOKENS).contains(&max_tokens)
        {
            return Err(NuonoError::Validation(format!(
                "max_tokens 必须在 1 至 {MAX_OUTPUT_TOKENS} 之间"
            )));
        }
        if let Some(temperature) = self.temperature
            && (!temperature.is_finite() || !(0.0..=2.0).contains(&temperature))
        {
            return Err(NuonoError::Validation(
                "temperature 必须在 0.0 至 2.0 之间".into(),
            ));
        }
        Ok(())
    }
}

/// 宿主无状态文本补全返回结果。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PluginLlmResponse {
    /// 模型生成的正文文本（不包含推理思维链）。
    pub content: String,
    /// 实际响应本次请求的模型标识。
    pub model: String,
}

impl PluginLlmResponse {
    /// 构造一条补全响应（供宿主实现与测试桩使用）。
    #[must_use]
    pub fn new(content: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            model: model.into(),
        }
    }
}

/// 由宿主或测试桩实现的无状态文本补全底层端口。
#[async_trait::async_trait]
pub trait PluginLlmPort: Send + Sync {
    /// 提交一次无状态文本补全请求。
    async fn complete(&self, request: PluginLlmRequest) -> NuonoResult<PluginLlmResponse>;
}

/// 供插件使用的无状态大模型调用入口。
#[derive(Clone, Default)]
pub struct PluginLlm {
    port: Option<Arc<dyn PluginLlmPort>>,
    scope: Option<Arc<PluginTaskScope>>,
}

impl std::fmt::Debug for PluginLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginLlm")
            .field("configured", &self.port.is_some())
            .finish_non_exhaustive()
    }
}

impl PluginLlm {
    /// 由宿主或测试框架装配底层补全端口与插件任务作用域。
    #[must_use]
    pub fn from_port(port: Arc<dyn PluginLlmPort>, scope: Arc<PluginTaskScope>) -> Self {
        Self {
            port: Some(port),
            scope: Some(scope),
        }
    }

    /// 宿主是否挂载了大模型补全能力端口。
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.port.is_some()
    }

    /// 发起一次无状态文本补全，并自动绑定当前插件的生命周期取消与超时保护。
    ///
    /// # Errors
    /// 参数非法、插件已停用、宿主未启用 AI 模型或上游推理失败时返回错误。
    pub async fn complete(&self, request: PluginLlmRequest) -> NuonoResult<PluginLlmResponse> {
        request.validate()?;
        let port = self
            .port
            .clone()
            .ok_or_else(|| NuonoError::NotImplemented("宿主未提供大模型文本补全能力".into()))?;
        let scope = self
            .scope
            .as_ref()
            .ok_or_else(|| NuonoError::Validation("插件任务作用域不可用".into()))?;
        if scope.is_closed() {
            return Err(NuonoError::Validation(
                "插件已停用，无法发起大模型请求".into(),
            ));
        }

        let (mut send, receive) = tokio::sync::oneshot::channel();
        if !scope.try_spawn("plugin-llm-complete", async move {
            let result = tokio::select! {
                biased;
                _ = send.closed() => return,
                result = tokio::time::timeout(DEFAULT_CALL_TIMEOUT, port.complete(request)) => {
                    result.unwrap_or_else(|_| Err(NuonoError::Internal("宿主大模型调用超时".into())))
                }
            };
            let _ = send.send(result);
        }) {
            return Err(NuonoError::Validation(
                "插件已停用或后台任务配额已满，无法发起大模型请求".into(),
            ));
        }

        let response = receive
            .await
            .map_err(|_| NuonoError::Validation("大模型请求已被取消".into()))??;
        if scope.is_closed() {
            return Err(NuonoError::Validation("插件作用域已关闭".into()));
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    struct PendingPort {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        active: Arc<AtomicUsize>,
    }

    #[crate::async_trait]
    impl PluginLlmPort for PendingPort {
        async fn complete(&self, _request: PluginLlmRequest) -> NuonoResult<PluginLlmResponse> {
            struct ActiveGuard(Arc<AtomicUsize>);
            impl Drop for ActiveGuard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            self.active.fetch_add(1, Ordering::SeqCst);
            let _guard = ActiveGuard(self.active.clone());
            if let Some(entered) = self.entered.lock().expect("锁未中毒").take() {
                let _ = entered.send(());
            }
            std::future::pending::<NuonoResult<PluginLlmResponse>>().await
        }
    }

    #[test]
    fn request_validation_checks_bounds() {
        assert!(PluginLlmRequest::new("   ").validate().is_err());
        assert!(
            PluginLlmRequest::new("ok")
                .with_max_tokens(0)
                .validate()
                .is_err()
        );
        assert!(
            PluginLlmRequest::new("ok")
                .with_temperature(2.5)
                .validate()
                .is_err()
        );
        assert!(
            PluginLlmRequest::new("ok")
                .with_system_prompt("system")
                .with_max_tokens(1024)
                .with_temperature(0.2)
                .validate()
                .is_ok()
        );
    }

    #[tokio::test]
    async fn scope_shutdown_cancels_in_flight_llm_request() {
        let scope = Arc::new(PluginTaskScope::new("synthetic-llm"));
        let (entered, ready) = tokio::sync::oneshot::channel();
        let active = Arc::new(AtomicUsize::new(0));
        let llm = PluginLlm::from_port(
            Arc::new(PendingPort {
                entered: Mutex::new(Some(entered)),
                active: active.clone(),
            }),
            scope.clone(),
        );

        let (result, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(llm.complete(PluginLlmRequest::new("总结今天聊天")), async {
                ready.await.expect("端口已进入");
                assert_eq!(active.load(Ordering::SeqCst), 1);
                scope.shutdown().await;
            })
        })
        .await
        .expect("关闭作用域应及时中止在途请求");

        assert!(result.is_err());
        assert!(scope.is_closed());
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
}
