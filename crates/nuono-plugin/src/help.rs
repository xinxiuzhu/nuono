//! 插件一级/二级帮助契约、「指令即帮助」自动派生、批量图标集与通用帮助卡片模板。
//!
//! Nuono 的帮助体系采用**单一真相源**设计：
//! - **一级总菜单（`nuono帮助`）**：插件在 `Plugin::describe` 中通过 [`PluginDescriptor::help`](crate::PluginDescriptor::help)
//!   声明二级入口词（如 `"帮助"`），宿主按实时生效前缀动态拼出 `ww帮助`、`yh帮助`。
//! - **二级菜单（指令即帮助）**：插件在 `CommandGroup` 注册真实业务指令时顺手标好 `.description`、`.usage`、
//!   `.icon("key")`、`.help_tag("常用")`，然后在 `MountedPlugin` 上一行挂载
//!   [`MountedPlugin::with_auto_help`](crate::MountedPlugin::with_auto_help)，即可自动按分组生成带图标、
//!   支持浅色/暗夜毛玻璃皮肤、1~5 列自适应网格、按调用者权限过滤、且带内容指纹自失效缓存的二级帮助图。
//! - **纯自定义卡片**：仍可直接通过 [`HelpCard::new`] 手工组装教程页或专题说明卡。
//!
//! # 插件接入示例
//!
//! ```rust,no_run
//! use nuono_plugin::help::{
//!     AutoHelpConfig, HelpAppearance, HelpCard, HelpIcon, HelpIconSet, HelpItem, HelpSection,
//!     HelpTheme, PluginHelp,
//! };
//! use nuono_plugin::prelude::*;
//!
//! // 1. 一级菜单入口（Plugin::describe）
//! let descriptor = PluginDescriptor::new("waves", "1.0.0", "鸣潮游戏数据助手")
//!     .display_name("鸣潮助手")
//!     .prefix(["ww"])
//!     .help(
//!         PluginHelp::new("帮助")
//!             .summary("角色面板、抽卡分析与深塔战绩")
//!             .category("游戏"),
//!     );
//! assert_eq!(descriptor.id, "waves");
//!
//! // 2. 手动组装卡片同样支持自定义皮肤、图标集与纯文本回退
//! let icons = HelpIconSet::new();
//! let card = HelpCard::new("鸣潮助手")
//!     .subtitle("发送下方指令即可查询对应数据")
//!     .badge("前缀 ww")
//!     .theme(HelpTheme::teal())
//!     .appearance(HelpAppearance::Dark)
//!     .section(
//!         HelpSection::new("角色与抽卡")
//!             .item(
//!                 HelpItem::new("ww面板 <角色>", "角色面板")
//!                     .description("生成指定角色的声骸、武器与评分图")
//!                     .tag("常用"),
//!             ),
//!     )
//!     .footer("鸣潮助手 · 由 Nuono 帮助模板生成");
//! assert!(icons.is_empty());
//! assert!(card.to_plain_text().contains("ww面板 <角色>"));
//! let _cfg = AutoHelpConfig::new("鸣潮助手").default_prefix("ww");
//! ```

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::api::button::ButtonOne;
use crate::core::command::{ActorPermission, Command, CommandHandler, PermissionLevel};
use crate::core::trigger::{MatchData, TriggerType};
use crate::image_output::ImageOutputSettings;
use crate::plugin::{Event, PluginContext};
use crate::{Bot, NuonoError, NuonoResult};

#[cfg(feature = "image")]
mod renderer;

#[cfg(feature = "image")]
pub use renderer::{
    clear_help_card_cache, default_font_book, encode_help_card_cached, render_help_card,
    render_help_card_with_fonts, send_help_card, send_help_card_with_buttons,
};

/// 单个帮助入口子指令名的最大 Unicode 字符数。
pub const MAX_HELP_ENTRY_CHARS: usize = 24;
/// 一句话简介的最大 Unicode 字符数。
pub const MAX_HELP_SUMMARY_CHARS: usize = 64;
/// 分类角标的最大 Unicode 字符数。
pub const MAX_HELP_CATEGORY_CHARS: usize = 12;
/// 单个帮助图标的原始字节大小上限（512 KiB）。
pub const MAX_HELP_ICON_BYTES: usize = 512 * 1024;
/// 顶部横幅与背景底图的原始字节大小上限（4 MiB）。
pub const MAX_HELP_BACKDROP_BYTES: usize = 4 * 1024 * 1024;
/// 单个图标集目录最多扫描载入的图标文件数。
pub const MAX_ICON_SET_FILES: usize = 256;

/// 帮助卡片中单个插件或指令的图标资源。
///
/// 支持编译期 `include_bytes!` 零拷贝嵌入、运行期字节以及目录自动扫描。
#[derive(Clone, PartialEq, Eq)]
pub struct HelpIcon {
    kind: HelpIconKind,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum HelpIconKind {
    SvgMonochrome(Cow<'static, [u8]>),
    SvgOriginal(Cow<'static, [u8]>),
    Raster(Cow<'static, [u8]>),
}

impl fmt::Debug for HelpIcon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            HelpIconKind::SvgMonochrome(bytes) => f
                .debug_struct("HelpIcon::SvgMonochrome")
                .field("bytes_len", &bytes.len())
                .finish(),
            HelpIconKind::SvgOriginal(bytes) => f
                .debug_struct("HelpIcon::SvgOriginal")
                .field("bytes_len", &bytes.len())
                .finish(),
            HelpIconKind::Raster(bytes) => f
                .debug_struct("HelpIcon::Raster")
                .field("bytes_len", &bytes.len())
                .finish(),
        }
    }
}

impl HelpIcon {
    /// 导入单色 SVG 图标（编译期 `include_bytes!` 零拷贝），渲染时自动随卡片主题色着染。
    #[must_use]
    pub const fn svg(bytes: &'static [u8]) -> Self {
        Self {
            kind: HelpIconKind::SvgMonochrome(Cow::Borrowed(bytes)),
        }
    }

    /// 导入运行期读取的单色 SVG 字节，渲染时自动随卡片主题色着染。
    #[must_use]
    pub fn svg_bytes(bytes: Vec<u8>) -> Self {
        Self {
            kind: HelpIconKind::SvgMonochrome(Cow::Owned(bytes)),
        }
    }

    /// 导入多色 SVG 图标（编译期 `include_bytes!` 零拷贝），渲染时保留原始配色。
    #[must_use]
    pub const fn svg_color(bytes: &'static [u8]) -> Self {
        Self {
            kind: HelpIconKind::SvgOriginal(Cow::Borrowed(bytes)),
        }
    }

    /// 导入运行期读取的多色 SVG 字节，渲染时保留原始配色。
    #[must_use]
    pub fn svg_color_bytes(bytes: Vec<u8>) -> Self {
        Self {
            kind: HelpIconKind::SvgOriginal(Cow::Owned(bytes)),
        }
    }

