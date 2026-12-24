//! Nuono 进程级配置的加载、校验与持久化。
//!
//! 框架配置分两层：`nuono.toml` 是 **bootstrap 层**，只管「连上数据库之前就固定」的启动
//! 参数（host/port、数据库连接、备份、管理员认证开关等），缺失时生成最小模板；其余
//! 运行设置以数据库 `runtime.settings.v1` 为权威来源，Dashboard 普通设置只写数据库；
//! 数据库连接专用编辑只修改启动文件，重启生效。
//!
//! secret（token、API key）存在数据库 `nuono_secrets` 并由 Dashboard 维护，永不回写
//! `nuono.toml`；TOML 中的 secret 仅作为首次启动的种子。所有层合并后必须通过
//! [`NuonoConfig::validate`]，不能把结构化 schema 的前端约束当作安全边界。

//! 插件配置另由 [`PluginConfigManager`] 管理，以数据库全局配置及个人／群差异为权威；
//! `data/<插件名>/config.toml` 仅作为显式审核导入的来源。

mod ai_web;
mod database_settings;
mod message_interactions;
mod model_catalog;
pub use ai_web::web_settings_revision;
pub use database_settings::DatabaseConnectionSettings;
pub use message_interactions::message_interactions_revision;
pub mod plugin_config;
mod plugin_files;
pub use plugin_files::{
    PluginConfigFieldError, PluginConfigHandle, PluginConfigMigrationSource, PluginConfigStatus,
};
mod manager;
pub mod schema;
mod types;
pub use manager::ConfigManager;
use manager::{write_bootstrap_template, write_toml_atomic};
pub use types::*;

use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use crate::error::{NuonoError, Result};
pub use nuono_app::image_output::ImageOutputSettings;
pub use nuono_app::message_interactions::MessageInteractionSettings;

pub use plugin_config::{PluginConfigManager, plugin_fields_to_schema};
pub use schema::{
    ConfigEntry, ConfigField, ConfigSchema, ConfigValue, StructuredConfig, StructuredConfigField,
};

/// Nuono 全局运行期配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NuonoConfig {
    pub host: String,
    pub port: u16,

    #[serde(default)]
    pub log: LogConfig,
    pub database: DatabaseConfig,
    #[serde(default)]
    pub build: BuildConfig,

    #[serde(default)]
    pub ai: AIConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub discord: DiscordConfig,
    #[serde(default)]
    pub feishu: FeishuConfig,
    #[serde(default)]
    pub qq_official: QqOfficialConfig,

    #[serde(default)]
    pub upstream: UpstreamConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub mail: MailConfig,
    #[serde(default)]
    pub backup: BackupConfig,
    #[serde(default)]
    pub audit: AuditConfig,
    #[serde(default)]
    pub plugin_store: PluginStoreConfig,
    #[serde(default)]
    pub core_commands: CoreCommandsConfig,
    #[serde(default)]
    pub localization: LocalizationConfig,
    #[serde(default)]
    pub image_output: ImageOutputSettings,
    #[serde(default)]
    pub message_interactions: MessageInteractionSettings,
}

impl Default for NuonoConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 9923,
            log: LogConfig::default(),
            database: DatabaseConfig::default(),
            build: BuildConfig::default(),
            ai: AIConfig::default(),
            security: SecurityConfig::default(),
            telegram: TelegramConfig::default(),
            discord: DiscordConfig::default(),
            feishu: FeishuConfig::default(),
            qq_official: QqOfficialConfig::default(),
            upstream: UpstreamConfig::default(),
            metrics: MetricsConfig::default(),
            mail: MailConfig::default(),
            backup: BackupConfig::default(),
            audit: AuditConfig::default(),
            plugin_store: PluginStoreConfig::default(),
            core_commands: CoreCommandsConfig::default(),
            localization: LocalizationConfig::default(),
            image_output: ImageOutputSettings::default(),
            message_interactions: MessageInteractionSettings::default(),
        }
    }
}

