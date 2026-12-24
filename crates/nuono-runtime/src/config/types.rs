//! 进程级各子系统配置结构体与默认值定义（日志、安全、备份、审计、邮件、平台与构建参数）。

use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::error::{NuonoError, Result};

/// 聊天语言的系统兜底；浏览器界面语言和平台账号偏好独立管理。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalizationConfig {
    pub default_locale: nuono_app::localization::Locale,
}

/// 框架系统指令默认触发前缀。
pub const DEFAULT_CORE_COMMAND_PREFIX: &str = "nuono";
/// 系统指令前缀最大字符数。
pub const MAX_CORE_COMMAND_PREFIX_CHARS: usize = 32;
/// 单条系统指令别名最大字符数。
pub const MAX_CORE_COMMAND_ALIAS_CHARS: usize = 32;
/// 单条系统指令允许配置的最大自定义别名数量。
pub const MAX_CORE_COMMAND_ALIASES: usize = 10;

const fn default_core_command_enabled() -> bool {
    true
}

/// 单个系统核心指令的运行策略。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreCommandPolicy {
    /// 核心指令稳定标识（`help` / `status` / `clear` / `bind` / `account` / `restart` / `update_all`）。
    pub id: String,
    /// 是否启用该指令。
    #[serde(default = "default_core_command_enabled")]
    pub enabled: bool,
    /// 生效权限级别；未指定时沿用该指令默认权限，且不可低于安全下限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<crate::core_commands::CoreCommandPermission>,
    /// 无需系统前缀即可直接触发的自定义快捷别名。
    #[serde(default)]
    pub aliases: Vec<String>,
}

/// 系统卡片外观默认皮肤（深色毛玻璃）。
pub const DEFAULT_HELP_CARD_APPEARANCE: &str = "dark";
/// 系统卡片自定义背景默认模糊半径（像素）。
pub const DEFAULT_HELP_CARD_BACKGROUND_BLUR: u8 = 8;
/// 系统卡片自定义背景最大模糊半径（像素）。
pub const MAX_HELP_CARD_BACKGROUND_BLUR: u8 = 24;
const MAX_HELP_CARD_ASSET_FILENAME_CHARS: usize = 128;

fn default_help_card_appearance() -> String {
    DEFAULT_HELP_CARD_APPEARANCE.to_owned()
}

const fn default_help_card_background_blur() -> u8 {
    DEFAULT_HELP_CARD_BACKGROUND_BLUR
}

/// 系统卡片外观配置（`nuono 帮助` 与 `nuono 状态` 共用的皮肤、自定义顶图、背景图与模糊度）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HelpCardConfig {
    /// 卡片皮肤：`dark`（深色毛玻璃，默认）或 `light`（浅色磨砂）。
    #[serde(default = "default_help_card_appearance")]
    pub appearance: String,
    /// 自定义顶部横幅图片文件名（存放于 `data/assets/help-card/`，留空使用内置星环顶图）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_file: Option<String>,
    /// 自定义全局背景图片文件名（存放于 `data/assets/help-card/`，留空使用默认氛围底色）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_file: Option<String>,
    /// 自定义全局背景图模糊半径（`0..=24`，`0` 表示清晰原图不模糊）。
    #[serde(default = "default_help_card_background_blur")]
    pub background_blur: u8,
}

impl Default for HelpCardConfig {
    fn default() -> Self {
        Self {
            appearance: default_help_card_appearance(),
            banner_file: None,
            background_file: None,
            background_blur: DEFAULT_HELP_CARD_BACKGROUND_BLUR,
        }
    }
}

impl HelpCardConfig {
    /// 返回归一化后的外观配置，清理空白、非法文件名并钳制模糊度范围。
    pub fn normalized(&self) -> Self {
        let appearance = match self.appearance.trim().to_ascii_lowercase().as_str() {
            "light" => "light".to_owned(),
            _ => DEFAULT_HELP_CARD_APPEARANCE.to_owned(),
        };
        let clean_file = |value: &Option<String>| -> Option<String> {
            value
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        };
        Self {
            appearance,
            banner_file: clean_file(&self.banner_file),
            background_file: clean_file(&self.background_file),
            background_blur: self.background_blur.min(MAX_HELP_CARD_BACKGROUND_BLUR),
        }
    }