    /// 导入 PNG / JPEG / WebP 位图图标（编译期 `include_bytes!` 零拷贝），渲染时自动缩放并做圆角裁切。
    #[must_use]
    pub const fn image(bytes: &'static [u8]) -> Self {
        Self {
            kind: HelpIconKind::Raster(Cow::Borrowed(bytes)),
        }
    }

    /// 导入运行期读取的 PNG / JPEG / WebP 位图字节。
    #[must_use]
    pub fn image_bytes(bytes: Vec<u8>) -> Self {
        Self {
            kind: HelpIconKind::Raster(Cow::Owned(bytes)),
        }
    }

    /// 从磁盘文件加载图标：`.svg` 默认按单色主题着染导入，其余扩展名按位图导入。
    ///
    /// # Errors
    /// 当文件无法读取、文件为空或超过 [`MAX_HELP_ICON_BYTES`] 上限时返回错误。
    pub fn from_file(path: impl AsRef<Path>) -> NuonoResult<Self> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|err| {
            NuonoError::Validation(format!("读取帮助图标失败 ({}): {err}", path.display()))
        })?;
        let is_svg = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
        let icon = if is_svg {
            Self::svg_bytes(bytes)
        } else {
            Self::image_bytes(bytes)
        };
        icon.validate()?;
        Ok(icon)
    }

    /// 返回底层图标原始字节切片。
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        match &self.kind {
            HelpIconKind::SvgMonochrome(bytes)
            | HelpIconKind::SvgOriginal(bytes)
            | HelpIconKind::Raster(bytes) => bytes.as_ref(),
        }
    }

    #[cfg(feature = "image")]
    pub(crate) fn kind(&self) -> &HelpIconKind {
        &self.kind
    }

    fn kind_tag(&self) -> u8 {
        match self.kind {
            HelpIconKind::SvgMonochrome(_) => 1,
            HelpIconKind::SvgOriginal(_) => 2,
            HelpIconKind::Raster(_) => 3,
        }
    }

    /// 校验图标字节非空且未超出大小上限。
    ///
    /// # Errors
    /// 当图标为空或超过 [`MAX_HELP_ICON_BYTES`] 时返回校验错误。
    pub fn validate(&self) -> NuonoResult<()> {
        let len = self.bytes().len();
        if len == 0 {
            return Err(NuonoError::Validation("帮助图标数据不能为空".into()));
        }
        if len > MAX_HELP_ICON_BYTES {
            return Err(NuonoError::Validation(format!(
                "帮助图标大小不能超过 {} KiB（当前 {len} 字节）",
                MAX_HELP_ICON_BYTES / 1024
            )));
        }
        Ok(())
    }
}

/// 批量指令图标集：支持编译期零拷贝登记与目录按名自动扫描匹配。
///
/// 匹配顺序：`Command::icon` 显式键名 → `Command::display_name` → `Command::name`（均忽略首尾空白与 ASCII 大小写）。
#[derive(Clone, Default)]
pub struct HelpIconSet {
    entries: Arc<HashMap<String, HelpIcon>>,
}

impl fmt::Debug for HelpIconSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HelpIconSet")
            .field("count", &self.entries.len())
            .finish()
    }
}

impl HelpIconSet {
    /// 创建空图标集。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 扫描目录中的 `.svg` / `.png` / `.webp` / `.jpg` / `.jpeg` 文件并按文件名（不含扩展名）建立索引。
    ///
    /// 同名文件优先使用 `.svg`，超大或损坏的单个文件会被跳过并记录日志，不阻断插件启动。
    ///
    /// # Errors
    /// 当目录无法打开时返回错误。
    pub fn from_dir(dir: impl AsRef<Path>) -> NuonoResult<Self> {
        let dir = dir.as_ref();
        let read_dir = std::fs::read_dir(dir).map_err(|err| {
            NuonoError::Validation(format!("读取帮助图标目录失败 ({}): {err}", dir.display()))
        })?;
        let mut paths = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_file() {
                paths.push(path);
            }
        }
        paths.sort();

        let mut map = HashMap::new();
        for path in paths.into_iter().take(MAX_ICON_SET_FILES) {
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let ext_lower = ext.to_ascii_lowercase();
            if !matches!(ext_lower.as_str(), "svg" | "png" | "webp" | "jpg" | "jpeg") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let key = normalize_icon_key(stem);
            if key.is_empty() {
                continue;
            }
            if ext_lower != "svg" && map.contains_key(&key) {
                continue;
            }
            match HelpIcon::from_file(&path) {
                Ok(icon) => {
                    map.insert(key, icon);
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), error = %error, "跳过无效帮助图标文件");
                }
            }
        }
        Ok(Self {
            entries: Arc::new(map),
        })
    }

    /// 登记一个单色 SVG 图标（自动随卡片主题色着染）。
    #[must_use]
    pub fn svg(self, key: impl AsRef<str>, bytes: &'static [u8]) -> Self {
        self.insert(key, HelpIcon::svg(bytes))
    }

    /// 登记一个彩色 SVG 图标（保留原始配色）。
    #[must_use]
    pub fn svg_color(self, key: impl AsRef<str>, bytes: &'static [u8]) -> Self {
        self.insert(key, HelpIcon::svg_color(bytes))
    }

    /// 登记一个 PNG / JPEG / WebP 位图图标。
    #[must_use]
    pub fn image(self, key: impl AsRef<str>, bytes: &'static [u8]) -> Self {
        self.insert(key, HelpIcon::image(bytes))
    }

    /// 登记任意 [`HelpIcon`]。
    #[must_use]
    pub fn insert(mut self, key: impl AsRef<str>, icon: HelpIcon) -> Self {
        let normalized = normalize_icon_key(key.as_ref());
        if !normalized.is_empty() {
            Arc::make_mut(&mut self.entries).insert(normalized, icon);
        }
        self
    }

    /// 返回当前已登记的图标数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 图标集是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 按显式图标键查询图标。
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&HelpIcon> {
        let normalized = normalize_icon_key(key);
        self.entries.get(&normalized)
    }

    /// 按 `icon_key` → `display_name` → `name` 顺序为单条指令解析图标。
    #[must_use]
    pub fn resolve(
        &self,
        icon_key: Option<&str>,
        display_name: Option<&str>,
        name: &str,
    ) -> Option<HelpIcon> {
        if let Some(key) = icon_key
            && let Some(icon) = self.get(key)
        {
            return Some(icon.clone());
        }
        if let Some(display) = display_name
            && let Some(icon) = self.get(display)
        {
            return Some(icon.clone());
        }
        self.get(name).cloned()
    }
}

