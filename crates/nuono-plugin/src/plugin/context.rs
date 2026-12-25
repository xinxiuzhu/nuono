//! 插件运行期宿主上下文与能力访问器。

use super::{
    PluginActivationReason, PluginHttpClient, PluginSecretStore, PluginServiceHandler,
    PluginServiceRegistry, PluginServiceResult, PluginStateScope, PluginStateStore,
    PluginTaskScope,
};
use crate::api::Bot;
use crate::core::event_bus::EventBus;
use crate::core::framework_control::FrameworkControl;
use crate::core::permission::PermissionManager;
use crate::db::Database;
use anyhow::Result;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

/// 宿主构造 [`PluginContext`] 使用的内部部件包（供 `nuono-runtime` 与 `nuono-plugin-test` 装配）。
#[doc(hidden)]
pub struct PluginContextParts {
    pub db: Database,
    pub event_bus: Arc<EventBus>,
    pub permission_manager: Arc<PermissionManager>,
    pub config: Value,
    pub config_handle: crate::config::PluginConfigHandle,
    pub config_updates: crate::config::PluginConfigUpdates,
    pub secrets: PluginSecretStore,
    pub data_dir: PathBuf,
    pub bot: Option<Arc<Bot>>,
    pub http: PluginHttpClient,
    pub embeddings: crate::embedding::PluginEmbeddings,
    pub llm: crate::llm::PluginLlm,
    pub subscriptions: crate::subscriptions::Subscriptions,
    pub account_conversations: crate::agent::account::AccountConversations,
    pub locales: crate::LocaleService,
    pub assets: crate::PluginAssets,
    pub cooldown_tracker: Arc<crate::core::CooldownTracker>,
    pub command_stats: Arc<crate::core::CommandStatsManager>,
    pub framework_control: FrameworkControl,
    pub tasks: Arc<PluginTaskScope>,
    pub media_links: crate::media_link::PluginMediaLinks,
    pub services: PluginServiceRegistry,
}

impl std::fmt::Debug for PluginContextParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginContextParts")
            .field("data_dir", &self.data_dir)
            .field("has_bot", &self.bot.is_some())
            .finish_non_exhaustive()
    }
}

/// 宿主在激活阶段提供给插件的共享能力。
///
/// 所有字段保持私有并通过只读访问器暴露，以确保后续向 [`PluginContext`] 增补新宿主能力
/// 时严格遵守 SemVer 次版本兼容。插件不应自行关闭数据库或框架服务。
#[derive(Clone)]
pub struct PluginContext {
    pub(crate) db: Database,
    pub(crate) event_bus: Arc<EventBus>,
    pub(crate) permission_manager: Arc<PermissionManager>,
    /// 加载时的配置快照；热更新请使用 `config_handle().snapshot()`。
    pub(crate) config: Value,
    pub(crate) config_handle: crate::config::PluginConfigHandle,
    pub(crate) config_updates: crate::config::PluginConfigUpdates,
    pub(crate) secrets: PluginSecretStore,
    pub(crate) data_dir: PathBuf,
    pub(crate) bot: Option<Arc<Bot>>,
    pub(crate) http: PluginHttpClient,
    pub(crate) embeddings: crate::embedding::PluginEmbeddings,
    pub(crate) llm: crate::llm::PluginLlm,
    pub(crate) subscriptions: crate::subscriptions::Subscriptions,
    pub(crate) account_conversations: crate::agent::account::AccountConversations,
    pub(crate) locales: crate::LocaleService,
    pub(crate) assets: crate::PluginAssets,
    pub(crate) cooldown_tracker: Arc<crate::core::CooldownTracker>,
    pub(crate) command_stats: Arc<crate::core::CommandStatsManager>,
    pub(crate) framework_control: FrameworkControl,
    pub(crate) tasks: Arc<PluginTaskScope>,
    pub(crate) media_links: crate::media_link::PluginMediaLinks,
    pub(crate) services: PluginServiceRegistry,
}