    /// 校验皮肤取值、模糊度范围及素材文件名安全性（禁止目录穿越）。
    pub fn validate(&self) -> std::result::Result<(), Vec<String>> {
        let mut errors = Vec::new();
        let appearance = self.appearance.trim().to_ascii_lowercase();
        if appearance != "dark" && appearance != "light" {
            errors.push("系统卡片皮肤仅支持 dark（深色）或 light（浅色）".to_owned());
        }
        if self.background_blur > MAX_HELP_CARD_BACKGROUND_BLUR {
            errors.push(format!(
                "背景模糊度必须在 0 ~ {MAX_HELP_CARD_BACKGROUND_BLUR} 之间"
            ));
        }
        for (label, value) in [
            ("顶图文件名", self.banner_file.as_deref()),
            ("背景图文件名", self.background_file.as_deref()),
        ] {
            if let Some(name) = value.map(str::trim).filter(|name| !name.is_empty())
                && !is_safe_help_card_filename(name)
            {
                errors.push(format!("系统卡片{label}不合法"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// 返回当前生效的皮肤名称（`dark` 或 `light`）。
    pub fn effective_appearance(&self) -> &'static str {
        if self.appearance.trim().eq_ignore_ascii_case("light") {
            "light"
        } else {
            "dark"
        }
    }
}

/// 校验帮助卡片素材文件名：只允许单段安全文件名，防止目录穿越。
pub fn is_safe_help_card_filename(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_HELP_CARD_ASSET_FILENAME_CHARS
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.chars().any(char::is_control)
}

/// 框架聊天指令的运行设置，随其他运行设置保存在数据库。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoreCommandsConfig {
    /// 系统指令统一触发前缀（默认 `nuono`），可按机器人品牌自由修改。
    pub prefix: String,
    /// 各核心指令的策略覆盖（数组在配置补丁合并时整体替换，不残留旧键）。
    pub policies: Vec<CoreCommandPolicy>,
    /// `nuono 帮助` 卡片外观配置（皮肤与自定义顶图/背景图）。
    pub help_card: HelpCardConfig,
}

impl Default for CoreCommandsConfig {
    fn default() -> Self {
        Self {
            prefix: DEFAULT_CORE_COMMAND_PREFIX.to_owned(),
            policies: Vec::new(),
            help_card: HelpCardConfig::default(),
        }
    }
}

impl CoreCommandsConfig {
    /// 返回生效的系统指令前缀（去除首尾空白，空串回退为默认值）。
    pub fn effective_prefix(&self) -> &str {
        let trimmed = self.prefix.trim();
        if trimmed.is_empty() {
            DEFAULT_CORE_COMMAND_PREFIX
        } else {
            trimmed
        }
    }

    /// 查找指定稳定标识对应的策略覆盖。
    pub fn policy_for(&self, id: &str) -> Option<&CoreCommandPolicy> {
        self.policies.iter().find(|policy| policy.id == id)
    }

    /// 归一化前缀、去重别名并按固定定义顺序整理策略项。
    pub fn normalized(&self) -> Self {
        let mut policies: Vec<CoreCommandPolicy> = self
            .policies
            .iter()
            .map(|policy| {
                let mut seen = std::collections::HashSet::new();
                let mut aliases = Vec::new();
                for alias in &policy.aliases {
                    let trimmed = alias.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let key = trimmed.to_lowercase();
                    if seen.insert(key) {
                        aliases.push(trimmed.to_owned());
                    }
                }
                CoreCommandPolicy {
                    id: policy.id.trim().to_owned(),
                    enabled: policy.enabled,
                    permission: policy.permission,
                    aliases,
                }
            })
            .collect();
        policies.sort_by_key(|policy| {
            crate::core_commands::definitions()
                .iter()
                .position(|def| def.key == policy.id)
                .unwrap_or(usize::MAX)
        });
        Self {
            prefix: self.prefix.trim().to_owned(),
            policies,
            help_card: self.help_card.normalized(),
        }
    }

    /// 校验前缀、策略标识、权限安全下限与别名唯一性。
    pub fn validate(&self) -> std::result::Result<(), Vec<String>> {
        let mut errors = Vec::new();
        let prefix = self.prefix.trim();
        if prefix.is_empty() {
            errors.push("系统指令前缀不能为空".to_string());
        } else if prefix.chars().count() > MAX_CORE_COMMAND_PREFIX_CHARS {
            errors.push(format!(
                "系统指令前缀不能超过 {MAX_CORE_COMMAND_PREFIX_CHARS} 个字符"
            ));
        } else if prefix
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            errors.push("系统指令前缀不能包含空白或控制字符".to_string());
        }

        let mut seen_ids = std::collections::HashSet::new();
        let mut seen_aliases: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for policy in &self.policies {
            let Some(def) = crate::core_commands::definition_by_key(&policy.id) else {
                errors.push(format!("未知核心指令: {}", policy.id));
                continue;
            };
            if !seen_ids.insert(policy.id.as_str()) {
                errors.push(format!("核心指令策略重复: {}", policy.id));
            }
            if let Some(permission) = policy.permission
                && permission < def.min_permission
            {
                errors.push(format!(
                    "核心指令 {} 的权限不能低于 {}",
                    def.display_name,
                    def.min_permission.as_str()
                ));
            }
            if policy.aliases.len() > MAX_CORE_COMMAND_ALIASES {
                errors.push(format!(
                    "核心指令 {} 的自定义别名不能超过 {MAX_CORE_COMMAND_ALIASES} 个",
                    def.display_name
                ));
            }
            for alias in &policy.aliases {
                let trimmed = alias.trim();
                if trimmed.is_empty() {
                    errors.push(format!("核心指令 {} 存在空白别名", def.display_name));
                    continue;
                }
                if trimmed.chars().count() > MAX_CORE_COMMAND_ALIAS_CHARS {
                    errors.push(format!(
                        "核心指令 {} 的别名「{trimmed}」不能超过 {MAX_CORE_COMMAND_ALIAS_CHARS} 个字符",
                        def.display_name
                    ));
                }
                if trimmed.chars().any(char::is_control) {
                    errors.push(format!(
                        "核心指令 {} 的别名不能包含控制字符",
                        def.display_name
                    ));
                }
                let normalized_key = trimmed.to_lowercase();
                if let Some(other) = seen_aliases.insert(normalized_key, def.display_name.into()) {
                    errors.push(format!(
                        "自定义别名「{trimmed}」同时分配给了 {other} 与 {}",
                        def.display_name
                    ));
                }
            }
        }
        if let Err(help_errors) = self.help_card.validate() {
            errors.extend(help_errors);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// 源码构建参数；只从 bootstrap 文件读取，修改后在下一次构建时生效。
pub use nuono_domain::deployment::BuildConfig;

/// 在启动源码构建前同步读取 `[build]`，不连接数据库或校验运行模块。
///
/// 缺失或空文件使用默认值，不生成或改写文件；完整 bootstrap 模板由宿主首次
/// 启动生成。未知的其他配置段不参与构建参数解析。
pub fn load_build_config(path: &Path) -> Result<BuildConfig> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BuildConfig::default());
        }
        Err(error) => {
            return Err(NuonoError::ConfigLoad(format!(
                "读取 {} 失败: {error}",
                path.display()
            )));
        }
    };
    if content.trim().is_empty() {
        return Ok(BuildConfig::default());
    }
    #[derive(Default, Deserialize)]
    struct BootstrapBuild {
        #[serde(default)]
        build: BuildConfig,
    }
    let build = toml::from_str::<BootstrapBuild>(&content)
        .map(|config| config.build)
        .map_err(|error| {
            NuonoError::ConfigLoad(format!("解析 {} 失败: {error}", path.display()))
        })?;
    build
        .validate()
        .map_err(|errors| NuonoError::ConfigValidation(errors.join("; ")))?;
    Ok(build)
}

/// 自动备份策略。
///
/// 自动备份写入 `data/db/backups/`，按服务器本地时间在设定的周期与时刻执行；
/// 数据库自动备份策略。
///
/// 按服务器本地时间的 `schedule_time`（默认 `03:00`）每 `interval_days` 天执行一次自动备份，
/// 并按最新时间保留 `keep_count` 份自动备份；手动备份与恢复前备份不受自动清理影响。
/// 属于运行期配置，可在管理后台修改并立即生效，无需重启。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 自动备份间隔天数（1 表示每天，7 表示每周，范围 1..=365）。
    #[serde(default = "default_backup_interval_days")]
    pub interval_days: u64,
    /// 服务器本地时间触发时刻，24 小时制 `HH:MM`（默认 `03:00`）。
    #[serde(default = "default_backup_schedule_time")]
    pub schedule_time: String,
    /// 最多保留的最新自动备份份数（范围 1..=100，默认 7 份）。
    #[serde(default = "default_backup_keep_count")]
    pub keep_count: u64,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_days: default_backup_interval_days(),
            schedule_time: default_backup_schedule_time(),
            keep_count: default_backup_keep_count(),
        }
    }
}

