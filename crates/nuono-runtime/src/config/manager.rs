//! 进程内配置快照管理器与 bootstrap TOML 原子落盘实现。

use super::{NuonoConfig, default_config_path, ensure_bootstrap_config};
use crate::error::{NuonoError, Result};
use nuono_app::settings::{RuntimeSettingsService, RuntimeSettingsStore};
use serde::Serialize;
use std::path::{Path, PathBuf};

pub(super) async fn write_file_atomic(path: &Path, content: String) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| NuonoError::FileWrite {
                path: parent.to_string_lossy().to_string(),
                reason: e.to_string(),
            })?;
    }

    let tmp_path = path.with_extension("toml.tmp");

    tokio::fs::write(&tmp_path, content)
        .await
        .map_err(|e| NuonoError::FileWrite {
            path: tmp_path.to_string_lossy().to_string(),
            reason: e.to_string(),
        })?;
    set_private_file_permissions(&tmp_path).await?;

    tokio::fs::rename(&tmp_path, path)
        .await
        .map_err(|e| NuonoError::FileWrite {
            path: path.to_string_lossy().to_string(),
            reason: e.to_string(),
        })?;

    set_private_file_permissions(path).await?;
    Ok(())
}

pub(super) async fn write_toml_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let content =
        toml::to_string_pretty(value).map_err(|e| NuonoError::Serialization(e.to_string()))?;
    write_file_atomic(path, content).await
}

/// 首次启动生成 bootstrap 最小模板；只写缺失的文件，绝不改写已有用户文件。
pub(super) async fn write_bootstrap_template(path: &Path) -> Result<()> {
    ensure_bootstrap_config(path)?;
    Ok(())
}

pub(super) async fn set_private_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .await
            .map_err(|e| NuonoError::FileWrite {
                path: path.to_string_lossy().to_string(),
                reason: e.to_string(),
            })?;
    }
    // Windows 由 NTFS ACL 默认继承控制权限，无需额外收紧。
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// 进程内配置快照及其 bootstrap 文件路径。
///
/// 分层模型：[`Self::load`] 读取 `nuono.toml` + 环境变量作为初始内存快照，同时保留纯
/// TOML 基线（`startup` 字段）；`attach_database` 之后，内存快照始终是「数据库运行设
/// 置 + secret」的有效配置，普通设置的写入只进数据库（[`Self::update`] 兼容
/// 整快照 diff、[`Self::update_patch`] 是显式补丁入口），普通设置不改写 `nuono.toml`。
/// 数据库地址的专用编辑只保存文件供下次启动读取，不修改当前快照。发布
/// 新快照前都会执行完整校验；启动引导期的部分校验见 [`NuonoConfig::validate_bootstrap`]。
pub struct ConfigManager {
    // 仅在该同步锁内克隆或替换不可变的 Arc 指针，绝不在 I/O 期间持锁；
    // 数据库事务提交成功后可立即同步发布新快照，中间无需跨越 .await。
    pub(super) config: std::sync::Arc<std::sync::RwLock<std::sync::Arc<NuonoConfig>>>,
    /// 启动配置文件基线：数据库首次初始化种子与重建有效配置时的底座。
    pub(super) startup: NuonoConfig,
    pub(super) path: PathBuf,
    pub(super) runtime: tokio::sync::RwLock<Option<std::sync::Arc<RuntimeSettingsService>>>,
    /// 配置写路径互斥锁：attach、update、update_patch、update_secret 共用，
    /// 保证「数据库提交 → 内存发布」的读改写不与并发写交错。
    pub(super) writes: tokio::sync::Mutex<()>,
}

impl ConfigManager {
    /// 实际加载的启动配置路径；完整备份将其保存为部署参考。
    pub fn config_path(&self) -> &std::path::Path {
        &self.path
    }

