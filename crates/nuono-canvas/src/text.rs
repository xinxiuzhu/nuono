//! 基于 `cosmic-text` 的多语言文字排版、自动换行、省略号截断与彩色 Emoji 渲染模块（需启用 `text` feature）。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cosmic_text::fontdb::{Database, Source};
use cosmic_text::{
    Align, Attrs, Buffer, Ellipsize, EllipsizeHeightLimit, Family, FontSystem, Metrics, Shaping,
    Stretch, Style, SwashCache, SwashContent, Weight, Wrap,
};
use tiny_skia::Pixmap;

use crate::color::Color;
use crate::error::CanvasError;

static NEXT_FONT_BOOK_ID: AtomicU64 = AtomicU64::new(1);

/// 字体注册表；内部通过 `Arc` 共享只读字体字节，可廉价克隆并在多线程间安全共享。
///
/// 默认不扫描系统字体，保证跨平台出图结果完全一致；如需加载系统字体，请启用 `system-fonts` feature 并调用 [`FontBook::with_system_fonts`]。
#[derive(Clone)]
pub struct FontBook {
    id: u64,
    sources: Vec<Arc<dyn AsRef<[u8]> + Send + Sync>>,
    default_family: Option<String>,
    load_system: bool,
}

impl std::fmt::Debug for FontBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontBook")
            .field("font_count", &self.sources.len())
            .field("default_family", &self.default_family)
            .field("load_system", &self.load_system)
            .finish()
    }
}

impl Default for FontBook {
    fn default() -> Self {
        Self::new()
    }
}

impl FontBook {
    /// 创建空字体库（不扫描系统字体）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: NEXT_FONT_BOOK_ID.fetch_add(1, Ordering::Relaxed),
            sources: Vec::new(),
            default_family: None,
            load_system: false,
        }
    }

    /// 创建包含系统已安装字体的字体库（需启用 `system-fonts` feature）。
    #[cfg(feature = "system-fonts")]
    #[must_use]
    pub fn with_system_fonts() -> Self {
        Self {
            id: NEXT_FONT_BOOK_ID.fetch_add(1, Ordering::Relaxed),
            sources: Vec::new(),
            default_family: None,
            load_system: true,
        }
    }

    /// 注册内存字体数据（支持 `&'static [u8]` 零拷贝传入 `include_bytes!` 或拥有所有权的 `Vec<u8>`）。
    pub fn load_bytes(&mut self, bytes: impl AsRef<[u8]> + Send + Sync + 'static) -> &mut Self {
        self.sources.push(Arc::new(bytes));
        self.id = NEXT_FONT_BOOK_ID.fetch_add(1, Ordering::Relaxed);
        self
    }

    /// 从磁盘文件加载并注册字体。
    ///
    /// # Errors
    /// 当文件无法读取时返回 [`CanvasError::Io`]。
    pub fn load_file(&mut self, path: impl AsRef<Path>) -> Result<&mut Self, CanvasError> {
        let bytes = std::fs::read(path.as_ref())?;
        self.load_bytes(bytes);
        Ok(self)
    }

    /// 显式指定默认无衬线字体族名称；未指定时自动使用最先注册的非 Emoji 字体族。
    pub fn set_default_family(&mut self, family: impl Into<String>) -> &mut Self {
        self.default_family = Some(family.into());
        self.id = NEXT_FONT_BOOK_ID.fetch_add(1, Ordering::Relaxed);
        self
    }

    /// 基于当前字体库创建一个可复用的排版上下文（包含 `FontSystem` 与字形光栅化缓存）。
    #[must_use]
    pub fn create_context(&self) -> TextContext {
        let mut db = Database::new();
        #[cfg(feature = "system-fonts")]
        if self.load_system {
            db.load_system_fonts();
        }
        let _ = self.load_system;

        for data in &self.sources {
            db.load_font_source(Source::Binary(Arc::clone(data)));
        }

        if let Some(ref family) = self.default_family {
            db.set_sans_serif_family(family.as_str());
        } else if let Some(first_family) = first_primary_family(&db) {
            db.set_sans_serif_family(first_family);
        }

        let font_system = FontSystem::new_with_locale_and_db("zh-CN".to_owned(), db);
        TextContext {
            font_system,
            swash_cache: SwashCache::new(),
        }
    }

    /// 使用临时排版上下文测量文本排版后的占用尺寸。
    #[must_use]
    pub fn measure(&self, text: &str, style: &TextStyle) -> TextMetrics {
        let mut ctx = self.create_context();
        ctx.measure(text, style)
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

/// 可跨多张画布复用的文字排版与字形缓存上下文。
///
/// 推荐在渲染工作线程中长期持有并复用，避免重复解析字体与重复光栅化常用字形。
pub struct TextContext {
    font_system: FontSystem,
    swash_cache: SwashCache,
}

impl std::fmt::Debug for TextContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextContext").finish_non_exhaustive()
    }
}