impl BackupConfig {
    /// 解析 24 小时制 `HH:MM` 时刻；格式不合法时返回 `None`。
    pub fn parse_schedule_time(&self) -> Option<(u32, u32)> {
        let trimmed = self.schedule_time.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() != 5 || bytes[2] != b':' {
            return None;
        }
        let hour = trimmed[..2].parse::<u32>().ok()?;
        let minute = trimmed[3..].parse::<u32>().ok()?;
        (hour < 24 && minute < 60).then_some((hour, minute))
    }

    pub fn validate(&self) -> std::result::Result<(), String> {
        if !(1..=365).contains(&self.interval_days) {
            return Err("自动备份周期必须在 1 到 365 天之间".into());
        }
        if self.parse_schedule_time().is_none() {
            return Err("自动备份执行时间必须为 24 小时制 HH:MM（例如 03:00）".into());
        }
        if !(1..=100).contains(&self.keep_count) {
            return Err("保留份数必须在 1 到 100 份之间".into());
        }
        Ok(())
    }
}

fn default_backup_interval_days() -> u64 {
    1
}

fn default_backup_schedule_time() -> String {
    "03:00".to_string()
}

fn default_backup_keep_count() -> u64 {
    7
}

/// 审计日志留存策略。
///
/// `retention_days` 控制命令日志与事件日志的保留天数，由 main.rs 的每日 sweep 清理；
/// 设为 0 表示不清理。审计是安全审计的关键证据，默认值刻意给得宽。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditConfig {
    #[serde(default = "default_audit_retention_days")]
    pub retention_days: u64,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            retention_days: default_audit_retention_days(),
        }
    }
}

