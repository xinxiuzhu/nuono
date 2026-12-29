//! 供插件 handler 使用的类型化配置辅助。

use crate::{NuonoError, NuonoResult, PluginConfigField, PluginContext, Value};
pub use nuono_app::config_schema::{ConfigurationMigration, ConfigurationTarget};
use std::{
    any::Any,
    marker::PhantomData,
    sync::{Arc, RwLock},
};

mod updates;
pub use updates::{PluginConfigSnapshot, PluginConfigUpdatePort, PluginConfigUpdates};

mod decode;
#[doc(hidden)]
pub use decode::{
    DecodeConfigFloat, decode_bool, decode_float, decode_int, decode_json_string_list,
    decode_object, decode_string, decode_string_list, normalize_json_string_lists,
};

/// 配置字段、默认值与解码，通常由 `#[derive(ConfigSchema)]` 生成。
///
/// derive 同时保留固有的 `get_schema`、`default_value` 与 `from_value` 方法，
/// 并直接按字段类型生成 `decode_value`，无需再派生 `serde::Deserialize` 或手写
/// `#[serde(crate = ...)]`。
/// 派生字段默认以从 0 起的声明位置作为 UI 顺序；
/// 显式 `#[config(order = ...)]` 会覆盖该字段位置。schema
/// 向量本身仍保留声明顺序，即使存在覆盖也是如此。
pub trait ConfigSchema: Sized {
    fn get_schema() -> Vec<PluginConfigField>;
    fn default_value() -> Value {
        crate::config_validation::config_defaults(&Self::get_schema())
    }
    /// 把可接受输入规整为存储 schema 声明的类型。
    ///
    /// 带显式编码列表的 derive 在字段校验前调用它。
    /// 默认实现保持输入不变。
    fn normalize_value(value: Value) -> NuonoResult<Value> {
        Ok(value)
    }
    /// 把已校验的存储值解码为配置的 Rust 字段类型。
    ///
    /// 使用 `#[derive(ConfigSchema)]` 时会自动生成按字段类型的直接解码实现；
    /// 手写实现可按需直接读取 JSON 对象或委托给 `serde_json::from_value`。
    fn decode_value(value: Value) -> NuonoResult<Self>;
    fn from_value(value: &Value) -> NuonoResult<Self> {
        let fields = Self::get_schema();
        crate::config_validation::validate_config_fields(&fields)
            .map_err(NuonoError::ConfigValidation)?;
        let incoming = value
            .as_object()
            .ok_or_else(|| NuonoError::ConfigValidation("配置必须是 JSON 对象".into()))?;
        let mut merged = crate::config_validation::config_defaults(&fields);
        for (key, value) in incoming {
            merged[key] = value.clone();
        }
        let merged = Self::normalize_value(merged)?;
        for field in &fields {
            crate::config_validation::validate_config_field_value(
                &field.key,
                &merged[&field.key],
                field,
            )
            .map_err(NuonoError::ConfigValidation)?;
        }
        Self::decode_value(merged)
    }
}

/// 从宿主最新的有效快照读取类型化配置。
///
/// 在 [`crate::Plugin::mount`] 中推荐直接调用 `ctx.live_config::<MyConfig>()`
/// 构造并绑定宿主句柄；也可存入 `Arc` 状态供指令提取器读取。
/// 每次 [`Self::get`] 解码一份一致快照；[`Self::snapshot`] 会在宿主发布新快照前
/// 复用共享的 `Arc<T>`。绑定前使用配置类型声明的默认值。
///
/// ```
/// use nuono_plugin::prelude::*;
///
/// #[derive(Debug, ConfigSchema)]
/// struct MyConfig {
///     #[config(default = "pong")]
///     greeting: String,
/// }
/// let config = LiveConfig::<MyConfig>::default();
/// assert_eq!(config.get().unwrap().greeting, "pong");
/// ```
pub struct LiveConfig<T> {
    state: Arc<RwLock<LiveConfigState>>,
    marker: PhantomData<fn() -> T>,
}

impl<T> Clone for LiveConfig<T> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            marker: PhantomData,
        }
    }
}

impl<T> std::fmt::Debug for LiveConfig<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveConfig").finish_non_exhaustive()
    }
}

struct LiveConfigState {
    handle: PluginConfigHandle,
    cached: Option<TypedSnapshot>,
}

struct TypedSnapshot {
    source: Arc<Value>,
    // 保持 LiveConfig<T> 既有的 get() Send/Sync 行为，即使
    // 拥有的 T 非 Send。只有 snapshot() 要求 T: Send + Sync。
    value: Arc<dyn Any + Send + Sync>,
}