    #[cfg(test)]
    pub(crate) fn for_test(config: NuonoConfig, path: PathBuf) -> Self {
        Self {
            config: std::sync::Arc::new(std::sync::RwLock::new(std::sync::Arc::new(
                config.clone(),
            ))),
            startup: config,
            path,
            runtime: tokio::sync::RwLock::new(None),
            writes: tokio::sync::Mutex::new(()),
        }
    }

    pub async fn load(path: Option<PathBuf>) -> Result<Self> {
        let path = path.unwrap_or_else(default_config_path);
        let boot = NuonoConfig::load_bootstrap(Some(path.clone())).await?;
        Ok(Self {
            config: std::sync::Arc::new(std::sync::RwLock::new(std::sync::Arc::new(boot.clone()))),
            startup: boot,
            path,
            runtime: tokio::sync::RwLock::new(None),
            writes: tokio::sync::Mutex::new(()),
        })
    }

    pub async fn attach_database(&self, db: crate::db::Database) -> Result<()> {
        self.attach_store(std::sync::Arc::new(db)).await
    }

    pub async fn attach_store(
        &self,
        store: std::sync::Arc<dyn RuntimeSettingsStore>,
    ) -> Result<()> {
        let _guard = self.writes.lock().await;
        let runtime = std::sync::Arc::new(RuntimeSettingsService::new(
            store,
            std::sync::Arc::new(crate::db::runtime_config::EffectiveConfigValidator(
                self.startup.clone(),
            )),
        ));
        let effective = runtime
            .initialize(crate::db::runtime_config::runtime_seed(&self.startup)?)
            .await?;
        self.publish(serde_json::from_value(effective)?).await?;
        *self.runtime.write().await = Some(runtime);
        Ok(())
    }

    /// 深拷贝当前配置。需要修改配置副本时使用；只读热路径请用 [`Self::snapshot`]。
    pub async fn get(&self) -> NuonoConfig {
        self.config
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .clone()
    }