fn default_audit_retention_days() -> u64 {
    180
}

/// 插件商店与源码更新网络来源配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginStoreConfig {
    /// 自定义目录地址；留空时自动使用官方默认目录。
    #[serde(default)]
    pub index_url: Option<String>,
    /// 可选 GitHub 镜像加速前缀（例如 `https://gh-proxy.org`），仅作用于 GitHub HTTPS 地址；留空则直连。
    #[serde(default)]
    pub github_mirror: Option<String>,
    /// 可选源码更新与插件商店专用 HTTP/HTTPS 代理地址（例如 `http://127.0.0.1:7890`），
    /// 仅注入到商店请求、Git 与 Cargo 子进程，不影响主程序与其他平台连接。
    #[serde(default)]
    pub proxy_url: Option<String>,
}

pub const OFFICIAL_PLUGIN_STORE_INDEX_URL: &str =
    "https://raw.githubusercontent.com/xinxiuzhu/nuono/catalog/extensions.json";

impl PluginStoreConfig {
    /// 返回实际生效的目录地址：未配置自定义地址时回退到官方默认目录。
    pub fn effective_index_url(&self) -> &str {
        self.index_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(OFFICIAL_PLUGIN_STORE_INDEX_URL)
    }

    /// 返回归一化后的 GitHub 镜像前缀（去掉末尾斜杠）；留空时返回 `None`。
    pub fn effective_github_mirror(&self) -> Option<&str> {
        self.github_mirror
            .as_deref()
            .map(|url| url.trim().trim_end_matches('/'))
            .filter(|url| !url.is_empty())
    }

    /// 返回实际生效的源码更新专用代理地址；留空时返回 `None`。
    pub fn effective_proxy_url(&self) -> Option<&str> {
        self.proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
    }
}

pub const DEFAULT_LOG_RETENTION_DAYS: u64 = 7;
pub const MAX_LOG_RETENTION_DAYS: u64 = 3650;
pub const MAX_LOG_TOTAL_MB: u64 = 102_400;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    pub level: String,
    pub output: Vec<String>,
    pub module: bool,
    #[serde(default = "default_true")]
    pub show_receive: bool,
    #[serde(default = "default_true")]
    pub show_send: bool,
    #[serde(
        default = "default_message_preview_chars",
        deserialize_with = "deserialize_message_preview_chars"
    )]
    pub message_preview_chars: usize,
    /// 日志文件保留天数（0 表示不按天数清理，范围 0..=3650）。
    #[serde(default = "default_log_retention_days")]
    pub retention_days: u64,
    /// 日志目录总容量上限（MiB，0 表示不限制，范围 0..=102400）。
    #[serde(default)]
    pub max_total_mb: u64,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "INFO".into(),
            output: vec!["stdout".into(), "file".into()],
            module: false,
            show_receive: true,
            show_send: true,
            message_preview_chars: default_message_preview_chars(),
            retention_days: default_log_retention_days(),
            max_total_mb: 0,
        }
    }
}