impl TextContext {
    /// 测量文本在给定样式下的排版宽度、总高度与行数。
    #[must_use]
    pub fn measure(&mut self, text: &str, style: &TextStyle) -> TextMetrics {
        let layout = layout_buffer(&mut self.font_system, text, style);
        layout.metrics
    }

    /// 清空已光栅化的字形位图缓存，但保留已解析的字体库，避免长期复用导致常驻内存膨胀。
    pub fn clear_glyph_cache(&mut self) {
        self.swash_cache = SwashCache::new();
    }
}

/// 字体粗细。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum FontWeight {
    /// 细体（300）。
    Light,
    /// 常规（400）。
    #[default]
    Regular,
    /// 中等（500）。
    Medium,
    /// 半粗（600）。
    SemiBold,
    /// 粗体（700）。
    Bold,
    /// 自定义数值字重（100..=900）。
    Custom(u16),
}

impl FontWeight {
    fn to_cosmic(self) -> Weight {
        match self {
            Self::Light => Weight::LIGHT,
            Self::Regular => Weight::NORMAL,
            Self::Medium => Weight::MEDIUM,
            Self::SemiBold => Weight::SEMIBOLD,
            Self::Bold => Weight::BOLD,
            Self::Custom(w) => Weight(w.clamp(100, 900)),
        }
    }
}

/// 字体倾斜风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum FontStyle {
    /// 正体。
    #[default]
    Normal,
    /// 斜体。
    Italic,
    /// 倾斜体。
    Oblique,
}

impl FontStyle {
    fn to_cosmic(self) -> Style {
        match self {
            Self::Normal => Style::Normal,
            Self::Italic => Style::Italic,
            Self::Oblique => Style::Oblique,
        }
    }
}

/// 多行文本的水平对齐方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TextAlign {
    /// 左对齐。
    #[default]
    Left,
    /// 居中对齐。
    Center,
    /// 右对齐。
    Right,
}

/// 文本块相对绘制坐标 `(x, y)` 的定位锚点。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TextAnchor {
    /// 左上角对齐 `(x, y)`。
    #[default]
    LeftTop,
    /// 上边中点对齐 `(x, y)`。
    CenterTop,
    /// 右上角对齐 `(x, y)`。
    RightTop,
    /// 左边中点对齐 `(x, y)`。
    LeftCenter,
    /// 几何中心对齐 `(x, y)`。
    Center,
    /// 右边中点对齐 `(x, y)`。
    RightCenter,
    /// 左下角对齐 `(x, y)`。
    LeftBottom,
    /// 下边中点对齐 `(x, y)`。
    CenterBottom,
    /// 右下角对齐 `(x, y)`。
    RightBottom,
}

impl TextAnchor {
    fn ratios(self) -> (f32, f32) {
        match self {
            Self::LeftTop => (0.0, 0.0),
            Self::CenterTop => (0.5, 0.0),
            Self::RightTop => (1.0, 0.0),
            Self::LeftCenter => (0.0, 0.5),
            Self::Center => (0.5, 0.5),
            Self::RightCenter => (1.0, 0.5),
            Self::LeftBottom => (0.0, 1.0),
            Self::CenterBottom => (0.5, 1.0),
            Self::RightBottom => (1.0, 1.0),
        }
    }
}