fn normalize_icon_key(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// 插件向框架一级菜单（`nuono帮助`）声明的二级帮助入口元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PluginHelp {
    /// 不含前缀的二级帮助子指令词（如 `"帮助"`、`"help"`、`"菜单"`）。
    pub entry: Option<String>,
    /// 面向普通用户的一句话功能简介；未设置时自动回退为 `PluginDescriptor::description`。
    pub summary: Option<String>,
    /// 可选短分类角标（如 `"游戏"`、`"工具"`、`"娱乐"`）。
    pub category: Option<String>,
    /// 可选插件图标，将直接渲染在 `nuono帮助` 一级菜单对应卡片上。
    pub icon: Option<HelpIcon>,
    /// 是否在面向普通用户的 `nuono帮助` 一级菜单中隐藏本插件。
    pub hidden: bool,
}

impl PluginHelp {
    /// 声明本插件的二级帮助入口子指令（不含插件前缀，如 `"帮助"`）。
    #[must_use]
    pub fn new(entry: impl Into<String>) -> Self {
        Self {
            entry: Some(entry.into()),
            summary: None,
            category: None,
            icon: None,
            hidden: false,
        }
    }

    /// 将本插件从面向普通用户的 `nuono帮助` 一级菜单中隐藏（适合纯后台或运维插件）。
    #[must_use]
    pub fn hidden() -> Self {
        Self {
            entry: None,
            summary: None,
            category: None,
            icon: None,
            hidden: true,
        }
    }

    /// 设置展示在 `nuono帮助` 一级菜单卡片上的一句话简介。
    #[must_use]
    pub fn summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    /// 设置展示在 `nuono帮助` 一级菜单卡片上的分类短角标（如 `"游戏"`、`"工具"`）。
    #[must_use]
    pub fn category(mut self, category: impl Into<String>) -> Self {
        self.category = Some(category.into());
        self
    }

    /// 设置展示在 `nuono帮助` 一级菜单卡片上的插件图标。
    #[must_use]
    pub fn icon(mut self, icon: HelpIcon) -> Self {
        self.icon = Some(icon);
        self
    }

    /// 校验帮助声明的字段长度、控制字符及图标大小。
    ///
    /// # Errors
    /// 当字段为空白、含控制字符、超长或图标无效时返回校验错误。
    pub fn validate(&self) -> NuonoResult<()> {
        if let Some(entry) = &self.entry {
            validate_short_text(entry, MAX_HELP_ENTRY_CHARS, "help.entry")?;
        }
        if let Some(summary) = &self.summary {
            validate_short_text(summary, MAX_HELP_SUMMARY_CHARS, "help.summary")?;
        }
        if let Some(category) = &self.category {
            validate_short_text(category, MAX_HELP_CATEGORY_CHARS, "help.category")?;
        }
        if let Some(icon) = &self.icon {
            icon.validate()?;
        }
        Ok(())
    }
}

/// 按插件当前生效前缀与子指令名拼接面向用户的触发词。
///
/// 例如：`("ww", "帮助")` → `"ww帮助"`，`("yh", "帮助")` → `"yh帮助"`，
/// `("ww", "help")` → `"ww help"`，`("/", "help")` → `"/help"`。
#[must_use]
pub fn format_prefixed_trigger(prefix: Option<&str>, subcommand: &str) -> String {
    let sub = subcommand.trim();
    let Some(prefix) = prefix.map(str::trim).filter(|value| !value.is_empty()) else {
        return sub.to_owned();
    };
    if sub.is_empty() {
        return prefix.to_owned();
    }
    let needs_space = prefix
        .chars()
        .last()
        .is_some_and(|ch| ch.is_ascii_alphanumeric())
        && sub
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric());
    if needs_space {
        format!("{prefix} {sub}")
    } else {
        format!("{prefix}{sub}")
    }
}

/// 帮助卡片明暗视觉皮肤。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HelpAppearance {
    /// 清爽浅色卡片（适合 `nuono帮助` 总目录与日常工具插件）。
    #[default]
    Light,
    /// 深色毛玻璃风格（适合二次元、游戏数据类插件与自定义插画底图）。
    Dark,
}

/// 帮助卡片的配色主题（RGB 三元组）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelpTheme {
    /// 主强调色（用于触发词胶囊、标题竖条、单色 SVG 图标着染）。
    pub accent: (u8, u8, u8),
    /// 辅助点缀色（用于顶部柔光装饰与分组圆点）。
    pub secondary: (u8, u8, u8),
}

impl Default for HelpTheme {
    fn default() -> Self {
        Self::nuono()
    }
}

impl HelpTheme {
    /// Nuono 默认靛蓝 + 青绿配色。
    #[must_use]
    pub const fn nuono() -> Self {
        Self {
            accent: (67, 88, 214),
            secondary: (12, 164, 157),
        }
    }

    /// 清新青绿主题。
    #[must_use]
    pub const fn teal() -> Self {
        Self {
            accent: (12, 154, 146),
            secondary: (67, 128, 214),
        }
    }

    /// 暖琥珀主题。
    #[must_use]
    pub const fn amber() -> Self {
        Self {
            accent: (205, 128, 42),
            secondary: (224, 168, 72),
        }
    }

    /// 绯红玫瑰主题。
    #[must_use]
    pub const fn rose() -> Self {
        Self {
            accent: (212, 68, 102),
            secondary: (146, 98, 212),
        }
    }

    /// 自定义主强调色与辅助色。
    #[must_use]
    pub const fn custom(accent: (u8, u8, u8), secondary: (u8, u8, u8)) -> Self {
        Self { accent, secondary }
    }
}

/// 分组网格列数布局。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HelpColumns {
    /// 单列宽卡，适合参数示例或说明较长的指令组。
    Single,
    /// 双列卡片网格，适合插件一级目录与中小规模指令菜单。
    #[default]
    Double,
    /// 3~5 列高密度网格（超出 3..=5 范围时自动钳制），适合 20~70 条指令的大型插件。
    Grid(u8),
    /// 按本分组条目数量自动选择列数：`<= 6` 双列，`7..=15` 三列，`16..=32` 四列，`> 32` 五列。
    Auto,
}

impl HelpColumns {
    /// 结合当前分组条目数量解析实际渲染列数（`1..=5`）。
    #[must_use]
    pub fn resolve(self, item_count: usize) -> u8 {
        match self {
            Self::Single => 1,
            Self::Double => 2,
            Self::Grid(cols) => cols.clamp(3, 5),
            Self::Auto => match item_count {
                0..=6 => 2,
                7..=15 => 3,
                16..=32 => 4,
                _ => 5,
            },
        }
    }
}

