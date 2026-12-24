//! 宿主运行时与源码构建工具共用的轻量部署常量、构建配置与命名规则（不含任何文件 I/O）。

use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};

pub const DEFAULT_BUILD_INCREMENTAL: bool = true;
/// 后台构建任务默认超时时间（分钟）。
pub const DEFAULT_BUILD_TIMEOUT_MINS: u32 = 45;
/// 后台构建任务默认超时时长。
pub const DEFAULT_BUILD_TIMEOUT: Duration =
    Duration::from_secs(DEFAULT_BUILD_TIMEOUT_MINS as u64 * 60);

pub fn is_reserved_plugin_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "db" | "web" | "assets" | "cache" | "runtime" | "plugins" | "hub"
    )
}

/// 源码构建参数；仅从 `nuono.toml` 的 `[build]` 段读取，修改后在下一次构建时生效。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BuildConfig {
    /// 构建工具选择：`"auto"`（默认，自动识别 Cargo / Forge）、`"cargo"` 或 `"forge"`。
    #[serde(default, deserialize_with = "deserialize_trimmed_lowercase")]
    pub tool: Option<String>,
    /// 编译包含的数据库驱动：`"auto"`（默认，源码启动按 `database.url` 仅编当前单驱动，导出发行包默认双驱动）、
    /// `"sqlite"`、`"postgres"` 或 `"all"`（同时包含两种驱动）。
    #[serde(default, deserialize_with = "deserialize_trimmed_lowercase")]
    pub database: Option<String>,
    /// 是否开启增量编译（对应 `CARGO_INCREMENTAL`）。
    pub incremental: bool,
    /// 是否在宿主应用构建中显式链接内置 Obscura 无头浏览器引擎（依赖 v8，默认关闭）。
    /// 关闭时仅在已安装源码插件显式启用 `nuono-plugin/obscura` 时才会参与编译。
    pub obscura: bool,
    /// 后台构建任务超时时间（分钟）；未填默认 45 分钟，填 `0` 表示不限制。
    #[serde(default, alias = "timeout-mins")]
    pub timeout_mins: Option<u32>,
    /// 并行编译任务数上限（对应 `CARGO_BUILD_JOBS`，不填则交由 Cargo 自动决定）。
    pub jobs: Option<u32>,
    /// Release 优化等级（对应 `CARGO_PROFILE_RELEASE_OPT_LEVEL`，支持 `0` / `1` / `2` / `3` / `"s"` / `"z"`）。
    #[serde(
        default,
        alias = "opt-level",
        deserialize_with = "deserialize_opt_level"
    )]
    pub opt_level: Option<String>,
    /// Release 链接期优化（对应 `CARGO_PROFILE_RELEASE_LTO`，支持 `false` / `true` / `"off"` / `"thin"` / `"fat"`）。
    #[serde(default, deserialize_with = "deserialize_lto")]
    pub lto: Option<String>,
    /// Release 调试信息级别（对应 `CARGO_PROFILE_RELEASE_DEBUG`，支持 `0` / `1` / `2` / `false` / `true` / `"none"` / `"line-tables-only"` / `"limited"` / `"full"`）。
    #[serde(default, deserialize_with = "deserialize_debug")]
    pub debug: Option<String>,
    /// Release 代码生成单元数（对应 `CARGO_PROFILE_RELEASE_CODEGEN_UNITS`，必须大于 0；不填则交由 Cargo 自动决定）。
    #[serde(default, alias = "codegen-units")]
    pub codegen_units: Option<u32>,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            tool: None,
            database: None,
            incremental: DEFAULT_BUILD_INCREMENTAL,
            obscura: false,
            timeout_mins: None,
            jobs: None,
            opt_level: None,
            lto: None,
            debug: None,
            codegen_units: None,
        }
    }
}