    /// 零拷贝配置快照。每条消息的热路径应使用此方法，避免 clone 整棵配置树。
    pub async fn snapshot(&self) -> std::sync::Arc<NuonoConfig> {
        self.config
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 校验并替换内存快照，不持久化。
    ///
    /// 所有会改写运行配置的常规入口（update/update_patch/update_secret）都应在 `writes` 锁内走 `publish`。
    pub async fn replace_runtime(&self, new_config: NuonoConfig) -> Result<()> {
        let _guard = self.writes.lock().await;
        self.publish(new_config).await
    }

    /// 兼容入口：整快照更新。普通设置与 secret 按「生效快照 diff」落库。
    ///
    /// 服务端所有写入口（系统设置、AI 设置、日志等级、密钥增删）都已迁移到
    /// [`Self::update_patch`] / [`Self::update_secret`] 显式补丁；本方法仅供未挂接
    /// 数据库的嵌入/测试场景使用。
    pub async fn update(&self, new_config: NuonoConfig) -> Result<()> {
        let _guard = self.writes.lock().await;
        new_config
            .validate()
            .map_err(|errors| NuonoError::ConfigValidation(errors.join("; ")))?;
        if let Some(runtime) = self.runtime.read().await.as_ref() {
            let previous = self.get().await;
            reject_startup_field_changes(&previous, &new_config)?;
            let patch = crate::db::runtime_config_diff_patch(&previous, &new_config)?;
            let effective = serde_json::from_value(runtime.update(&patch).await?)?;
            return self.publish(effective).await;
        }
        let persisted_config = self.config_for_persistence(new_config.clone());
        write_toml_atomic(&self.path, &persisted_config).await?;
        let mut config = self
            .config
            .write()
            .unwrap_or_else(|error| error.into_inner());
        *config = std::sync::Arc::new(new_config);
        Ok(())
    }

    /// 显式补丁入口：普通设置与 secret 一次事务写入数据库，提交前用「存储值 + 补丁」的
    /// 候选配置做完整校验，失败则拒绝且数据库不变。
    ///
    /// 需要挂接数据库；启动字段（host/port/database 等）不在补丁范围内，
    /// 数据库连接用 [`Self::save_database_settings`] 保存，其余启动字段手改文件后重启。
    pub async fn update_patch(&self, patch: crate::db::RuntimeConfigPatch) -> Result<()> {
        let _guard = self.writes.lock().await;
        let runtime = self
            .runtime
            .read()
            .await
            .clone()
            .ok_or_else(|| NuonoError::ConfigLoad("配置管理器尚未挂接数据库".into()))?;
        let effective = serde_json::from_value(runtime.update(&patch).await?)?;
        self.publish(effective).await
    }

    /// 显式设置或删除单个框架 secret（`value = None` 表示删除）。
    ///
    /// 与 [`Self::update_patch`] 走同一条事务路径：候选配置在提交前于事务内完整校验，
    /// 删除会让启用中的模块失去必填密钥（如已启用的 Telegram 的 token）时拒绝请求并回滚；
    /// 提交成功后直接发布事务返回的有效配置，不再提交后重读数据库，避免「已落库但内存刷新失败」
    /// 的中间态。空串等价于删除。
    pub async fn update_secret(&self, key: &str, value: Option<&str>) -> Result<()> {
        let _guard = self.writes.lock().await;
        if !crate::db::SECRET_KEYS.contains(&key) {
            return Err(NuonoError::ConfigValidation(format!(
                "未知 secret 键: {key}"
            )));
        }
        let runtime = self
            .runtime
            .read()
            .await
            .clone()
            .ok_or_else(|| NuonoError::ConfigLoad("配置管理器尚未挂接数据库".into()))?;
        let patch = crate::db::RuntimeConfigPatch {
            settings: serde_json::json!({}),
            secrets: vec![(
                key.to_string(),
                value.filter(|v| !v.trim().is_empty()).map(str::to_string),
            )],
        };
        let effective = serde_json::from_value(runtime.update(&patch).await?)?;
        self.publish(effective).await
    }

    /// 校验并发布内存快照。调用方应已持有 `writes` 锁。
    pub(super) async fn publish(&self, new_config: NuonoConfig) -> Result<()> {
        new_config
            .validate()
            .map_err(|errors| NuonoError::ConfigValidation(errors.join("; ")))?;
        let mut config = self
            .config
            .write()
            .unwrap_or_else(|error| error.into_inner());
        *config = std::sync::Arc::new(new_config);
        Ok(())
    }

    /// 返回可安全落盘的配置副本：清空所有 secret 字段。
    ///
    /// secret 以数据库为唯一可信来源，`nuono.toml` 只在首次启动时作为种子被读取一次。
    /// 因此这里无条件清空，避免 Dashboard 保存运行配置时把内存中的 secret 写回文件。
    /// 方法对 [`NuonoConfig`] 无借用依赖，供嵌入方在序列化自己的扩展配置前复用同一份 secret 清单。
    pub fn config_for_persistence(&self, mut config: NuonoConfig) -> NuonoConfig {
        config.clear_secrets();
        config
    }
}

/// 拒绝通过运行期写路径修改启动字段。
///
/// host/port、数据库连接、构建参数和管理认证开关只由 `nuono.toml` 决定，
/// Dashboard 提交里携带这些字段时，只有与当前值完全一致才被接受（视为未改动）。
pub(super) fn reject_startup_field_changes(
    previous: &NuonoConfig,
    next: &NuonoConfig,
) -> std::result::Result<(), NuonoError> {
    if previous.log.output != next.log.output
        || previous.host != next.host
        || previous.port != next.port
        || previous.build != next.build
        || previous.database.url != next.database.url
        || previous.database.max_connections != next.database.max_connections
        || previous.security.admin_auth_enabled != next.security.admin_auth_enabled
    {
        return Err(NuonoError::ConfigValidation(
            "启动配置请修改 nuono.toml 后重启".into(),
        ));
    }
    Ok(())
}