/// 超出最大宽度或行数时的溢出处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TextOverflow {
    /// 自动换行，不截断。
    #[default]
    Wrap,
    /// 在指定最大行数末尾截断并追加省略号（`…`）。
    Ellipsis {
        /// 允许保留的最大行数（至少为 1）。
        max_lines: usize,
    },
    /// 不换行，超出部分直接裁剪。
    NoWrap,
}

/// 文字样式与排版参数。
#[derive(Debug, Clone, PartialEq)]
pub struct TextStyle {
    /// 字号（像素）。
    pub font_size: f32,
    /// 行高（像素）；未设置时默认为 `font_size * 1.35`。
    pub line_height: Option<f32>,
    /// 文字颜色（支持半透明）。
    pub color: Color,
    /// 字体族名称；未设置时使用字体库默认无衬线字体。
    pub family: Option<String>,
    /// 字重。
    pub weight: FontWeight,
    /// 字体倾斜风格。
    pub style: FontStyle,
    /// 最大排版宽度（像素）；为 `None` 时不限宽。
    pub max_width: Option<f32>,
    /// 多行对齐方式。
    pub align: TextAlign,
    /// 相对绘制点的定位锚点。
    pub anchor: TextAnchor,
    /// 文本溢出策略。
    pub overflow: TextOverflow,
}

impl TextStyle {
    /// 按字号与颜色构造默认样式（左对齐、左上角锚点、自动换行）。
    #[must_use]
    pub fn new(font_size: f32, color: Color) -> Self {
        Self {
            font_size: font_size.max(1.0),
            line_height: None,
            color,
            family: None,
            weight: FontWeight::Regular,
            style: FontStyle::Normal,
            max_width: None,
            align: TextAlign::Left,
            anchor: TextAnchor::LeftTop,
            overflow: TextOverflow::Wrap,
        }
    }

    /// 设置显式行高（像素）。
    #[must_use]
    pub fn line_height(mut self, line_height: f32) -> Self {
        self.line_height = Some(line_height.max(1.0));
        self
    }

    /// 设置字体族名称。
    #[must_use]
    pub fn family(mut self, family: impl Into<String>) -> Self {
        self.family = Some(family.into());
        self
    }

    /// 设置字重。
    #[must_use]
    pub const fn weight(mut self, weight: FontWeight) -> Self {
        self.weight = weight;
        self
    }

    /// 设置倾斜风格。
    #[must_use]
    pub const fn font_style(mut self, style: FontStyle) -> Self {
        self.style = style;
        self
    }

    /// 设置最大排版宽度（像素）。
    #[must_use]
    pub fn max_width(mut self, max_width: f32) -> Self {
        self.max_width = Some(max_width.max(1.0));
        self
    }

    /// 设置多行文本对齐方式。
    #[must_use]
    pub const fn align(mut self, align: TextAlign) -> Self {
        self.align = align;
        self
    }

    /// 设置定位锚点。
    #[must_use]
    pub const fn anchor(mut self, anchor: TextAnchor) -> Self {
        self.anchor = anchor;
        self
    }

    /// 设置溢出处理策略。
    #[must_use]
    pub const fn overflow(mut self, overflow: TextOverflow) -> Self {
        self.overflow = overflow;
        self
    }

    fn resolved_line_height(&self) -> f32 {
        self.line_height
            .unwrap_or_else(|| (self.font_size * 1.35).ceil())
            .max(1.0)
    }
}

/// 文本排版测量结果。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TextMetrics {
    /// 实际占用的最大行宽（像素）。
    pub width: f32,
    /// 实际占用的总高度（像素）。
    pub height: f32,
    /// 实际排版行数。
    pub line_count: usize,
}

struct PreparedLayout {
    buffer: Buffer,
    metrics: TextMetrics,
    box_width: f32,
}

fn first_primary_family(db: &Database) -> Option<String> {
    let mut fallback = None;
    for face in db.faces() {
        let Some((name, _)) = face.families.first() else {
            continue;
        };
        if fallback.is_none() {
            fallback = Some(name.clone());
        }
        if !face.post_script_name.contains("Emoji") && !name.contains("Emoji") {
            return Some(name.clone());
        }
    }
    fallback
}