impl LiveConfigState {
    fn cached<T: Send + Sync + 'static>(&self, source: &Arc<Value>) -> Option<Arc<T>> {
        self.cached
            .as_ref()
            .filter(|cached| Arc::ptr_eq(&cached.source, source))
            .map(|cached| {
                cached
                    .value
                    .clone()
                    .downcast::<T>()
                    .expect("a LiveConfig only caches its own configuration type")
            })
    }
}

impl<T: ConfigSchema> Default for LiveConfig<T> {
    fn default() -> Self {
        Self {
            state: Arc::new(RwLock::new(LiveConfigState {
                handle: PluginConfigHandle::new(T::default_value()),
                cached: None,
            })),
            marker: PhantomData,
        }
    }
}

impl<T: ConfigSchema> LiveConfig<T> {
    /// 校验并绑定宿主句柄，不复制其当前配置。
    pub fn bind(&self, ctx: &PluginContext) -> NuonoResult<()> {
        self.bind_handle(ctx.config_handle.clone())
    }

    /// 绑定共享句柄，便于测试或已有配置句柄的插件。
    /// 候选配置无效时保留原句柄。
    pub fn bind_handle(&self, handle: PluginConfigHandle) -> NuonoResult<()> {
        T::from_value(handle.snapshot().as_ref())?;
        let previous = {
            let mut state = self.state.write().expect("锁已中毒");
            std::mem::replace(
                &mut *state,
                LiveConfigState {
                    handle,
                    cached: None,
                },
            )
        };
        // 自定义配置可能实现 Drop；在锁外执行。
        drop(previous);
        Ok(())
    }

    /// 解码一份当前快照；解析错误返回给 handler。
    pub fn get(&self) -> NuonoResult<T> {
        let snapshot = self.state.read().expect("锁已中毒").handle.snapshot();
        T::from_value(snapshot.as_ref())
    }

    /// 在源快照变化前共享一份已解码配置。
    ///
    /// 读取与 get() 相同的宿主已发布值，无文件系统 I/O。
    /// 缓存未命中则校验并解码；未变快照复用 `Arc<T>`。
    /// 返回的快照在更新后仍有效，应视为不可变。
    /// 无效值返回错误，而不是回退到更旧的缓存值。
    ///
    /// 当 schema/默认值/解码只依赖已发布配置时使用。
    /// 会查阅变化中外部状态的自定义实现应继续使用 get()。
    pub fn snapshot(&self) -> NuonoResult<Arc<T>>
    where
        T: Send + Sync + 'static,
    {
        {
            let state = self.state.read().expect("锁已中毒");
            let source = state.handle.snapshot();
            if let Some(value) = state.cached(&source) {
                return Ok(value);
            }
        }
        // 拿到写锁后再检查：其他读者可能已填入
        // 缓存，或 bind_handle 已替换配置源。
        let mut state = self.state.write().expect("锁已中毒");
        let source = state.handle.snapshot();
        if let Some(value) = state.cached(&source) {
            return Ok(value);
        }
        let value = Arc::new(T::from_value(source.as_ref())?);
        let previous = state.cached.replace(TypedSnapshot {
            source,
            value: value.clone(),
        });
        drop(state);
        drop(previous);
        Ok(value)
    }
}

#[cfg(test)]
#[path = "../tests/unit/config/live_config.rs"]
mod tests;

#[derive(Clone, Debug)]
pub struct RuntimePluginConfiguration {
    pub values: Arc<Value>,
    pub enabled: bool,
}

/// 任务级只读插件配置作用域：通过 `Arc` 共享映射表，跨任务继承 O(1) 克隆。
#[derive(Clone, Debug, Default)]
pub struct RuntimeConfigurationScope {
    entries: Arc<std::collections::HashMap<String, RuntimePluginConfiguration>>,
    /// 当前作用域是否存在偏离宿主全局 `ServicePolicy` 的服务配置覆盖（如前缀覆盖）。
    /// 为 `false` 时，宿主前缀路由可直接走预编译 `PrefixRouteTable` 快路径。
    has_service_overrides: bool,
}

impl RuntimeConfigurationScope {
    /// 以独立映射构建作用域（默认标记可能包含服务覆盖，保守回退线性前缀解析）。
    #[must_use]
    pub fn new(entries: std::collections::HashMap<String, RuntimePluginConfiguration>) -> Self {
        let has_service_overrides = !entries.is_empty();
        Self {
            entries: Arc::new(entries),
            has_service_overrides,
        }
    }