impl BuildConfig {
    /// 计算后台构建实际生效的超时时长；`timeout_mins = 0` 时返回 `None`（不限时）。
    #[must_use]
    pub fn effective_timeout(&self) -> Option<Duration> {
        match self.timeout_mins {
            None => Some(DEFAULT_BUILD_TIMEOUT),
            Some(0) => None,
            Some(mins) => Some(Duration::from_secs(u64::from(mins) * 60)),
        }
    }

    /// 校验 `[build]` 段字段取值是否合法，返回面向用户的中文错误列表。
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if let Some(tool) = self.tool.as_deref()
            && !matches!(tool, "auto" | "cargo" | "forge")
        {
            errors.push("build.tool 必须是 \"auto\"/\"cargo\"/\"forge\" 之一".to_string());
        }
        if let Some(database) = self.database.as_deref()
            && !matches!(database, "auto" | "sqlite" | "postgres" | "all")
        {
            errors.push(
                "build.database 必须是 \"auto\"/\"sqlite\"/\"postgres\"/\"all\" 之一".to_string(),
            );
        }
        if let Some(jobs) = self.jobs
            && jobs == 0
        {
            errors.push("build.jobs 必须大于 0".to_string());
        }
        if let Some(opt_level) = self.opt_level.as_deref()
            && !matches!(opt_level, "0" | "1" | "2" | "3" | "s" | "z")
        {
            errors.push("build.opt_level 必须是 0/1/2/3/\"s\"/\"z\" 之一".to_string());
        }
        if let Some(lto) = self.lto.as_deref()
            && !matches!(lto, "off" | "thin" | "fat")
        {
            errors.push("build.lto 必须是 false/true/\"off\"/\"thin\"/\"fat\" 之一".to_string());
        }
        if let Some(debug) = self.debug.as_deref()
            && !matches!(
                debug,
                "0" | "1" | "2" | "none" | "line-tables-only" | "limited" | "full"
            )
        {
            errors.push(
                "build.debug 必须是 0/1/2/false/true/\"none\"/\"line-tables-only\"/\"limited\"/\"full\" 之一"
                    .to_string(),
            );
        }
        if let Some(codegen_units) = self.codegen_units
            && codegen_units == 0
        {
            errors.push("build.codegen_units 必须大于 0".to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

fn deserialize_trimmed_lowercase<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value
        .map(|raw| raw.trim().to_ascii_lowercase())
        .filter(|normalized| !normalized.is_empty()))
}

fn deserialize_opt_level<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptLevelVisitor;
    impl<'de> Visitor<'de> for OptLevelVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("整数 0..=3 或字符串 \"0\"/\"1\"/\"2\"/\"3\"/\"s\"/\"z\"")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            let normalized = v.trim().to_ascii_lowercase();
            Ok((!normalized.is_empty()).then_some(normalized))
        }
    }
    deserializer.deserialize_option(OptLevelVisitor)
}

fn deserialize_lto<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct LtoVisitor;
    impl<'de> Visitor<'de> for LtoVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("布尔值或字符串 \"off\"/\"thin\"/\"fat\"")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
            Ok(Some(if v { "fat" } else { "off" }.to_string()))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            let normalized = match v.trim().to_ascii_lowercase().as_str() {
                "" => return Ok(None),
                "false" => "off".to_string(),
                "true" => "fat".to_string(),
                other => other.to_string(),
            };
            Ok(Some(normalized))
        }
    }
    deserializer.deserialize_option(LtoVisitor)
}

fn deserialize_debug<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct DebugVisitor;
    impl<'de> Visitor<'de> for DebugVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(
                "整数 0..=2、布尔值或字符串 \"none\"/\"line-tables-only\"/\"limited\"/\"full\"",
            )
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
            Ok(Some(if v { "2" } else { "0" }.to_string()))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            let normalized = match v.trim().to_ascii_lowercase().as_str() {
                "" => return Ok(None),
                "false" => "0".to_string(),
                "true" => "2".to_string(),
                other => other.to_string(),
            };
            Ok(Some(normalized))
        }
    }
    deserializer.deserialize_option(DebugVisitor)
}