fn layout_buffer(font_system: &mut FontSystem, text: &str, style: &TextStyle) -> PreparedLayout {
    let line_height = style.resolved_line_height();
    let metrics = Metrics::new(style.font_size.max(1.0), line_height);
    let mut buffer = Buffer::new(font_system, metrics);

    let (wrap, ellipsize, max_lines) = match style.overflow {
        TextOverflow::Wrap => (Wrap::WordOrGlyph, Ellipsize::None, None),
        TextOverflow::NoWrap => (Wrap::None, Ellipsize::None, None),
        TextOverflow::Ellipsis { max_lines } => {
            let lines = max_lines.max(1);
            let wrap = if lines == 1 {
                Wrap::None
            } else {
                Wrap::WordOrGlyph
            };
            (
                wrap,
                Ellipsize::End(EllipsizeHeightLimit::Lines(lines)),
                Some(lines),
            )
        }
    };

    let attrs = build_attrs(style);
    let cosmic_align = match style.align {
        TextAlign::Left => None,
        TextAlign::Center => Some(Align::Center),
        TextAlign::Right => Some(Align::Right),
    };

    // 当调用方设置居中或右对齐但未限定最大宽度时，先按无约束测出自然行宽，再以该行宽执行对齐。
    let box_width_opt = match (style.max_width, cosmic_align) {
        (Some(w), _) => Some(w),
        (None, Some(_)) => {
            let mut probe = Buffer::new(font_system, metrics);
            probe.set_wrap(wrap);
            probe.set_size(None, None);
            probe.set_text(text, &attrs, Shaping::Advanced, None);
            probe.shape_until_scroll(font_system, false);
            let natural_w = probe
                .layout_runs()
                .map(|run| run.line_w)
                .fold(0.0_f32, f32::max);
            Some(natural_w.max(1.0))
        }
        (None, None) => None,
    };

    buffer.set_wrap(wrap);
    buffer.set_ellipsize(ellipsize);
    buffer.set_size(box_width_opt, None);
    buffer.set_text(text, &attrs, Shaping::Advanced, cosmic_align);
    buffer.shape_until_scroll(font_system, false);

    let mut max_line_w = 0.0_f32;
    let mut total_height = 0.0_f32;
    let mut line_count = 0_usize;

    for run in buffer.layout_runs() {
        if let Some(limit) = max_lines
            && line_count >= limit
        {
            break;
        }
        max_line_w = max_line_w.max(run.line_w);
        total_height = run.line_top + run.line_height;
        line_count += 1;
    }

    let box_width = match (style.max_width, cosmic_align) {
        (Some(w), Some(_)) => w,
        _ => max_line_w,
    };

    PreparedLayout {
        buffer,
        metrics: TextMetrics {
            width: max_line_w,
            height: total_height,
            line_count,
        },
        box_width,
    }
}

fn build_attrs(style: &TextStyle) -> Attrs<'_> {
    let mut attrs = Attrs::new()
        .weight(style.weight.to_cosmic())
        .style(style.style.to_cosmic())
        .stretch(Stretch::Normal);
    if let Some(ref family) = style.family {
        attrs = attrs.family(Family::Name(family.as_str()));
    } else {
        attrs = attrs.family(Family::SansSerif);
    }
    attrs
}