/// 帮助卡片中的单条指令或插件入口项。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HelpItem {
    /// 用户实际发送的触发指令（如 `"ww帮助"`、`"ww面板 <角色>"`）。
    pub trigger: String,
    /// 条目标题（如 `"鸣潮助手"`、`"角色面板"`）。
    pub title: String,
    /// 可选简短说明。
    pub description: Option<String>,
    /// 可选短角标（如 `"游戏"`、`"常用"`、`"管理"`）。
    pub tag: Option<String>,
    /// 可选条目图标（未设置时渲染主题色首字徽章）。
    pub icon: Option<HelpIcon>,
}

impl HelpItem {
    /// 构造一条帮助条目；`trigger` 为用户发送的触发词，`title` 为可读标题。
    #[must_use]
    pub fn new(trigger: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            trigger: trigger.into(),
            title: title.into(),
            description: None,
            tag: None,
            icon: None,
        }
    }

    /// 设置简短功能说明。
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        let value = description.into();
        self.description = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 设置短角标（如分类名或权限标识）。
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        let value = tag.into();
        self.tag = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 为当前指令或插件绑定自定义图标。
    #[must_use]
    pub fn icon(mut self, icon: HelpIcon) -> Self {
        self.icon = Some(icon);
        self
    }
}

/// 帮助卡片中的一个功能分组。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HelpSection {
    /// 分组标题。
    pub title: String,
    /// 可选分组副标题。
    pub subtitle: Option<String>,
    /// 网格列数布局。
    pub columns: HelpColumns,
    /// 分组内的指令或插件条目。
    pub items: Vec<HelpItem>,
}

impl HelpSection {
    /// 构造一个新的帮助分组（默认双列网格布局）。
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            subtitle: None,
            columns: HelpColumns::Double,
            items: Vec::new(),
        }
    }

    /// 设置分组副标题。
    #[must_use]
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        let value = subtitle.into();
        self.subtitle = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 设置分组列数（单列、双列、3~5 列或自适应）。
    #[must_use]
    pub fn columns(mut self, columns: HelpColumns) -> Self {
        self.columns = columns;
        self
    }

    /// 追加单个条目。
    #[must_use]
    pub fn item(mut self, item: HelpItem) -> Self {
        self.items.push(item);
        self
    }

    /// 批量追加多个条目。
    #[must_use]
    pub fn items(mut self, items: impl IntoIterator<Item = HelpItem>) -> Self {
        self.items.extend(items);
        self
    }
}

/// 从真实注册的 `Command` 列表自动派生 [`HelpCard`] 时的配置项。
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CommandHelpOptions {
    /// 当前生效的插件前缀（自动拼接到 `strip_prefix == true` 的指令前）。
    pub prefix: Option<String>,
    /// 调用者权限（低于 `Command::permission` 的指令自动隐藏）。
    pub actor: ActorPermission,
    /// 批量图标集（按 `Command::icon` → `display_name` → `name` 自动匹配）。
    pub icons: HelpIconSet,
    /// 各指令分组默认列数布局（默认 `HelpColumns::Auto`）。
    pub columns: HelpColumns,
    /// 未显式设置 `Command::group` 的指令归属的默认分组名。
    pub default_group: String,
}

impl Default for CommandHelpOptions {
    fn default() -> Self {
        Self {
            prefix: None,
            actor: ActorPermission::everyone(),
            icons: HelpIconSet::new(),
            columns: HelpColumns::Auto,
            default_group: "常用功能".to_owned(),
        }
    }
}

impl CommandHelpOptions {
    /// 构造默认派生配置。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置当前生效的插件前缀。
    #[must_use]
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        let value = prefix.into();
        self.prefix = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 设置调用者权限以过滤不可见的高权限指令。
    #[must_use]
    pub fn actor(mut self, actor: ActorPermission) -> Self {
        self.actor = actor;
        self
    }

    /// 绑定批量图标集。
    #[must_use]
    pub fn icons(mut self, icons: HelpIconSet) -> Self {
        self.icons = icons;
        self
    }

    /// 设置各分组的列数布局。
    #[must_use]
    pub fn columns(mut self, columns: HelpColumns) -> Self {
        self.columns = columns;
        self
    }

    /// 设置未分组指令的默认组名。
    #[must_use]
    pub fn default_group(mut self, group: impl Into<String>) -> Self {
        let value = group.into();
        if !value.trim().is_empty() {
            self.default_group = value;
        }
        self
    }
}

/// 可直接渲染为图片卡或纯文本回退的通用帮助菜单模型。
///
/// 框架 `nuono帮助` 一级菜单与插件自身的 `ww帮助`、`yh帮助`、`今日帮助` 二级菜单共用同一套模板。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HelpCard {
    /// 顶部主标题。
    pub title: String,
    /// 可选副标题或引导说明。
    pub subtitle: Option<String>,
    /// 右上角高亮胶囊（如版本号或当前生效前缀）。
    pub badge: Option<String>,
    /// 卡片配色主题。
    pub theme: HelpTheme,
    /// 明暗视觉皮肤（浅色 / 深色毛玻璃）。
    pub appearance: HelpAppearance,
    /// 可选顶部横幅插画字节（PNG/JPEG/WebP，渲染时自动叠加渐变遮罩保证文字可读）。
    pub banner: Option<Cow<'static, [u8]>>,
    /// 可选全局背景底图字节（PNG/JPEG/WebP，渲染时自动柔化模糊并叠加可读性遮罩）。
    pub background: Option<Cow<'static, [u8]>>,
    /// 功能分组列表。
    pub sections: Vec<HelpSection>,
    /// 底部补充说明列表。
    pub notes: Vec<String>,
    /// 居中页脚文案。
    pub footer: Option<String>,
}

impl fmt::Debug for HelpCard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HelpCard")
            .field("title", &self.title)
            .field("subtitle", &self.subtitle)
            .field("badge", &self.badge)
            .field("theme", &self.theme)
            .field("appearance", &self.appearance)
            .field("banner_len", &self.banner.as_ref().map(|b| b.len()))
            .field("background_len", &self.background.as_ref().map(|b| b.len()))
            .field("section_count", &self.sections.len())
            .field("note_count", &self.notes.len())
            .field("footer", &self.footer)
            .finish()
    }
}