impl std::fmt::Debug for PluginContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginContext")
            .field("data_dir", &self.data_dir)
            .field("has_bot", &self.bot.is_some())
            .finish_non_exhaustive()
    }
}

impl PluginContext {
    /// 宿主内部装配入口。
    #[doc(hidden)]
    pub fn from_parts(parts: PluginContextParts) -> Self {
        Self {
            db: parts.db,
            event_bus: parts.event_bus,
            permission_manager: parts.permission_manager,
            config: parts.config,
            config_handle: parts.config_handle,
            config_updates: parts.config_updates,
            secrets: parts.secrets,
            data_dir: parts.data_dir,
            bot: parts.bot,
            http: parts.http,
            embeddings: parts.embeddings,
            llm: parts.llm,
            subscriptions: parts.subscriptions,
            account_conversations: parts.account_conversations,
            locales: parts.locales,
            assets: parts.assets,
            cooldown_tracker: parts.cooldown_tracker,
            command_stats: parts.command_stats,
            framework_control: parts.framework_control,
            tasks: parts.tasks,
            media_links: parts.media_links,
            services: parts.services,
        }
    }

    /// 加载时的配置快照（热更新请使用 [`Self::current_config`] 或 [`Self::config_handle`]）。
    pub fn config(&self) -> &Value {
        &self.config
    }

    /// 数据库持久化句柄（自动绑定当前插件命名空间与事务支持）。
    pub fn db(&self) -> &Database {
        &self.db
    }

    /// 进程内事件总线句柄。
    pub fn event_bus(&self) -> &Arc<EventBus> {
        &self.event_bus
    }

    /// 权限管理器句柄。
    pub fn permission_manager(&self) -> &Arc<PermissionManager> {
        &self.permission_manager
    }

    /// 运行时热配置句柄。
    pub fn config_handle(&self) -> &crate::config::PluginConfigHandle {
        &self.config_handle
    }

    /// 持久配置补丁提交入口。
    pub fn config_updates(&self) -> &crate::config::PluginConfigUpdates {
        &self.config_updates
    }

    /// 当前插件作用域的密钥存储。
    pub fn secrets(&self) -> &PluginSecretStore {
        &self.secrets
    }

    /// 当前插件数据目录路径。
    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// 进程级 routed Bot 动作句柄。
    pub fn bot(&self) -> Option<&Arc<Bot>> {
        self.bot.as_ref()
    }

    /// 默认预配置的 HTTP 客户端。
    pub fn http(&self) -> &PluginHttpClient {
        &self.http
    }

    /// 宿主托管的 embedding 模型入口。
    pub fn embeddings(&self) -> &crate::embedding::PluginEmbeddings {
        &self.embeddings
    }

    /// 宿主托管的无状态大模型文本补全入口。
    pub fn llm(&self) -> &crate::llm::PluginLlm {
        &self.llm
    }

    /// 账号级对话代理入口。
    pub fn account_conversations(&self) -> &crate::agent::account::AccountConversations {
        &self.account_conversations
    }

    /// 语言与本地化服务入口。
    pub fn locales(&self) -> &crate::LocaleService {
        &self.locales
    }

    /// 插件静态素材与缓存管理入口。
    pub fn assets(&self) -> &crate::PluginAssets {
        &self.assets
    }

    /// 指令冷却追踪器。
    pub fn cooldown_tracker(&self) -> &Arc<crate::core::CooldownTracker> {
        &self.cooldown_tracker
    }

    /// 指令调用统计管理器。
    pub fn command_stats(&self) -> &Arc<crate::core::CommandStatsManager> {
        &self.command_stats
    }

    /// 宿主与扩展层使用的框架控制信号发送器；普通业务插件请勿直接调用。
    #[doc(hidden)]
    pub fn host_framework_control(&self) -> &FrameworkControl {
        &self.framework_control
    }