impl LogConfig {
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.retention_days > MAX_LOG_RETENTION_DAYS {
            return Err(format!(
                "log.retention_days 必须在 0..={MAX_LOG_RETENTION_DAYS} 范围内"
            ));
        }
        if self.max_total_mb > MAX_LOG_TOTAL_MB {
            return Err(format!(
                "log.max_total_mb 必须在 0..={MAX_LOG_TOTAL_MB} 范围内"
            ));
        }
        Ok(())
    }
}

fn default_log_retention_days() -> u64 {
    DEFAULT_LOG_RETENTION_DAYS
}

pub(super) fn default_true() -> bool {
    true
}

fn default_message_preview_chars() -> usize {
    400
}

fn deserialize_message_preview_chars<'de, D>(
    deserializer: D,
) -> std::result::Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    usize::deserialize(deserializer).map(|value| value.clamp(20, 4_000))
}

pub use nuono_app::settings::DatabaseConfig;

pub use nuono_app::settings::AIConfig;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    #[serde(default)]
    pub ws_token: String,
    #[serde(default = "default_rate_limit_per_minute")]
    pub rate_limit_per_minute: u32,
    /// 平台 webhook（QQ/飞书官方网关回调）的独立限流上限。
    ///
    /// 默认远高于管理面限流：官方网关的单 IP 事件量随 bot 体量增长，不能按登录面
    /// 的低默认值一刀切；但完全不限流会让未认证请求白嫖 JSON 解析做 CPU 消耗。
    /// 设为 0 表示关闭该层限流（仅建议在部署层已有 webhook 限流时使用）。
    #[serde(default = "default_webhook_rate_limit_per_minute")]
    pub webhook_rate_limit_per_minute: u32,
    #[serde(default = "default_max_failed_attempts")]
    pub max_failed_attempts: u32,
    #[serde(default = "default_ban_duration_minutes")]
    pub ban_duration_minutes: u32,
    #[serde(default = "default_admin_auth_enabled")]
    pub admin_auth_enabled: bool,
    /// 受信任的反向代理网段（CIDR 列表）。仅当直连对端 IP 命中该列表时，才会信任 X-Forwarded-For 等转发头。
    #[serde(default)]
    pub trusted_proxy_cidrs: Vec<String>,
    /// 注册验证码的 HMAC pepper。仅由 runtime_secrets 管理，不回写配置文件。
    #[serde(default)]
    pub registration_otp_pepper: String,
}

fn default_rate_limit_per_minute() -> u32 {
    600
}

fn default_webhook_rate_limit_per_minute() -> u32 {
    3000
}

fn default_max_failed_attempts() -> u32 {
    5
}

fn default_ban_duration_minutes() -> u32 {
    15
}