/// 将文本排版并直接合成到预乘 RGBA8 `Pixmap` 上（支持灰度抗锯齿字形与彩色位图 Emoji）。
pub(crate) fn draw_text_on_pixmap(
    pixmap: &mut Pixmap,
    ctx: &mut TextContext,
    text: &str,
    x: f32,
    y: f32,
    style: &TextStyle,
) -> TextMetrics {
    if text.is_empty() || style.color.a == 0 {
        return TextMetrics::default();
    }

    let layout = layout_buffer(&mut ctx.font_system, text, style);
    let (ax, ay) = style.anchor.ratios();
    let origin_x = x - ax * layout.box_width;
    let origin_y = y - ay * layout.metrics.height;

    let max_lines = match style.overflow {
        TextOverflow::Ellipsis { max_lines } => Some(max_lines.max(1)),
        _ => None,
    };

    let base_color = style.color;
    let canvas_w = pixmap.width() as i32;
    let canvas_h = pixmap.height() as i32;
    let pixels = pixmap.data_mut();

    for (line_idx, run) in layout.buffer.layout_runs().enumerate() {
        if let Some(limit) = max_lines
            && line_idx >= limit
        {
            break;
        }
        for glyph in run.glyphs {
            let physical = glyph.physical((origin_x, origin_y + run.line_y), 1.0);
            let Some(swash_img) = ctx
                .swash_cache
                .get_image(&mut ctx.font_system, physical.cache_key)
            else {
                continue;
            };

            let gx = physical.x + swash_img.placement.left;
            let gy = physical.y - swash_img.placement.top;
            let gw = swash_img.placement.width as i32;
            let gh = swash_img.placement.height as i32;

            if gw <= 0 || gh <= 0 {
                continue;
            }

            let glyph_color = glyph
                .color_opt
                .map_or(base_color, |c| Color::rgba(c.r(), c.g(), c.b(), c.a()));

            match swash_img.content {
                SwashContent::Mask => {
                    composite_mask_glyph(
                        pixels,
                        canvas_w,
                        canvas_h,
                        gx,
                        gy,
                        gw,
                        gh,
                        &swash_img.data,
                        glyph_color,
                    );
                }
                SwashContent::Color => {
                    composite_color_glyph(
                        pixels,
                        canvas_w,
                        canvas_h,
                        gx,
                        gy,
                        gw,
                        gh,
                        &swash_img.data,
                        base_color.a,
                    );
                }
                SwashContent::SubpixelMask => {
                    // 回退使用三通道均值作为灰度覆盖率，避免子像素字形丢失。
                    composite_subpixel_glyph(
                        pixels,
                        canvas_w,
                        canvas_h,
                        gx,
                        gy,
                        gw,
                        gh,
                        &swash_img.data,
                        glyph_color,
                    );
                }
            }
        }
    }

    layout.metrics
}