    /// 当前插件的受管后台任务作用域。
    pub fn tasks(&self) -> &Arc<PluginTaskScope> {
        &self.tasks
    }

    /// 宿主签发的短时效媒体链接入口。
    pub fn media_links(&self) -> &crate::media_link::PluginMediaLinks {
        &self.media_links
    }

    /// 向宿主服务总线注册当前插件的跨插件动作处理器；插件停用或卸载时由宿主自动摘除。
    pub fn register_service(&self, handler: Arc<dyn PluginServiceHandler>) {
        if self.tasks.is_closed() {
            tracing::warn!(
                plugin = %self.tasks.plugin_name(),
                "插件作用域已关闭，忽略延迟注册的服务处理器"
            );
            return;
        }
        self.services.register(self.tasks.plugin_name(), handler);
    }

    /// 返回宿主共享服务注册表引用，供插件内部子组件或后台任务按需动态调用其他插件服务。
    #[must_use]
    pub fn services(&self) -> &PluginServiceRegistry {
        &self.services
    }

    /// 检查指定服务插件当前是否在线并已注册处理器。
    #[must_use]
    pub fn has_service(&self, plugin_id: &str) -> bool {
        self.services.has_service(plugin_id)
    }

    /// 通过宿主通用服务总线实时调用指定插件的命名动作。
    pub async fn call_service(
        &self,
        plugin_id: &str,
        action: &str,
        payload: serde_json::Value,
    ) -> PluginServiceResult<serde_json::Value> {
        self.services.call(plugin_id, action, payload).await
    }

    /// 通过宿主通用服务总线实时发起强类型序列化/反序列化动作调用。
    pub async fn call_service_typed<Req, Resp>(
        &self,
        plugin_id: &str,
        action: &str,
        request: &Req,
    ) -> PluginServiceResult<Resp>
    where
        Req: serde::Serialize + ?Sized,
        Resp: serde::de::DeserializeOwned,
    {
        self.services.call_typed(plugin_id, action, request).await
    }

