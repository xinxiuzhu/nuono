//! 插件托管 HTTP 客户端与构造器。

use anyhow::Result;
use std::sync::{Arc, LazyLock};

/// 插件 HTTP 客户端
///
/// 封装 `reqwest::Client`，提供 GET/POST/JSON 便捷方法。
/// 默认超时 10 秒，自动 follow redirect。需要自定义超时或代理时用
/// [`PluginHttpClient::builder`]，例如下载大文件的插件可放宽总超时：
///
/// 文档测试会实际构造客户端；此步骤不会连接代理或发送请求。
///
/// ```rust
/// use nuono_plugin::PluginHttpClient;
/// use std::time::Duration;
///
/// let http = PluginHttpClient::builder()
///     .timeout(Duration::from_secs(120))
///     .proxy(Some("http://127.0.0.1:7890"))
///     .try_build()?;
/// # Ok::<(), anyhow::Error>(())
/// ```
#[derive(Clone)]
pub struct PluginHttpClient {
    client: reqwest::Client,
    settings: Arc<PluginHttpSettings>,
}

impl std::fmt::Debug for PluginHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginHttpClient")
            .field("timeout", &self.settings.timeout)
            .field("connect_timeout", &self.settings.connect_timeout)
            .field("has_proxy", &self.settings.proxy.is_some())
            .field("follow_redirects", &self.settings.follow_redirects)
            .field("retry_protocol_nacks", &self.settings.retry_protocol_nacks)
            .finish_non_exhaustive()
    }
}

// 保留生效的 SDK 设置，包括旧版 builder 的回退。
// 不要 derive Debug：显式代理 URL 可能含凭据。
#[derive(Clone)]
struct PluginHttpSettings {
    timeout: Option<std::time::Duration>,
    connect_timeout: Option<std::time::Duration>,
    proxy: Option<String>,
    follow_redirects: bool,
    retry_protocol_nacks: bool,
}
impl PluginHttpSettings {
    fn defaults() -> Self {
        Self {
            timeout: Some(std::time::Duration::from_secs(10)),
            connect_timeout: Some(std::time::Duration::from_secs(5)),
            proxy: None,
            follow_redirects: true,
            retry_protocol_nacks: true,
        }
    }
    fn reqwest_defaults() -> Self {
        Self {
            timeout: None,
            connect_timeout: None,
            ..Self::defaults()
        }
    }
}

/// [`PluginHttpClient`] 的构造器，字段与 `ctx.http` 默认值一致。
#[derive(Clone)]
pub struct PluginHttpClientBuilder {
    settings: PluginHttpSettings,
}

impl std::fmt::Debug for PluginHttpClientBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginHttpClientBuilder")
            .field("timeout", &self.settings.timeout)
            .field("connect_timeout", &self.settings.connect_timeout)
            .field("has_proxy", &self.settings.proxy.is_some())
            .field("follow_redirects", &self.settings.follow_redirects)
            .field("retry_protocol_nacks", &self.settings.retry_protocol_nacks)
            .finish()
    }
}

impl PluginHttpClientBuilder {
    /// 请求总超时（含响应体读取），默认 10 秒。
    pub fn timeout(mut self, timeout: std::time::Duration) -> Self {
        self.settings.timeout = Some(timeout);
        self
    }