impl HelpCard {
    /// 构造一张新的帮助卡片。
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            subtitle: None,
            badge: None,
            theme: HelpTheme::default(),
            appearance: HelpAppearance::Light,
            banner: None,
            background: None,
            sections: Vec::new(),
            notes: Vec::new(),
            footer: None,
        }
    }

    /// **指令即帮助**：直接从真实注册的 [`Command`] 列表自动派生帮助卡片。
    ///
    /// - 保留分组注册顺序；
    /// - 自动跳过已禁用、标记 `.hide_from_help()` 或调用者无权限执行的指令；
    /// - 自动用 `options.prefix` 拼接触发词，并从 `options.icons` 按名自动匹配每条指令图标。
    #[must_use]
    pub fn from_commands(
        title: impl Into<String>,
        commands: &[Command],
        options: &CommandHelpOptions,
    ) -> Self {
        let mut group_order: Vec<String> = Vec::new();
        let mut grouped: HashMap<String, Vec<HelpItem>> = HashMap::new();
        let prefix = options.prefix.as_deref();

        for cmd in commands {
            if !cmd.enabled || cmd.hidden_in_help || !options.actor.has_permission(cmd.permission) {
                continue;
            }
            let group_name = cmd
                .group
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(&options.default_group)
                .to_owned();
            if !grouped.contains_key(&group_name) {
                group_order.push(group_name.clone());
            }

            let raw_trigger = if !cmd.usage.trim().is_empty() {
                cmd.usage.trim()
            } else {
                cmd.name.trim()
            };
            let trigger = if cmd.strip_prefix {
                prepend_prefix_if_missing(prefix, raw_trigger)
            } else {
                raw_trigger.to_owned()
            };
            let item_title = cmd
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| cmd.name.trim())
                .to_owned();

            let mut item = HelpItem::new(trigger, item_title);
            if !cmd.description.trim().is_empty() {
                item = item.description(cmd.description.trim());
            }
            if let Some(tag) = cmd
                .help_tag
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                item = item.tag(tag);
            } else if let Some(perm_tag) = command_permission_tag(cmd.permission) {
                item = item.tag(perm_tag);
            }
            if let Some(icon) =
                options
                    .icons
                    .resolve(cmd.icon.as_deref(), cmd.display_name.as_deref(), &cmd.name)
            {
                item = item.icon(icon);
            }

            grouped.entry(group_name).or_default().push(item);
        }

        let mut card = Self::new(title);
        if let Some(prefix) = prefix.map(str::trim).filter(|value| !value.is_empty()) {
            card = card.badge(format!("前缀 {prefix}"));
        }
        for group_name in group_order {
            if let Some(items) = grouped.remove(&group_name) {
                if items.is_empty() {
                    continue;
                }
                card = card.section(
                    HelpSection::new(group_name)
                        .columns(options.columns)
                        .items(items),
                );
            }
        }
        card
    }

    /// 设置标题下方副标题。
    #[must_use]
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        let value = subtitle.into();
        self.subtitle = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 设置右上角高亮徽章（如 `"v1.0.0"` 或 `"前缀 ww"`）。
    #[must_use]
    pub fn badge(mut self, badge: impl Into<String>) -> Self {
        let value = badge.into();
        self.badge = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 直接指定主强调色 RGB。
    #[must_use]
    pub fn accent(mut self, r: u8, g: u8, b: u8) -> Self {
        self.theme.accent = (r, g, b);
        self
    }

    /// 指定完整配色主题。
    #[must_use]
    pub fn theme(mut self, theme: HelpTheme) -> Self {
        self.theme = theme;
        self
    }

    /// 设置明暗皮肤（浅色 / 暗夜毛玻璃）。
    #[must_use]
    pub fn appearance(mut self, appearance: HelpAppearance) -> Self {
        self.appearance = appearance;
        self
    }

    /// 设置编译期嵌入的顶部横幅插画（PNG / JPEG / WebP）。
    #[must_use]
    pub fn banner(mut self, bytes: &'static [u8]) -> Self {
        if !bytes.is_empty() && bytes.len() <= MAX_HELP_BACKDROP_BYTES {
            self.banner = Some(Cow::Borrowed(bytes));
        }
        self
    }

    /// 设置运行期读取的顶部横幅插画字节。
    #[must_use]
    pub fn banner_bytes(mut self, bytes: Vec<u8>) -> Self {
        if !bytes.is_empty() && bytes.len() <= MAX_HELP_BACKDROP_BYTES {
            self.banner = Some(Cow::Owned(bytes));
        }
        self
    }

    /// 设置编译期嵌入的全局背景底图（PNG / JPEG / WebP，渲染时自动模糊柔化）。
    #[must_use]
    pub fn background(mut self, bytes: &'static [u8]) -> Self {
        if !bytes.is_empty() && bytes.len() <= MAX_HELP_BACKDROP_BYTES {
            self.background = Some(Cow::Borrowed(bytes));
        }
        self
    }

    /// 设置运行期读取的全局背景底图字节。
    #[must_use]
    pub fn background_bytes(mut self, bytes: Vec<u8>) -> Self {
        if !bytes.is_empty() && bytes.len() <= MAX_HELP_BACKDROP_BYTES {
            self.background = Some(Cow::Owned(bytes));
        }
        self
    }

    /// 追加一个功能分组（空分组会在展示时自动跳过）。
    #[must_use]
    pub fn section(mut self, section: HelpSection) -> Self {
        self.sections.push(section);
        self
    }

    /// 追加一条底部提示说明。
    #[must_use]
    pub fn note(mut self, note: impl Into<String>) -> Self {
        let value = note.into();
        if !value.trim().is_empty() {
            self.notes.push(value);
        }
        self
    }

    /// 设置居中页脚文本。
    #[must_use]
    pub fn footer(mut self, footer: impl Into<String>) -> Self {
        let value = footer.into();
        self.footer = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 计算当前卡片全部内容与图片编码策略的 SHA-256 指纹，供渲染缓存自动精准失效。
    #[must_use]
    pub fn content_fingerprint(&self, settings: &ImageOutputSettings) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hash_str(&mut hasher, &self.title);
        hash_opt_str(&mut hasher, self.subtitle.as_deref());
        hash_opt_str(&mut hasher, self.badge.as_deref());
        let format_tag = format!("{:?}", settings.format);
        hasher.update([
            self.theme.accent.0,
            self.theme.accent.1,
            self.theme.accent.2,
            self.theme.secondary.0,
            self.theme.secondary.1,
            self.theme.secondary.2,
            match self.appearance {
                HelpAppearance::Light => 0,
                HelpAppearance::Dark => 1,
            },
            settings.jpeg_quality,
        ]);
        hash_str(&mut hasher, &format_tag);
        hash_opt_bytes(&mut hasher, self.banner.as_deref());
        hash_opt_bytes(&mut hasher, self.background.as_deref());
        hasher.update((self.sections.len() as u64).to_le_bytes());
        for section in &self.sections {
            hash_str(&mut hasher, &section.title);
            hash_opt_str(&mut hasher, section.subtitle.as_deref());
            let col_tag = match section.columns {
                HelpColumns::Single => 1,
                HelpColumns::Double => 2,
                HelpColumns::Grid(n) => n.clamp(3, 5),
                HelpColumns::Auto => 0,
            };
            hasher.update([col_tag]);
            hasher.update((section.items.len() as u64).to_le_bytes());
            for item in &section.items {
                hash_str(&mut hasher, &item.trigger);
                hash_str(&mut hasher, &item.title);
                hash_opt_str(&mut hasher, item.description.as_deref());
                hash_opt_str(&mut hasher, item.tag.as_deref());
                if let Some(icon) = &item.icon {
                    hasher.update([icon.kind_tag()]);
                    hash_bytes(&mut hasher, icon.bytes());
                } else {
                    hasher.update([0]);
                }
            }
        }
        hasher.update((self.notes.len() as u64).to_le_bytes());
        for note in &self.notes {
            hash_str(&mut hasher, note);
        }
        hash_opt_str(&mut hasher, self.footer.as_deref());
        hasher.finalize().into()
    }

    /// 生成排版整洁的纯文本版本，供不支持发图的平台或发图失败时自动回退。
    #[must_use]
    pub fn to_plain_text(&self) -> String {
        let mut lines = Vec::new();
        let header = match self
            .badge
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(badge) => format!("{} ({badge})", self.title.trim()),
            None => self.title.trim().to_owned(),
        };
        lines.push(header);
        if let Some(subtitle) = self
            .subtitle
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            lines.push(subtitle.to_owned());
        }

        for section in &self.sections {
            if section.items.is_empty() {
                continue;
            }
            lines.push(String::new());
            let heading = match section
                .subtitle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(sub) => format!("【{}】{sub}", section.title.trim()),
                None => format!("【{}】", section.title.trim()),
            };
            lines.push(heading);
            for item in &section.items {
                let tag = item
                    .tag
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|value| format!("[{value}] "))
                    .unwrap_or_default();
                let trigger = item.trigger.trim();
                let title = item.title.trim();
                let desc = item
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let line = match (trigger.is_empty(), desc) {
                    (false, Some(desc)) if title != trigger => {
                        format!("· {tag}{title}：{trigger} — {desc}")
                    }
                    (false, Some(desc)) => format!("· {tag}{trigger} — {desc}"),
                    (false, None) if title != trigger => format!("· {tag}{title}：{trigger}"),
                    (false, None) => format!("· {tag}{trigger}"),
                    (true, Some(desc)) => format!("· {tag}{title} — {desc}"),
                    (true, None) => format!("· {tag}{title}"),
                };
                lines.push(line);
            }
        }

        if !self.notes.is_empty() {
            lines.push(String::new());
            for note in &self.notes {
                lines.push(format!("提示：{}", note.trim()));
            }
        }
        lines.join("\n")
    }
}

type DynamicNoteFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;
type DynamicButtonsFn = Arc<dyn Fn(&str) -> Vec<ButtonOne> + Send + Sync>;

/// 搭配 [`MountedPlugin::with_auto_help`](crate::MountedPlugin::with_auto_help) 使用的自动二级帮助配置。
///
/// 只需在 `mount` 末尾挂载一次，即可自动从当前插件已注册的所有 `CommandGroup` 派生二级帮助图，
/// 支持实时前缀、调用者权限过滤、自定义皮肤、批量图标集、动态提示与快捷按钮。
#[derive(Clone)]
#[non_exhaustive]
pub struct AutoHelpConfig {
    pub title: String,
    pub trigger: String,
    pub aliases: Vec<String>,
    pub group: String,
    pub description: String,
    pub default_prefix: Option<String>,
    pub subtitle: Option<String>,
    pub badge: Option<String>,
    pub theme: HelpTheme,
    pub appearance: HelpAppearance,
    pub columns: HelpColumns,
    pub icons: HelpIconSet,
    pub banner: Option<Cow<'static, [u8]>>,
    pub background: Option<Cow<'static, [u8]>>,
    pub extra_sections: Vec<HelpSection>,
    pub notes: Vec<String>,
    pub dynamic_notes: Vec<DynamicNoteFn>,
    pub buttons: Option<DynamicButtonsFn>,
    pub footer: Option<String>,
}

impl fmt::Debug for AutoHelpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AutoHelpConfig")
            .field("title", &self.title)
            .field("trigger", &self.trigger)
            .field("aliases", &self.aliases)
            .field("default_prefix", &self.default_prefix)
            .field("appearance", &self.appearance)
            .field("columns", &self.columns)
            .field("icons", &self.icons)
            .finish_non_exhaustive()
    }
}