impl NuonoConfig {
    /// 从 `nuono.toml` 加载配置并做完整校验。
    ///
    /// 文件不存在或为空时写入默认配置。完整校验要求「启用中的模块必须已有密钥」，
    /// 因此依赖数据库 secret 的服务启动请改用 [`Self::load_bootstrap`]，这里保留原语义供测试与嵌入方使用。
    pub async fn load(path: Option<PathBuf>) -> Result<Self> {
        let config = Self::read_toml(path, false).await?;
        config
            .validate()
            .map_err(|errors| NuonoError::ConfigValidation(errors.join("; ")))?;
        Ok(config)
    }

    /// 启动引导加载：读取 TOML，仅执行 [`Self::validate_bootstrap`] 校验。
    ///
    /// 服务启动专用。此时数据库里的运行设置与 secret 还没有读回，启用中的模块可能
    /// 尚无密钥，完整校验必须推迟到 `ConfigManager::attach_database` 读取数据库之后；
    /// 若在这里就做完整校验，合法的部署（密钥只在数据库中）会被误判为配置错误。
    pub async fn load_bootstrap(path: Option<PathBuf>) -> Result<Self> {
        let config = Self::read_toml(path, true).await?;
        config
            .validate_bootstrap()
            .map_err(|errors| NuonoError::ConfigValidation(errors.join("; ")))?;
        Ok(config)
    }

    /// 读取 TOML，不做校验。
    ///
    /// 文件不存在时生成默认文件：bootstrap 模式写入只含启动参数的最小模板，
    /// 兼容模式（`bootstrap_only = false`）写入完整默认配置。已有用户文件原样解析，
    /// bootstrap 模式绝不改写；已有空文件使用默认值。
    async fn read_toml(path: Option<PathBuf>, bootstrap_only: bool) -> Result<Self> {
        let config_path = path.unwrap_or_else(default_config_path);
        let config = if config_path.exists() {
            let content = tokio::fs::read_to_string(&config_path)
                .await
                .map_err(|e| NuonoError::ConfigLoad(e.to_string()))?;
            if content.trim().is_empty() {
                let default = Self::default();
                if bootstrap_only {
                    write_bootstrap_template(&config_path).await?;
                } else {
                    write_toml_atomic(&config_path, &default).await?;
                }
                default
            } else {
                toml::from_str(&content).map_err(|e| {
                    NuonoError::ConfigLoad(format!(
                        "解析 {} 失败: {e}",
                        config_path.to_string_lossy()
                    ))
                })?
            }
        } else {
            let default = Self::default();
            if bootstrap_only {
                write_bootstrap_template(&config_path).await?;
            } else {
                write_toml_atomic(&config_path, &default).await?;
            }
            default
        };

        Ok(config)
    }

    pub async fn save(&self, path: &Path) -> Result<()> {
        self.validate()
            .map_err(|errors| NuonoError::ConfigValidation(errors.join("; ")))?;
        write_toml_atomic(path, self).await
    }