    /// 建立连接的超时，默认 5 秒。
    pub fn connect_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.settings.connect_timeout = Some(timeout);
        self
    }

    /// HTTP(S) 代理地址，如 `http://127.0.0.1:7890`；`None` 沿用 reqwest 默认代理策略。
    pub fn proxy(mut self, proxy: Option<&str>) -> Self {
        self.settings.proxy = proxy.map(str::to_string);
        self
    }

    /// 是否自动跟随重定向，默认沿用 reqwest 策略。关闭后将 3xx 原响应交给调用者。
    /// 对需要明确处理构造失败的客户端，使用 [`Self::try_build`]。
    pub fn follow_redirects(mut self, enabled: bool) -> Self {
        self.settings.follow_redirects = enabled;
        self
    }

    /// 是否沿用 reqwest 默认的 protocol NACK 重试。关闭后所有请求都不自动重试。
    /// 这不限制调用方主动发送新请求，也不能判断远端是否已处理一个断开的请求。
    pub fn retry_protocol_nacks(mut self, enabled: bool) -> Self {
        self.settings.retry_protocol_nacks = enabled;
        self
    }

    fn configured_client(&self, strict_proxy: bool) -> Result<PluginHttpClient> {
        let mut settings = self.settings.clone();
        let mut builder = reqwest::Client::builder();
        if let Some(timeout) = settings.timeout {
            builder = builder.timeout(timeout);
        }
        if let Some(timeout) = settings.connect_timeout {
            builder = builder.connect_timeout(timeout);
        }
        if !settings.follow_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        if !settings.retry_protocol_nacks {
            builder = builder.retry(reqwest::retry::never());
        }
        if let Some(proxy) = settings.proxy.as_deref() {
            match reqwest::Proxy::all(proxy) {
                Ok(proxy) => builder = builder.proxy(proxy),
                Err(_) if strict_proxy => return Err(anyhow::anyhow!("插件 HTTP 代理地址无效")),
                Err(_) => {
                    // 保留旧版构建行为，且不记录代理凭据。
                    tracing::warn!("插件 HTTP 代理地址无效，忽略");
                    settings.proxy = None;
                }
            }
        }
        let client = builder
            .build()
            .map_err(|_| anyhow::anyhow!("插件 HTTP 客户端构造失败"))?;
        Ok(PluginHttpClient {
            client,
            settings: Arc::new(settings),
        })
    }

    /// 严格构造：无效代理或客户端构造失败返回错误，不回落到默认 HTTP 策略。
    pub fn try_build(self) -> Result<PluginHttpClient> {
        self.configured_client(true)
    }

    /// 保留既有默认构造行为。默认策略构造失败时使用 reqwest 默认客户端。
    ///
    /// 禁重定向/重试的策略绝不静默回落；该模式构造失败会 panic。需要处理
    /// 构造失败的业务必须使用 [`Self::try_build`] 或
    /// [`PluginHttpClient::without_redirects_and_retries`]。
    pub fn build(self) -> PluginHttpClient {
        match self.configured_client(false) {
            Ok(client) => client,
            Err(_) if self.settings.follow_redirects && self.settings.retry_protocol_nacks => {
                PluginHttpClient {
                    client: reqwest::Client::default(),
                    settings: Arc::new(PluginHttpSettings::reqwest_defaults()),
                }
            }
            Err(_) => panic!("插件 HTTP 限定策略构造失败；请使用 try_build 处理错误"),
        }
    }
}

/// 进程内共享的默认插件 HTTP 客户端，复用统一的 TLS 根证书校验器与连接池。
static DEFAULT_PLUGIN_HTTP_CLIENT: LazyLock<PluginHttpClient> =
    LazyLock::new(|| PluginHttpClient::builder().build());

impl PluginHttpClient {
    pub fn new() -> Self {
        DEFAULT_PLUGIN_HTTP_CLIENT.clone()
    }

    pub fn builder() -> PluginHttpClientBuilder {
        PluginHttpClientBuilder {
            settings: PluginHttpSettings::defaults(),
        }
    }

    /// 在当前实例的有效超时、连接超时、代理和策略基础上构造衍生客户端。
    /// 衍生客户端有独立连接池；插件自己的任务 scope 和并发许可不由该方法改动。
    pub fn rebuild_builder(&self) -> PluginHttpClientBuilder {
        PluginHttpClientBuilder {
            settings: self.settings.as_ref().clone(),
        }
    }

    /// 用当前配置派生不跟随重定向、也不重试协议错误的客户端。
    /// 构造失败返回错误，绝不使用策略不同的默认客户端。
    /// 调用者仍需在同一受管任务与并发许可内发起请求，并自行处理 3xx/未知结果。
    pub fn without_redirects_and_retries(&self) -> Result<Self> {
        self.rebuild_builder()
            .follow_redirects(false)
            .retry_protocol_nacks(false)
            .try_build()
    }

    pub async fn get_text(&self, url: &str) -> Result<String> {
        let resp = self.client.get(url).send().await?;
        Ok(resp.text().await?)
    }

    pub async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        let resp = self.client.get(url).send().await?;
        Ok(resp.json::<T>().await?)
    }

    pub async fn get_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let resp = self.client.get(url).send().await?;
        Ok(resp.bytes().await?.to_vec())
    }

    pub async fn post_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        body: &impl serde::Serialize,
    ) -> Result<T> {
        let resp = self.client.post(url).json(body).send().await?;
        Ok(resp.json::<T>().await?)
    }

    pub async fn post_text(&self, url: &str, body: &str) -> Result<String> {
        let resp = self.client.post(url).body(body.to_string()).send().await?;
        Ok(resp.text().await?)
    }

    pub fn raw(&self) -> &reqwest::Client {
        &self.client
    }
}

impl Default for PluginHttpClient {
    fn default() -> Self {
        Self::new()
    }
}