fn default_admin_auth_enabled() -> bool {
    true
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            ws_token: String::new(),
            rate_limit_per_minute: default_rate_limit_per_minute(),
            webhook_rate_limit_per_minute: default_webhook_rate_limit_per_minute(),
            max_failed_attempts: default_max_failed_attempts(),
            ban_duration_minutes: default_ban_duration_minutes(),
            admin_auth_enabled: default_admin_auth_enabled(),
            trusted_proxy_cidrs: Vec::new(),
            registration_otp_pepper: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TelegramConfig {
    pub enabled: bool,
    pub token: Option<String>,
    pub api_base_url: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiscordConfig {
    pub enabled: bool,
    pub token: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FeishuConfig {
    pub enabled: bool,
    pub app_id: Option<String>,
    pub app_secret: Option<String>,
    pub verification_token: Option<String>,
    /// 飞书事件订阅的 Encrypt Key。配置后 webhook 强制要求
    /// `X-Lark-Signature` 签名校验（timestamp+nonce+encrypt_key+body 的 SHA-256）。
    #[serde(default)]
    pub encrypt_key: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqOfficialConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub app_secret: Option<String>,
    #[serde(default = "default_qq_official_api_base_url")]
    pub api_base_url: String,
    #[serde(default = "default_qq_official_token_url")]
    pub token_url: String,
    #[serde(default = "default_qq_official_intents")]
    pub intents: u64,
    #[serde(default = "default_qq_official_connection_mode")]
    pub connection_mode: String,
    #[serde(default = "default_qq_official_environment")]
    pub environment: String,
}

fn default_qq_official_connection_mode() -> String {
    "websocket".to_string()
}

fn default_qq_official_environment() -> String {
    "production".to_string()
}

fn default_qq_official_api_base_url() -> String {
    "https://api.sgroup.qq.com".to_string()
}

fn default_qq_official_token_url() -> String {
    "https://bots.qq.com/app/getAppAccessToken".to_string()
}

fn default_qq_official_intents() -> u64 {
    // GROUP_AND_C2C_EVENT 和 INTERACTION_CREATE。
    (1 << 25) | (1 << 26)
}

impl Default for QqOfficialConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            app_id: None,
            app_secret: None,
            api_base_url: default_qq_official_api_base_url(),
            token_url: default_qq_official_token_url(),
            intents: default_qq_official_intents(),
            connection_mode: default_qq_official_connection_mode(),
            environment: default_qq_official_environment(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UpstreamConfig {
    pub reconnect_interval_secs: u64,
    pub heartbeat_timeout_secs: u64,
}

impl Default for UpstreamConfig {
    fn default() -> Self {
        Self {
            reconnect_interval_secs: 5,
            heartbeat_timeout_secs: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsConfig {
    #[serde(default = "default_metrics_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub token: Option<String>,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: default_metrics_enabled(),
            token: None,
        }
    }
}

fn default_metrics_enabled() -> bool {
    true
}

/// SMTP 发信与邮件注册配置。
///
/// `enabled` 为 false 时所有依赖邮件的流程（注册、找回密码、改邮箱）都会拒绝服务，
/// 而不是静默失败——否则用户会一直等一封永远不会到达的邮件。
///
/// `registration_enabled` 单独控制开放注册：关闭时只有管理员能在管理面建号，
/// 开启时任何人都可以自助注册。两个开关独立，因为关闭自助注册的部署同样需要找回密码与改邮箱等邮件功能。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub smtp_host: String,
    #[serde(default = "default_mail_smtp_port")]
    pub smtp_port: u16,
    #[serde(default)]
    pub smtp_username: String,
    #[serde(default)]
    pub smtp_password: Option<String>,
    /// 发信地址。必须是收信方能接受的地址，通常需要与 SMTP 账号同域。
    #[serde(default)]
    pub from_address: String,
    #[serde(default = "default_mail_from_name")]
    pub from_name: String,
    /// 传输加密方式：`starttls`（587 端口惯例）、`tls`（465 直连）、`none`（仅限本机测试）。
    #[serde(default = "default_mail_encryption")]
    pub encryption: String,
    /// 是否允许自助注册。false 时仅管理员可手动建号。
    #[serde(default)]
    pub registration_enabled: bool,
    #[serde(default = "default_mail_verify_token_ttl_minutes")]
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub verify_token_ttl_minutes: i64,
    #[serde(default = "default_mail_reset_token_ttl_minutes")]
    #[serde(with = "nuono_domain::scalar::i64_string")]
    pub reset_token_ttl_minutes: i64,
    #[serde(default = "default_mail_timeout_secs")]
    pub timeout_secs: u64,
}

pub(super) fn default_mail_smtp_port() -> u16 {
    587
}

pub(super) fn default_mail_from_name() -> String {
    "Nuono".to_string()
}

pub(super) fn default_mail_encryption() -> String {
    "starttls".to_string()
}

/// 验证链接与重置链接都取 10 分钟。
///
/// 这两类链接都躺在收件箱里，谁读到邮件谁就能用，所以有效期直接等于暴露窗口。
/// 10 分钟够走完「收信 → 点开」，又短到邮箱事后被翻出来也用不上。过期不是死路：
/// 两个流程都有重发入口，代价只是再收一封信。
pub(super) fn default_mail_verify_token_ttl_minutes() -> i64 {
    10
}

pub(super) fn default_mail_reset_token_ttl_minutes() -> i64 {
    10
}

pub(super) fn default_mail_timeout_secs() -> u64 {
    10
}

impl Default for MailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            smtp_host: String::new(),
            smtp_port: default_mail_smtp_port(),
            smtp_username: String::new(),
            smtp_password: None,
            from_address: String::new(),
            from_name: default_mail_from_name(),
            encryption: default_mail_encryption(),
            registration_enabled: false,
            verify_token_ttl_minutes: default_mail_verify_token_ttl_minutes(),
            reset_token_ttl_minutes: default_mail_reset_token_ttl_minutes(),
            timeout_secs: default_mail_timeout_secs(),
        }
    }
}

impl TelegramConfig {
    pub fn resolve_token(&self) -> Option<String> {
        self.token.clone()
    }
}