    /// 以共享不可变配置快照构建作用域，并显式标明是否存在偏离全局服务配置的覆盖。
    #[must_use]
    pub fn from_shared(
        entries: Arc<std::collections::HashMap<String, RuntimePluginConfiguration>>,
        has_service_overrides: bool,
    ) -> Self {
        Self {
            entries,
            has_service_overrides,
        }
    }

    #[must_use]
    pub fn get(&self, plugin_id: &str) -> Option<&RuntimePluginConfiguration> {
        self.entries.get(plugin_id)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn has_service_overrides(&self) -> bool {
        self.has_service_overrides
    }

    #[must_use]
    pub fn entries(&self) -> &Arc<std::collections::HashMap<String, RuntimePluginConfiguration>> {
        &self.entries
    }
}

impl From<std::collections::HashMap<String, RuntimePluginConfiguration>>
    for RuntimeConfigurationScope
{
    fn from(entries: std::collections::HashMap<String, RuntimePluginConfiguration>) -> Self {
        Self::new(entries)
    }
}

tokio::task_local! {
    static RUNTIME_CONFIGURATIONS: std::cell::RefCell<RuntimeConfigurationScope>;
}

/// 由宿主为单次事件注入的只读插件配置作用域（并发事件之间互不共享）。
pub async fn with_runtime_configurations<F: std::future::Future>(
    values: impl Into<RuntimeConfigurationScope>,
    future: F,
) -> F::Output {
    RUNTIME_CONFIGURATIONS
        .scope(std::cell::RefCell::new(values.into()), future)
        .await
}

pub fn runtime_configuration(plugin_id: &str) -> Option<RuntimePluginConfiguration> {
    RUNTIME_CONFIGURATIONS
        .try_with(|values| values.borrow().get(plugin_id).cloned())
        .ok()
        .flatten()
}

/// 检查当前任务作用域是否包含可能偏离宿主全局 `ServicePolicy` 的服务覆盖。
#[must_use]
pub fn has_runtime_service_overrides() -> bool {
    RUNTIME_CONFIGURATIONS
        .try_with(|values| values.borrow().has_service_overrides())
        .unwrap_or(false)
}

pub(crate) fn capture_runtime_configurations() -> Option<RuntimeConfigurationScope> {
    RUNTIME_CONFIGURATIONS
        .try_with(|values| values.borrow().clone())
        .ok()
}

pub(crate) async fn inherit_runtime_configurations<F: std::future::Future>(
    values: Option<RuntimeConfigurationScope>,
    future: F,
) -> F::Output {
    match values {
        Some(values) => with_runtime_configurations(values, future).await,
        None => future.await,
    }
}

#[derive(Clone, Debug)]
pub struct PluginConfigHandle {
    value: Arc<RwLock<Arc<Value>>>,
    plugin_id: Option<Arc<str>>,
}
impl PluginConfigHandle {
    pub fn new(value: Value) -> Self {
        Self {
            value: Arc::new(RwLock::new(Arc::new(value))),
            plugin_id: None,
        }
    }
    pub fn for_plugin(plugin_id: &str, value: Value) -> Self {
        Self {
            plugin_id: Some(Arc::from(plugin_id)),
            ..Self::new(value)
        }
    }
    /// 每次处理先取得一次快照；已取得的快照不会随热更新变化。
    pub fn snapshot(&self) -> Arc<Value> {
        if let Some(plugin) = self.plugin_id.as_deref()
            && let Some(configuration) = runtime_configuration(plugin)
        {
            return configuration.values;
        }
        self.global_snapshot()
    }
    /// 宿主持久化读取始终直接访问全局配置快照，不受当前事件局部作用域覆盖的影响。
    pub fn global_snapshot(&self) -> Arc<Value> {
        self.value.read().expect("锁已中毒").clone()
    }
    pub fn publish(&self, value: Value) {
        *self.value.write().expect("锁已中毒") = Arc::new(value);
    }
}

/// 宿主在校验完按钮交互令牌后，用经过认证的原始会话配置替换合成交互事件上的临时配置。
pub fn replace_runtime_configurations(values: impl Into<RuntimeConfigurationScope>) -> bool {
    RUNTIME_CONFIGURATIONS
        .try_with(|current| *current.borrow_mut() = values.into())
        .is_ok()
}
pub(crate) fn inherit_blocking_configurations<T>(
    values: Option<RuntimeConfigurationScope>,
    job: impl FnOnce() -> T,
) -> T {
    match values {
        Some(values) => RUNTIME_CONFIGURATIONS.sync_scope(std::cell::RefCell::new(values), job),
        None => job(),
    }
}