impl AutoHelpConfig {
    /// 构造默认自动二级帮助配置（默认触发词 `"帮助"`，别名 `"help"`）。
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        let title = title.into();
        Self {
            description: format!("查看 {title} 全部功能帮助"),
            title,
            trigger: "帮助".to_owned(),
            aliases: vec!["help".to_owned()],
            group: "帮助".to_owned(),
            default_prefix: None,
            subtitle: None,
            badge: None,
            theme: HelpTheme::default(),
            appearance: HelpAppearance::Light,
            columns: HelpColumns::Auto,
            icons: HelpIconSet::new(),
            banner: None,
            background: None,
            extra_sections: Vec::new(),
            notes: Vec::new(),
            dynamic_notes: Vec::new(),
            buttons: None,
            footer: None,
        }
    }

    /// 设置二级帮助主触发词（不含前缀，默认 `"帮助"`）。
    #[must_use]
    pub fn trigger(mut self, trigger: impl Into<String>) -> Self {
        let value = trigger.into();
        if !value.trim().is_empty() {
            self.trigger = value;
        }
        self
    }

    /// 替换触发词别名列表（默认 `["help"]`）。
    #[must_use]
    pub fn aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases = aliases.into_iter().map(Into::into).collect();
        self
    }

    /// 设置该帮助指令在后台指令中心的分组名（默认 `"帮助"`）。
    #[must_use]
    pub fn group(mut self, group: impl Into<String>) -> Self {
        let value = group.into();
        if !value.trim().is_empty() {
            self.group = value;
        }
        self
    }

    /// 设置默认回退前缀（仅在调用事件无显式前缀时使用；运行时始终优先使用 `event.command_prefix()`）。
    #[must_use]
    pub fn default_prefix(mut self, prefix: impl Into<String>) -> Self {
        let value = prefix.into();
        self.default_prefix = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 设置帮助卡副标题。
    #[must_use]
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        let value = subtitle.into();
        self.subtitle = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 显式覆写右上角徽章（默认自动显示当前生效前缀）。
    #[must_use]
    pub fn badge(mut self, badge: impl Into<String>) -> Self {
        let value = badge.into();
        self.badge = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 设置卡片配色主题。
    #[must_use]
    pub fn theme(mut self, theme: HelpTheme) -> Self {
        self.theme = theme;
        self
    }

    /// 设置明暗皮肤。
    #[must_use]
    pub fn appearance(mut self, appearance: HelpAppearance) -> Self {
        self.appearance = appearance;
        self
    }

    /// 设置分组网格列数（默认 `HelpColumns::Auto`）。
    #[must_use]
    pub fn columns(mut self, columns: HelpColumns) -> Self {
        self.columns = columns;
        self
    }

    /// 绑定批量图标集。
    #[must_use]
    pub fn icons(mut self, icons: HelpIconSet) -> Self {
        self.icons = icons;
        self
    }

    /// 设置顶部横幅插画。
    #[must_use]
    pub fn banner(mut self, bytes: &'static [u8]) -> Self {
        if !bytes.is_empty() && bytes.len() <= MAX_HELP_BACKDROP_BYTES {
            self.banner = Some(Cow::Borrowed(bytes));
        }
        self
    }

    /// 设置全局背景底图。
    #[must_use]
    pub fn background(mut self, bytes: &'static [u8]) -> Self {
        if !bytes.is_empty() && bytes.len() <= MAX_HELP_BACKDROP_BYTES {
            self.background = Some(Cow::Borrowed(bytes));
        }
        self
    }

    /// 追加不对应常规指令的补充功能分组（例如免前缀快捷触发表情说明）。
    #[must_use]
    pub fn extra_section(mut self, section: HelpSection) -> Self {
        self.extra_sections.push(section);
        self
    }

    /// 追加静态底部提示说明。
    #[must_use]
    pub fn note(mut self, note: impl Into<String>) -> Self {
        let value = note.into();
        if !value.trim().is_empty() {
            self.notes.push(value);
        }
        self
    }

    /// 追加按当前运行配置动态生成的底部提示说明（例如展示当前每日次数上限）。
    #[must_use]
    pub fn dynamic_note<F>(mut self, provider: F) -> Self
    where
        F: Fn() -> Option<String> + Send + Sync + 'static,
    {
        self.dynamic_notes.push(Arc::new(provider));
        self
    }

    /// 设置发送帮助卡时一并附带的跨平台快捷按钮生成闭包（参数为当前生效前缀）。
    #[must_use]
    pub fn buttons<F>(mut self, provider: F) -> Self
    where
        F: Fn(&str) -> Vec<ButtonOne> + Send + Sync + 'static,
    {
        self.buttons = Some(Arc::new(provider));
        self
    }

    /// 设置居中页脚文案。
    #[must_use]
    pub fn footer(mut self, footer: impl Into<String>) -> Self {
        let value = footer.into();
        self.footer = (!value.trim().is_empty()).then_some(value);
        self
    }

    /// 按当前前缀、调用者权限与命令快照构造完整 [`HelpCard`]。
    #[must_use]
    pub fn build_card(
        &self,
        commands: &[Command],
        prefix: Option<&str>,
        actor: ActorPermission,
    ) -> HelpCard {
        let effective_prefix = prefix
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or(self.default_prefix.as_deref());
        let mut options = CommandHelpOptions::new()
            .actor(actor)
            .icons(self.icons.clone())
            .columns(self.columns);
        if let Some(p) = effective_prefix {
            options = options.prefix(p);
        }

        let mut card = HelpCard::from_commands(&self.title, commands, &options)
            .theme(self.theme)
            .appearance(self.appearance);
        if let Some(subtitle) = &self.subtitle {
            card = card.subtitle(subtitle.clone());
        }
        if let Some(badge) = &self.badge {
            card = card.badge(badge.clone());
        }
        if let Some(banner) = &self.banner {
            card.banner = Some(banner.clone());
        }
        if let Some(background) = &self.background {
            card.background = Some(background.clone());
        }
        for section in &self.extra_sections {
            card = card.section(section.clone());
        }
        for note in &self.notes {
            card = card.note(note.clone());
        }
        for provider in &self.dynamic_notes {
            if let Some(note) = provider() {
                card = card.note(note);
            }
        }
        if let Some(footer) = &self.footer {
            card = card.footer(footer.clone());
        }
        card
    }
}

struct AutoHelpHandler {
    ctx: PluginContext,
    commands: Arc<[Command]>,
    config: AutoHelpConfig,
}

#[async_trait]
impl CommandHandler for AutoHelpHandler {
    async fn handle(&self, bot: &Bot, event: &Event<'_>, _data: MatchData) -> anyhow::Result<()> {
        let actor = self.ctx.permission_manager().evaluate(event.raw()).await;
        let live_prefix = event.command_prefix().trim();
        let prefix = if !live_prefix.is_empty() {
            Some(live_prefix)
        } else {
            self.config.default_prefix.as_deref()
        };
        let card = self.config.build_card(&self.commands, prefix, actor);
        let buttons = self
            .config
            .buttons
            .as_ref()
            .map(|provider| provider(prefix.unwrap_or("")))
            .unwrap_or_default();

        #[cfg(feature = "image")]
        {
            if buttons.is_empty() {
                send_help_card(bot, &self.ctx, card).await?;
            } else {
                send_help_card_with_buttons(bot, &self.ctx, card, buttons).await?;
            }
        }
        #[cfg(not(feature = "image"))]
        {
            let text = card.to_plain_text();
            if buttons.is_empty() {
                bot.send(text).await?;
            } else if bot.send_options(text.clone(), buttons).await.is_err() {
                bot.send(text).await?;
            }
        }
        Ok(())
    }
}

pub(crate) fn build_auto_help_command(
    ctx: PluginContext,
    existing_commands: Vec<Command>,
    config: AutoHelpConfig,
) -> Command {
    let trigger = config.trigger.clone();
    let aliases = config.aliases.clone();
    let group = config.group.clone();
    let description = config.description.clone();
    let usage = format_prefixed_trigger(config.default_prefix.as_deref(), &trigger);
    let handler = Arc::new(AutoHelpHandler {
        ctx,
        commands: Arc::from(existing_commands),
        config,
    });
    Command::new(trigger, handler)
        .aliases(aliases)
        .group(group)
        .match_type(TriggerType::FullMatch)
        .description(description)
        .usage(usage)
        .hide_from_help()
}

fn prepend_prefix_if_missing(primary_prefix: Option<&str>, usage: &str) -> String {
    let usage = usage.trim();
    let Some(prefix) = primary_prefix
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return usage.to_owned();
    };
    if usage
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    {
        return usage.to_owned();
    }
    format_prefixed_trigger(Some(prefix), usage)
}

fn command_permission_tag(level: PermissionLevel) -> Option<&'static str> {
    match level {
        PermissionLevel::Everyone => None,
        PermissionLevel::GroupAdmin => Some("群管理"),
        PermissionLevel::GroupOwner => Some("群主"),
        PermissionLevel::BotAdmin | PermissionLevel::BotOwner => Some("管理员"),
    }
}

fn hash_str(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

fn hash_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update([1]);
            hash_str(hasher, text);
        }
        None => hasher.update([0]),
    }
}