    /// 解析 `storage_declaration` 中声明的外部资源（External asset）在数据库迁移或目录重定位后的实际路径。
    /// 请通过此稳定 key 查询路径，不要缓存首次部署时的原始绝对路径。
    pub fn external_asset_path(
        &self,
        key: &str,
        declared: &std::path::Path,
    ) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(
            declared.is_absolute(),
            "external asset default must be absolute"
        );
        anyhow::ensure!(
            !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "invalid external asset key"
        );
        let data = self
            .data_dir
            .parent()
            .ok_or_else(|| anyhow::anyhow!("plugin data root has no parent"))?;
        let receipt = data.join(".portable-external/completed.json");
        if !receipt.exists() {
            return Ok(declared.into());
        }
        anyhow::ensure!(
            std::fs::metadata(&receipt)?.len() <= 4 * 1024 * 1024,
            "external asset receipt too large"
        );
        let value = nuono_domain::scalar::parse_json(&std::fs::read_to_string(receipt)?)?;
        let identity = format!("{}/{}", self.tasks.plugin, key);
        let mapped = value
            .get("assets")
            .and_then(Value::as_array)
            .is_some_and(|assets| {
                assets.iter().any(|asset| {
                    asset.get("identity").and_then(Value::as_str) == Some(identity.as_str())
                        && asset.get("restore").and_then(Value::as_bool) == Some(true)
                        && asset.get("declared_path").and_then(Value::as_str) == declared.to_str()
                })
            });
        if !mapped {
            return Ok(declared.into());
        }
        let target = value
            .get("targets")
            .and_then(|v| v.get(&identity))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("external asset receipt has no mapped path"))?;
        let path = PathBuf::from(target);
        anyhow::ensure!(
            path.is_absolute(),
            "external asset receipt contains a relative path"
        );
        Ok(path)
    }

    /// 当前激活来自启动、手动启用还是实例重建；行为顺序在三种情况下保持一致。
    pub fn activation_reason(&self) -> PluginActivationReason {
        self.tasks.activation_reason
    }

    /// Obscura 页面抓取入口，绑定本插件生命周期；需启用 SDK 的 `obscura` feature。
    pub fn browser(&self) -> crate::browser::PluginBrowser {
        crate::browser::PluginBrowser::for_scope(self.tasks.clone())
    }

    /// 在线程里生成图片或执行其它 CPU 工作，配额与生命周期由宿主管理。
    pub async fn render<T, F>(&self, name: &str, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        self.tasks.render(name, job).await
    }

    /// 读取一次当前宿主策略，再把该快照传给编码器
    /// （在渲染闭包内）。此处绝不重编码已有上传。
    pub async fn image_output_settings(&self) -> Result<crate::ImageOutputSettings> {
        self.tasks.image_output_settings().await
    }
    /// 启动一个随插件生命周期管理的后台任务。
    ///
    /// 任务 panic 由宿主捕获并记日志；`on_disable` / `on_unload` 之前宿主会 abort
    /// 并等待所有受管任务退出，插件不再需要自己维护 JoinHandle 列表。
    pub fn spawn<F>(&self, name: &str, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.tasks.spawn(name, fut)
    }

    pub async fn get_config(&self, _plugin_name: &str, key: &str) -> Option<Value> {
        self.config_handle.snapshot().get(key).cloned()
    }

    /// 按声明的类型读取当前配置，每次调用取得同一份完整快照。
    pub fn typed_config<T: crate::ConfigSchema>(&self) -> crate::NuonoResult<T> {
        T::from_value(self.current_config().as_ref())
    }

    /// 创建并绑定到当前宿主句柄的热更新配置对象，省去手动 `default() + bind(ctx)` 样板。
    pub fn live_config<T: crate::ConfigSchema>(&self) -> crate::NuonoResult<crate::LiveConfig<T>> {
        let config = crate::LiveConfig::<T>::default();
        config.bind(self)?;
        Ok(config)
    }

    pub fn current_config(&self) -> Arc<Value> {
        self.config_handle.snapshot()
    }

    /// 插件注册名，用于日志和业务命名空间。
    pub fn plugin_name(&self) -> &str {
        self.tasks.plugin_name()
    }

    /// 当前插件的宿主治理订阅能力入口。禁用插件不会删除用户已开启的订阅。
    pub fn subscriptions(&self) -> &crate::subscriptions::Subscriptions {
        &self.subscriptions
    }

    /// 定时任务在插件停用或重建时自动取消。
    pub fn schedule<F, Fut>(
        &self,
        name: &str,
        schedule: crate::Schedule,
        job: F,
    ) -> Result<crate::ScheduledTask>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        self.tasks.schedule(name, schedule, job)
    }

    /// 打开当前插件默认集合（`"default"`）下的全局共享状态存取器。
    ///
    /// 等价于 `self.state("default", PluginStateScope::global())`，适合存放简单的插件级键值状态。
    ///
    /// # Errors
    /// 插件身份不符合持久化命名规则时返回错误。
    pub fn global_state(&self) -> crate::error::Result<PluginStateStore> {
        self.state("default", PluginStateScope::global())
    }

    /// 打开当前插件的共享状态集合。宿主绑定插件身份。
    ///
    /// # Errors
    /// 插件身份或集合名不符合持久化命名规则时返回错误。
    pub fn state(
        &self,
        collection: &str,
        scope: PluginStateScope,
    ) -> crate::error::Result<PluginStateStore> {
        let collection =
            crate::db::PluginStateCollection::new(self.plugin_name(), collection, scope)?;
        Ok(PluginStateStore::new(self.db.clone(), collection))
    }

    /// 确保插件数据目录存在（异步创建）
    pub async fn ensure_data_dir(&self) -> Result<()> {
        tokio::fs::create_dir_all(&self.data_dir)
            .await
            .map_err(|e| anyhow::anyhow!("创建数据目录失败: {}", e))
    }
}