#[expect(
    clippy::too_many_arguments,
    reason = "内部像素合成函数，避免额外包装结构体"
)]
fn composite_mask_glyph(
    dst: &mut [u8],
    canvas_w: i32,
    canvas_h: i32,
    gx: i32,
    gy: i32,
    gw: i32,
    gh: i32,
    mask: &[u8],
    color: Color,
) {
    let start_y = 0.max(-gy);
    let end_y = gh.min(canvas_h - gy);
    let start_x = 0.max(-gx);
    let end_x = gw.min(canvas_w - gx);
    if start_x >= end_x || start_y >= end_y {
        return;
    }

    let color_r = u32::from(color.r);
    let color_g = u32::from(color.g);
    let color_b = u32::from(color.b);
    let color_a = u32::from(color.a);

    for sy in start_y..end_y {
        let dy = (gy + sy) as usize;
        let src_row = (sy * gw) as usize;
        let dst_row = dy * (canvas_w as usize) * 4;
        for sx in start_x..end_x {
            let cov = u32::from(mask[src_row + sx as usize]);
            if cov == 0 {
                continue;
            }
            let src_a = (cov * color_a + 127) / 255;
            if src_a == 0 {
                continue;
            }
            let src_r = (color_r * src_a + 127) / 255;
            let src_g = (color_g * src_a + 127) / 255;
            let src_b = (color_b * src_a + 127) / 255;
            let idx = dst_row + (gx + sx) as usize * 4;
            blend_premul_pixel(&mut dst[idx..idx + 4], src_r, src_g, src_b, src_a);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "内部像素合成函数，避免额外包装结构体"
)]
fn composite_color_glyph(
    dst: &mut [u8],
    canvas_w: i32,
    canvas_h: i32,
    gx: i32,
    gy: i32,
    gw: i32,
    gh: i32,
    rgba: &[u8],
    opacity_u8: u8,
) {
    let start_y = 0.max(-gy);
    let end_y = gh.min(canvas_h - gy);
    let start_x = 0.max(-gx);
    let end_x = gw.min(canvas_w - gx);
    if start_x >= end_x || start_y >= end_y {
        return;
    }

    let op = u32::from(opacity_u8);
    for sy in start_y..end_y {
        let dy = (gy + sy) as usize;
        let src_row = (sy * gw) as usize * 4;
        let dst_row = dy * (canvas_w as usize) * 4;
        for sx in start_x..end_x {
            let s_idx = src_row + sx as usize * 4;
            let raw_a = u32::from(rgba[s_idx + 3]);
            if raw_a == 0 {
                continue;
            }
            let src_a = if op == 255 {
                raw_a
            } else {
                (raw_a * op + 127) / 255
            };
            if src_a == 0 {
                continue;
            }
            // swash 彩色位图为非预乘 RGBA，此处转为预乘分量后与目标预乘像素叠加。
            let src_r = (u32::from(rgba[s_idx]) * src_a + 127) / 255;
            let src_g = (u32::from(rgba[s_idx + 1]) * src_a + 127) / 255;
            let src_b = (u32::from(rgba[s_idx + 2]) * src_a + 127) / 255;
            let d_idx = dst_row + (gx + sx) as usize * 4;
            blend_premul_pixel(&mut dst[d_idx..d_idx + 4], src_r, src_g, src_b, src_a);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "内部像素合成函数，避免额外包装结构体"
)]
fn composite_subpixel_glyph(
    dst: &mut [u8],
    canvas_w: i32,
    canvas_h: i32,
    gx: i32,
    gy: i32,
    gw: i32,
    gh: i32,
    rgb_mask: &[u8],
    color: Color,
) {
    let start_y = 0.max(-gy);
    let end_y = gh.min(canvas_h - gy);
    let start_x = 0.max(-gx);
    let end_x = gw.min(canvas_w - gx);
    if start_x >= end_x || start_y >= end_y {
        return;
    }

    let color_r = u32::from(color.r);
    let color_g = u32::from(color.g);
    let color_b = u32::from(color.b);
    let color_a = u32::from(color.a);

    for sy in start_y..end_y {
        let dy = (gy + sy) as usize;
        let src_row = (sy * gw) as usize * 3;
        let dst_row = dy * (canvas_w as usize) * 4;
        for sx in start_x..end_x {
            let s_idx = src_row + sx as usize * 3;
            let cov = (u32::from(rgb_mask[s_idx])
                + u32::from(rgb_mask[s_idx + 1])
                + u32::from(rgb_mask[s_idx + 2]))
                / 3;
            if cov == 0 {
                continue;
            }
            let src_a = (cov * color_a + 127) / 255;
            if src_a == 0 {
                continue;
            }
            let src_r = (color_r * src_a + 127) / 255;
            let src_g = (color_g * src_a + 127) / 255;
            let src_b = (color_b * src_a + 127) / 255;
            let d_idx = dst_row + (gx + sx) as usize * 4;
            blend_premul_pixel(&mut dst[d_idx..d_idx + 4], src_r, src_g, src_b, src_a);
        }
    }
}

/// 标准预乘 Porter-Duff SourceOver 像素叠加，始终保证 `r/g/b <= a` 不变量。
#[inline]
fn blend_premul_pixel(dst: &mut [u8], src_r: u32, src_g: u32, src_b: u32, src_a: u32) {
    if src_a == 255 {
        dst[0] = src_r as u8;
        dst[1] = src_g as u8;
        dst[2] = src_b as u8;
        dst[3] = 255;
        return;
    }
    let inv = 255 - src_a;
    let out_a = (src_a + (u32::from(dst[3]) * inv + 127) / 255).min(255);
    let out_r = (src_r + (u32::from(dst[0]) * inv + 127) / 255).min(out_a);
    let out_g = (src_g + (u32::from(dst[1]) * inv + 127) / 255).min(out_a);
    let out_b = (src_b + (u32::from(dst[2]) * inv + 127) / 255).min(out_a);
    dst[0] = out_r as u8;
    dst[1] = out_g as u8;
    dst[2] = out_b as u8;
    dst[3] = out_a as u8;
}