fn hash_bytes(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
}

fn hash_opt_bytes(hasher: &mut Sha256, value: Option<&[u8]>) {
    match value {
        Some(bytes) => {
            hasher.update([1]);
            hash_bytes(hasher, bytes);
        }
        None => hasher.update([0]),
    }
}

fn validate_short_text(value: &str, limit: usize, field: &str) -> NuonoResult<()> {
    if !(value.len() <= limit * 4
        && !value.trim().is_empty()
        && value.chars().count() <= limit
        && !value.chars().any(char::is_control))
    {
        return Err(NuonoError::Validation(format!(
            "帮助声明字段 {field} 不能为空、不能包含控制字符且不得超过 {limit} 个字符"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyHandler;

    #[async_trait]
    impl CommandHandler for DummyHandler {
        async fn handle(&self, _: &Bot, _: &Event<'_>, _: MatchData) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn format_prefixed_trigger_joins_cjk_directly_and_separates_ascii_words() {
        assert_eq!(format_prefixed_trigger(Some("ww"), "帮助"), "ww帮助");
        assert_eq!(format_prefixed_trigger(Some("yh"), "帮助"), "yh帮助");
        assert_eq!(format_prefixed_trigger(Some("今日"), "帮助"), "今日帮助");
        assert_eq!(format_prefixed_trigger(Some("ww"), "help"), "ww help");
        assert_eq!(format_prefixed_trigger(Some("/"), "help"), "/help");
        assert_eq!(format_prefixed_trigger(None, "帮助"), "帮助");
        assert_eq!(format_prefixed_trigger(Some("  "), "帮助"), "帮助");
    }

    #[test]
    fn plugin_help_validates_lengths_control_chars_and_icons() {
        let valid = PluginHelp::new("帮助")
            .summary("角色面板与抽卡分析")
            .category("游戏")
            .icon(HelpIcon::svg(
                b"<svg viewBox='0 0 24 24'><circle cx='12' cy='12' r='8'/></svg>",
            ));
        assert!(valid.validate().is_ok());
        assert!(PluginHelp::hidden().validate().is_ok());

        assert!(PluginHelp::new("  ").validate().is_err());
        assert!(PluginHelp::new("帮\n助").validate().is_err());
        assert!(
            PluginHelp::new("x".repeat(MAX_HELP_ENTRY_CHARS + 1))
                .validate()
                .is_err()
        );
        assert!(
            PluginHelp::new("帮助")
                .summary("字".repeat(MAX_HELP_SUMMARY_CHARS + 1))
                .validate()
                .is_err()
        );
        assert!(
            PluginHelp::new("帮助")
                .category("类".repeat(MAX_HELP_CATEGORY_CHARS + 1))
                .validate()
                .is_err()
        );
        assert!(
            PluginHelp::new("帮助")
                .icon(HelpIcon::svg(b""))
                .validate()
                .is_err()
        );
        assert!(
            PluginHelp::new("帮助")
                .icon(HelpIcon::image_bytes(vec![0u8; MAX_HELP_ICON_BYTES + 1]))
                .validate()
                .is_err()
        );
    }

    #[test]
    fn from_commands_groups_filters_permissions_resolves_icons_and_rewrites_prefix() {
        let h = Arc::new(DummyHandler);
        let commands = vec![
            Command::new("面板", h.clone())
                .group("角色查询")
                .display_name("角色面板")
                .usage("面板 <角色>")
                .description("查询声骸评分")
                .icon("panel")
                .help_tag("常用"),
            Command::new("重载资源", h.clone())
                .group("运维")
                .description("仅管理员可用")
                .permission(PermissionLevel::BotAdmin),
            Command::new("隐藏调试", h)
                .group("角色查询")
                .hide_from_help(),
        ];

        let icons = HelpIconSet::new().svg(
            "panel",
            b"<svg viewBox='0 0 24 24'><circle cx='12' cy='12' r='8'/></svg>",
        );
        let member_card = HelpCard::from_commands(
            "鸣潮助手",
            &commands,
            &CommandHelpOptions::new()
                .prefix("mc")
                .actor(ActorPermission::everyone())
                .icons(icons.clone()),
        );
        assert_eq!(member_card.sections.len(), 1);
        assert_eq!(member_card.sections[0].title, "角色查询");
        assert_eq!(member_card.sections[0].items.len(), 1);
        let item = &member_card.sections[0].items[0];
        assert_eq!(item.trigger, "mc面板 <角色>");
        assert_eq!(item.tag.as_deref(), Some("常用"));
        assert!(item.icon.is_some());

        let admin_card = HelpCard::from_commands(
            "鸣潮助手",
            &commands,
            &CommandHelpOptions::new()
                .prefix("mc")
                .actor(ActorPermission::Allowed(PermissionLevel::BotAdmin))
                .icons(icons),
        );
        assert_eq!(admin_card.sections.len(), 2);
        assert_eq!(
            admin_card.sections[1].items[0].tag.as_deref(),
            Some("管理员")
        );

        // 指纹随前缀与权限变化立即区分。
        let settings = ImageOutputSettings::default();
        assert_ne!(
            member_card.content_fingerprint(&settings),
            admin_card.content_fingerprint(&settings)
        );
    }

    #[test]
    fn icon_set_scans_directory_and_prefers_svg_over_raster() {
        let dir = std::env::temp_dir().join(format!("nuono-iconset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("抽卡.svg"),
            b"<svg viewBox='0 0 24 24'><rect width='20' height='20'/></svg>",
        )
        .unwrap();
        std::fs::write(dir.join("抽卡.png"), b"fake-png").unwrap();
        std::fs::write(dir.join("面板.png"), b"fake-panel").unwrap();

        let set = HelpIconSet::from_dir(&dir).unwrap();
        assert_eq!(set.len(), 2);
        assert!(set.resolve(None, Some("抽卡"), "gacha").is_some());
        assert!(set.resolve(None, None, "面板").is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn help_card_plain_text_renders_sections_triggers_and_notes() {
        let card = HelpCard::new("Nuono 帮助")
            .subtitle("发送对应指令查看详情")
            .badge("v0.0.16")
            .section(
                HelpSection::new("插件功能").item(
                    HelpItem::new("ww帮助", "鸣潮助手")
                        .description("角色面板与抽卡记录")
                        .tag("游戏"),
                ),
            )
            .note("发送「nuono 帮助 <插件名>」可速查指令");

        let text = card.to_plain_text();
        assert!(text.contains("Nuono 帮助 (v0.0.16)"));
        assert!(text.contains("【插件功能】"));
        assert!(text.contains("· [游戏] 鸣潮助手：ww帮助 — 角色面板与抽卡记录"));
        assert!(text.contains("提示：发送「nuono 帮助 <插件名>」可速查指令"));
    }
}