    pub fn validate(&self) -> std::result::Result<(), Vec<String>> {
        let mut errors = Vec::new();

        if let Err(error) = self.image_output.validate() {
            errors.push(error.to_string());
        }
        if let Err(error) = self.message_interactions.validate() {
            errors.push(error.to_string());
        }
        if let Err(error) = self.backup.validate() {
            errors.push(error);
        }
        if let Err(error) = self.log.validate() {
            errors.push(error);
        }

        if let Err(error) = self.ai.web.validate() {
            errors.push(error.to_string());
        }
        if let Err(error) = self.ai.vector_store.validate() {
            errors.push(error.to_string());
        }
        if let Err(error) = self.ai.output.validate() {
            errors.push(error.to_string());
        }

        if let Err(core_errors) = self.core_commands.validate() {
            errors.extend(core_errors);
        }

        if self.host.parse::<IpAddr>().is_err() {
            errors.push("host 必须是有效的 IPv4 或 IPv6 地址".to_string());
        }
        if self.port == 0 {
            errors.push("port 必须在 1..=65535 范围内".to_string());
        }
        if let Some(index_url) = self.plugin_store.index_url.as_deref() {
            match url::Url::parse(index_url) {
                Ok(url)
                    if !index_url
                        .bytes()
                        .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
                        && index_url.len() <= 2048
                        && url.scheme() == "https"
                        && url.host_str().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none() => {}
                _ => errors.push("plugin_store.index_url 必须是无凭据的 HTTPS 地址".into()),
            }
        }
        if let Some(github_mirror) = self.plugin_store.github_mirror.as_deref() {
            match url::Url::parse(github_mirror) {
                Ok(url)
                    if !github_mirror
                        .bytes()
                        .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
                        && github_mirror.len() <= 2048
                        && url.scheme() == "https"
                        && url.host_str().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none() => {}
                _ => errors.push(
                    "plugin_store.github_mirror 必须是无凭据、无查询参数的 HTTPS 镜像前缀地址"
                        .into(),
                ),
            }
        }
        if let Some(proxy_url) = self.plugin_store.proxy_url.as_deref() {
            match url::Url::parse(proxy_url) {
                Ok(url)
                    if !proxy_url
                        .bytes()
                        .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
                        && proxy_url.len() <= 2048
                        && matches!(url.scheme(), "http" | "https")
                        && url.host_str().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && matches!(url.path(), "" | "/")
                        && url.query().is_none()
                        && url.fragment().is_none() => {}
                _ => errors.push("plugin_store.proxy_url 必须是无凭据的 HTTP 或 HTTPS 代理地址（例如 http://127.0.0.1:7890）".into()),
            }
        }
        if self.database.max_connections == 0 || self.database.max_connections > 1024 {
            errors.push("database.max_connections 必须在 1..=1024 范围内".to_string());
        }
        validate_database_url(&self.database.url, &mut errors);
        if self.upstream.reconnect_interval_secs == 0 {
            errors.push("upstream.reconnect_interval_secs 必须大于 0".to_string());
        }
        if self.upstream.heartbeat_timeout_secs == 0 {
            errors.push("upstream.heartbeat_timeout_secs 必须大于 0".to_string());
        }

        let log_level = self.log.level.to_ascii_uppercase();
        if !matches!(
            log_level.as_str(),
            "TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR" | "OFF"
        ) {
            errors.push("log.level 必须是 TRACE/DEBUG/INFO/WARN/ERROR/OFF 之一".to_string());
        }
        if self.security.rate_limit_per_minute > 1_000_000 {
            errors.push("security.rate_limit_per_minute 不能超过 1000000".to_string());
        }
        if let Err(build_errors) = self.build.validate() {
            errors.extend(build_errors);
        }
        if !self.security.admin_auth_enabled
            && self
                .host
                .parse::<IpAddr>()
                .is_ok_and(|address| !address.is_loopback())
        {
            errors.push("非 loopback 监听时必须启用 security.admin_auth_enabled".to_string());
        }
        if self.security.admin_auth_enabled {
            if self.security.max_failed_attempts == 0 || self.security.max_failed_attempts > 10_000
            {
                errors.push(
                    "启用管理员认证时 security.max_failed_attempts 必须在 1..=10000 范围内"
                        .to_string(),
                );
            }
            if self.security.ban_duration_minutes == 0
                || self.security.ban_duration_minutes > 43_200
            {
                errors.push(
                    "启用管理员认证时 security.ban_duration_minutes 必须在 1..=43200 范围内"
                        .to_string(),
                );
            }
        }
        for cidr in &self.security.trusted_proxy_cidrs {
            if cidr.parse::<ipnet::IpNet>().is_err() {
                errors.push(format!(
                    "security.trusted_proxy_cidrs 包含无效 CIDR: {cidr}"
                ));
            }
        }

        if self.telegram.enabled {
            require_non_empty(
                "telegram.token",
                self.telegram.token.as_deref(),
                &mut errors,
            );
        }
        if !self.telegram.api_base_url.trim().is_empty() {
            validate_url_scheme(
                "telegram.api_base_url",
                &self.telegram.api_base_url,
                &["http", "https"],
                &mut errors,
            );
        }
        if self.discord.enabled {
            require_non_empty("discord.token", self.discord.token.as_deref(), &mut errors);
        }
        if self.feishu.enabled {
            require_non_empty("feishu.app_id", self.feishu.app_id.as_deref(), &mut errors);
            require_non_empty(
                "feishu.app_secret",
                self.feishu.app_secret.as_deref(),
                &mut errors,
            );
        }
        if self.qq_official.enabled {
            require_non_empty(
                "qq_official.app_id",
                self.qq_official.app_id.as_deref(),
                &mut errors,
            );
            require_non_empty(
                "qq_official.app_secret",
                self.qq_official.app_secret.as_deref(),
                &mut errors,
            );
        }
        validate_url_scheme(
            "qq_official.api_base_url",
            &self.qq_official.api_base_url,
            &["http", "https"],
            &mut errors,
        );
        validate_url_scheme(
            "qq_official.token_url",
            &self.qq_official.token_url,
            &["http", "https"],
            &mut errors,
        );
        if !matches!(
            self.qq_official.connection_mode.as_str(),
            "websocket" | "webhook"
        ) {
            errors.push("qq_official.connection_mode 必须是 websocket 或 webhook".to_string());
        }
        if !matches!(
            self.qq_official.environment.as_str(),
            "production" | "sandbox"
        ) {
            errors.push("qq_official.environment 必须是 production 或 sandbox".to_string());
        }

        if let Some(endpoint) = self.ai.endpoint.as_deref().filter(|v| !v.trim().is_empty()) {
            validate_url_scheme("ai.endpoint", endpoint, &["http", "https"], &mut errors);
        }
        if !(0.0..=2.0).contains(&self.ai.temperature) {
            errors.push("ai.temperature 必须在 0.0..=2.0 范围内".to_string());
        }
        if !(0.0..=1.0).contains(&self.ai.provider_health_max_failure_rate) {
            errors.push("ai.provider_health_max_failure_rate 必须在 0.0..=1.0 范围内".to_string());
        }
        if self.ai.provider_timeout_secs == 0 {
            errors.push("ai.provider_timeout_secs 必须大于 0".to_string());
        }
        if let Err(error) = self.ai.agent_memory_policy.validate() {
            errors.push(format!("ai.agent_memory_policy: {error}"));
        }
        if let Err(error) = self.ai.assistant.validate() {
            errors.push(format!("ai.assistant: {error}"));
        }

        // 加密方式与端口无论是否启用都要校验：写错了应该立刻报错，而不是等到开启发信才暴露。
        if !matches!(self.mail.encryption.as_str(), "starttls" | "tls" | "none") {
            errors.push("mail.encryption 必须是 starttls/tls/none 之一".to_string());
        }
        if self.mail.smtp_port == 0 {
            errors.push("mail.smtp_port 必须在 1..=65535 范围内".to_string());
        }
        if self.mail.verify_token_ttl_minutes < 1 || self.mail.verify_token_ttl_minutes > 43_200 {
            errors.push("mail.verify_token_ttl_minutes 必须在 1..=43200 范围内".to_string());
        }
        if self.mail.reset_token_ttl_minutes < 1 || self.mail.reset_token_ttl_minutes > 43_200 {
            errors.push("mail.reset_token_ttl_minutes 必须在 1..=43200 范围内".to_string());
        }
        if self.mail.timeout_secs == 0 || self.mail.timeout_secs > 300 {
            errors.push("mail.timeout_secs 必须在 1..=300 范围内".to_string());
        }
        if self.mail.enabled {
            require_non_empty("mail.smtp_host", Some(&self.mail.smtp_host), &mut errors);
            require_non_empty(
                "mail.smtp_username",
                Some(&self.mail.smtp_username),
                &mut errors,
            );
            require_non_empty(
                "mail.from_address",
                Some(&self.mail.from_address),
                &mut errors,
            );
            // 发信地址必须能被 SMTP 服务器接受，结构错了发信必然失败。
            if !self.mail.from_address.trim().is_empty()
                && !is_structurally_valid_email(self.mail.from_address.trim())
            {
                errors.push("mail.from_address 不是有效的邮箱地址".to_string());
            }
        }
        // 开放注册依赖发信能力：关闭发信时无法投递验证邮件，账号会永远停在 pending。
        if self.mail.registration_enabled && !self.mail.enabled {
            errors.push("mail.registration_enabled 需要同时启用 mail.enabled".to_string());
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// 启动引导校验：只检查「连上数据库之前就固定」的字段。
    ///
    /// 覆盖 host/port（bind 需要）、数据库连接（读运行设置需要）、日志级别（telemetry
    /// 初始化需要）和管理认证开关（非 loopback 监听的 fail-closed 检查）。其余字段的
    /// 值可能仍躺在数据库里，完整校验由 `ConfigManager` 在读取数据库后执行。
    pub fn validate_bootstrap(&self) -> std::result::Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.host.parse::<IpAddr>().is_err() {
            errors.push("host 必须是有效的 IPv4 或 IPv6 地址".to_string());
        }
        if self.port == 0 {
            errors.push("port 必须在 1..=65535 范围内".to_string());
        }
        validate_database_url(&self.database.url, &mut errors);
        if self.database.max_connections == 0 || self.database.max_connections > 1024 {
            errors.push("database.max_connections 必须在 1..=1024 范围内".to_string());
        }
        let log_level = self.log.level.to_ascii_uppercase();
        if !matches!(
            log_level.as_str(),
            "TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR" | "OFF"
        ) {
            errors.push("log.level 必须是 TRACE/DEBUG/INFO/WARN/ERROR/OFF 之一".to_string());
        }
        if let Err(build_errors) = self.build.validate() {
            errors.extend(build_errors);
        }
        if !self.security.admin_auth_enabled
            && self
                .host
                .parse::<IpAddr>()
                .is_ok_and(|address| !address.is_loopback())
        {
            errors.push("非 loopback 监听时必须启用 security.admin_auth_enabled".to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    pub fn telemetry_config(&self) -> crate::telemetry::LogConfig {
        let outputs: std::collections::HashSet<_> = self
            .log
            .output
            .iter()
            .map(|output| output.trim().to_ascii_lowercase())
            .collect();
        crate::telemetry::LogConfig {
            level: crate::telemetry::normalize_filter(&self.log.level),
            console_output: outputs.contains("stdout") || outputs.contains("console"),
            console_format: crate::telemetry::LogFormat::Compact,
            file_output: outputs.contains("file"),
            file_dir: PathBuf::from("logs"),
            file_format: crate::telemetry::LogFormat::Json,
            include_location: false,
            include_target: self.log.module,
            retention_days: self.log.retention_days,
            max_total_mb: self.log.max_total_mb,
        }
    }
}

fn validate_database_url(value: &str, errors: &mut Vec<String>) {
    if value.starts_with("sqlite:") || value == ":memory:" {
        if let Err(error) = nuono_storage::db::sqlite_database_path(value) {
            errors.push(format!("database.url 无效: {error}"));
        }
    } else {
        validate_url_scheme("database.url", value, &["postgres", "postgresql"], errors);
    }
}

fn validate_url_scheme(field: &str, value: &str, schemes: &[&str], errors: &mut Vec<String>) {
    match url::Url::parse(value) {
        Ok(parsed) if schemes.contains(&parsed.scheme()) => {}
        Ok(parsed) => errors.push(format!(
            "{field} 仅允许协议 {}，实际为 {}",
            schemes.join("/"),
            parsed.scheme()
        )),
        Err(e) => errors.push(format!("{field} 不是有效 URL: {e}")),
    }
}

fn require_non_empty(field: &str, value: Option<&str>, errors: &mut Vec<String>) {
    if value.is_none_or(|v| v.trim().is_empty()) {
        errors.push(format!("启用相关功能时 {field} 不能为空"));
    }
}

/// 结构性邮箱校验：只挡明显错误的输入，不保证地址真实可投递。
///
/// 真正的有效性由邮件验证流程确认（能收到链接才算有效），因此这里刻意保持宽松，
/// 不实现 RFC 5322 全集。发信地址配置与账号注册共用同一套规则，避免两处判断不一致。
pub fn is_structurally_valid_email(email: &str) -> bool {
    if email.chars().count() > 320 || email.chars().any(char::is_whitespace) {
        return false;
    }
    let mut parts = email.split('@');
    let local = parts.next().unwrap_or_default();
    let domain = parts.next().unwrap_or_default();
    if parts.next().is_some() || local.is_empty() || domain.is_empty() {
        return false;
    }
    domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

/// 主配置文件的默认位置：仓库根目录的 `nuono.toml`。
pub fn default_config_path() -> PathBuf {
    PathBuf::from("nuono.toml")
}

/// 首次启动生成的 bootstrap 最小模板。
///
/// 只包含「连接数据库之前就固定」的启动参数：其余运行设置（含日志级别、上游参数等）
/// 以数据库为权威来源，由 Dashboard 维护，避免用户在文件与后台之间产生配置冲突。
const BOOTSTRAP_TEMPLATE: &str = r#"# Nuono bootstrap 配置
#
# 这里只保留「连接数据库之前就必须确定」的启动参数，修改后需重启生效。
# 其余运行设置（日志级别、AI、平台接入、邮件、指令策略等）以数据库为权威来源，
# 请在 Dashboard 设置页维护，保存后立即生效且重启不丢失，不要写进本文件。

# 监听地址：本机用 127.0.0.1，需外部访问可改为 0.0.0.0（公网部署前请先完成管理员初始化）
host = "127.0.0.1"
# 服务监听端口（1..=65535），修改后需重启生效
port = 9923

[log]
# 日志输出通道：stdout 输出到终端，file 按天写入 logs/ 供后台查看（留存策略可在后台调整）
output = ["stdout", "file"]

[database]
# 数据库地址：默认本地 SQLite，也可填 PostgreSQL（postgres://user:pass@127.0.0.1:5432/nuono）
url = "sqlite://data/db/nuono.db?mode=rwc"
# 数据库连接池最大连接数（1..=1024），SQLite 默认 5 即可，高并发 PG 可适当调大
max_connections = 5

[build]
# 构建工具：auto 自动识别（默认，兼容 Forge 与 Cargo），也可显式固定为 cargo 或 forge
# tool = "auto"
# 数据库驱动：auto 按 database.url 仅编当前单驱动（导出发行包默认双驱动），也可固定为 sqlite / postgres / all
# database = "auto"
# 增量编译缓存，true 加速重复构建，false 省磁盘且降低内存峰值
incremental = true
# 内置 Obscura 无头浏览器引擎（依赖 V8），需 AI 本机浏览器抓取时改为 true
# obscura = false
# 后台构建超时（分钟），默认 45，填 0 表示不限时，低配机器可调大
# timeout_mins = 45
# 编译并行任务数上限，留空自动按 CPU 分配，低内存机器建议设为 1 或 2
# jobs = 2
# 优化等级：0/1 编译最快，2/3 运行更快，s/z 产物体积更小（默认 3）
# opt_level = 2
# 链接期优化：off 省内存最快，thin 折中，fat 体积最小但耗时耗内存
# lto = "off"
# 调试信息：0/none 关闭最省内存，1 仅行号，2/full 完整符号（默认 0）
# debug = 0
# 代码生成单元数：留空自动决定（增量开启默认 256，关闭默认 16），设小可增强优化并降低部分场景内存峰值
# codegen_units = 16
"#;

/// 源码启动器在构建或初始化运行时前生成缺失的 bootstrap 文件。
///
/// 只使用 `create_new` 创建文件；已有文件（包括空文件）和并发创建的文件原样保留。
/// 返回 `true` 表示本次已创建。模板与普通宿主引导共用，不连接数据库或加载运行设置。
pub fn ensure_bootstrap_config(path: &Path) -> Result<bool> {
    use std::io::Write;

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| NuonoError::FileWrite {
            path: parent.display().to_string(),
            reason: error.to_string(),
        })?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => {
            return Err(NuonoError::FileWrite {
                path: path.display().to_string(),
                reason: error.to_string(),
            });
        }
    };
    file.write_all(BOOTSTRAP_TEMPLATE.as_bytes())
        .map_err(|error| NuonoError::FileWrite {
            path: path.display().to_string(),
            reason: error.to_string(),
        })?;
    Ok(true)
}

impl NuonoConfig {
    /// 清空所有 secret 字段，返回可安全落盘的配置。
    ///
    /// secret 以数据库 `runtime_secrets` 为唯一可信来源；这份清空清单必须在
    /// [`ConfigManager::update`] 与嵌入方的落盘路径之间保持一致，任何一方漏掉
    /// 一个 secret 字段都会把内存里的明文写回 `nuono.toml`。
    pub fn clear_secrets(&mut self) {
        self.security.ws_token = String::new();
        self.security.registration_otp_pepper = String::new();
        self.telegram.token = None;
        self.discord.token = None;
        self.feishu.app_secret = None;
        self.feishu.verification_token = None;
        self.feishu.encrypt_key = None;
        self.qq_official.app_secret = None;
        self.ai.api_key = None;
        self.ai.vector_store.api_key = None;
        self.ai.web.credentials = Default::default();
        self.metrics.token = None;
        self.mail.smtp_password = None;
    }
}

#[cfg(test)]
mod tests;
