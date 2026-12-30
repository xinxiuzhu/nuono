//! 基于 `nuono-canvas` 的通用帮助卡片渲染器、指纹缓存与一键发送助手。
//!
//! 视觉采用 0px 直角外框（兼容 JPEG/WebP 无白角）、顶部全出血无缝过渡横幅、品牌图标与
//! 圆润字标页脚、彩色圆形图标徽章、1~5 列自适应卡片网格，以及深色毛玻璃 / 浅色磨砂双皮肤；
//! 内置基于 SHA-256 内容指纹的有界成品缓存。

use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use nuono_canvas::{
    Canvas as NuonoCanvas, Color, FitMode, FontBook, FontWeight, Image, LinearGradient, Point,
    Radius, Rect, ResizeFilter, Stroke, SvgIcon, TextAnchor, TextContext, TextOverflow, TextStyle,
};

use super::brand::NUONO_BRAND_LOGO_SVG;
use super::{HelpAppearance, HelpCard, HelpIcon, HelpIconKind, HelpItem, HelpSection};
use crate::api::button::ButtonOne;
use crate::api::segment::MessageBuilder;
use crate::image_output::ImageOutputSettings;
use crate::{Bot, ImageSource, NuonoError, NuonoResult, PluginContext};

const SCALE: f32 = 2.0;
const SCALE_U32: u32 = 2;

#[inline]
const fn px(pt: f32) -> f32 {
    pt * SCALE
}

#[inline]
const fn pxu(pt: u32) -> u32 {
    pt * SCALE_U32
}

const STANDARD_WIDTH: u32 = pxu(860);
const WIDE_WIDTH: u32 = pxu(1040);
const MARGIN: f32 = px(48.0);
const HERO_HEIGHT: f32 = px(152.0);
const SECTION_HEADER_HEIGHT: f32 = px(38.0);
const SECTION_GAP: f32 = px(30.0);
const SHEET_RADIUS: f32 = px(12.0);
const SINGLE_ROW_HEIGHT: f32 = px(82.0);
const DOUBLE_ROW_HEIGHT: f32 = px(72.0);
const GRID_ROW_HEIGHT: f32 = px(68.0);
const FOOTER_WORDMARK_W: u32 = pxu(96);
const FOOTER_WORDMARK_H: u32 = pxu(18);

const MAX_SECTIONS: usize = 16;
const MAX_TOTAL_ITEMS: usize = 120;
const MAX_NOTES: usize = 6;
const MAX_CACHE_ENTRIES: usize = 16;
const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// 共享排版上下文每渲染多少次清理一次字形光栅化缓存，兼顾复用速度与常驻内存上限。
const TEXT_CONTEXT_CACHE_RESET_STRIDE: u32 = 64;

const DEFAULT_FONT_REGULAR_BYTES: &[u8] = include_bytes!("../../assets/fonts/NuonoStatusSans.ttf");
const DEFAULT_FONT_BOLD_BYTES: &[u8] = include_bytes!("../../assets/fonts/NuonoStatusSansBold.ttf");

static DEFAULT_FONTS: LazyLock<FontBook> = LazyLock::new(|| {
    let mut fonts = FontBook::new();
    fonts.load_bytes(DEFAULT_FONT_REGULAR_BYTES);
    fonts.load_bytes(DEFAULT_FONT_BOLD_BYTES);
    fonts
});

struct ManagedTextContext {
    ctx: TextContext,
    renders_since_reset: u32,
    last_used: Instant,
}

static DEFAULT_TEXT_CONTEXT: Mutex<Option<ManagedTextContext>> = Mutex::new(None);

struct CacheEntry {
    key: [u8; 32],
    bytes: Arc<[u8]>,
    last_accessed: Instant,
}

#[derive(Default)]
struct HelpCardCache {
    entries: VecDeque<CacheEntry>,
    total_bytes: usize,
}

impl HelpCardCache {
    fn get(&mut self, key: &[u8; 32]) -> Option<Arc<[u8]>> {
        let pos = self.entries.iter().position(|entry| &entry.key == key)?;
        let mut entry = self.entries.remove(pos)?;
        entry.last_accessed = Instant::now();
        let bytes = Arc::clone(&entry.bytes);
        self.entries.push_back(entry);
        Some(bytes)
    }

    fn insert(&mut self, key: [u8; 32], bytes: Arc<[u8]>) {
        if bytes.len() > MAX_CACHE_BYTES / 2 {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|entry| entry.key == key)
            && let Some(old) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
        }
        while self.entries.len() >= MAX_CACHE_ENTRIES
            || self.total_bytes.saturating_add(bytes.len()) > MAX_CACHE_BYTES
        {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        self.entries.push_back(CacheEntry {
            key,
            bytes,
            last_accessed: Instant::now(),
        });
    }

    fn prune_idle(&mut self, idle_after: Duration) -> bool {
        let now = Instant::now();
        let before = self.entries.len();
        self.entries
            .retain(|entry| now.saturating_duration_since(entry.last_accessed) < idle_after);
        let evicted = self.entries.len() < before;
        if evicted {
            self.total_bytes = self.entries.iter().map(|entry| entry.bytes.len()).sum();
        }
        if self.entries.is_empty()
            || (self.entries.capacity() > 16 && self.entries.len() * 4 < self.entries.capacity())
        {
            self.entries.shrink_to_fit();
        }
        evicted
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.total_bytes = 0;
    }
}

static HELP_CARD_CACHE: LazyLock<Mutex<HelpCardCache>> =
    LazyLock::new(|| Mutex::new(HelpCardCache::default()));

/// 返回内置共享无衬线字体库（含常用简体中文、ASCII 与标点），供帮助卡与状态卡直接复用。
#[must_use]
pub fn default_font_book() -> &'static FontBook {
    &DEFAULT_FONTS
}

/// 借用全局复用的默认文字排版上下文执行渲染，避免每次出图重新解析字体表，
/// 按周期清空字形光栅缓存，并支持在长期空闲时通过 [`prune_idle_render_caches`] 释放常驻内存。
pub fn with_default_text_context<R>(render: impl FnOnce(&mut TextContext) -> R) -> R {
    let mut guard = DEFAULT_TEXT_CONTEXT
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let managed = guard.get_or_insert_with(|| ManagedTextContext {
        ctx: DEFAULT_FONTS.create_context(),
        renders_since_reset: 0,
        last_used: Instant::now(),
    });
    let output = render(&mut managed.ctx);
    managed.last_used = Instant::now();
    managed.renders_since_reset = managed.renders_since_reset.saturating_add(1);
    if managed.renders_since_reset >= TEXT_CONTEXT_CACHE_RESET_STRIDE {
        managed.ctx.clear_glyph_cache();
        managed.renders_since_reset = 0;
    }
    output
}

/// 回收超过 `idle_after` 未使用的全局字体排版上下文与帮助卡片成品缓存，释放常驻内存。
/// 传入 `Duration::ZERO` 可立即释放全部空闲缓存（下次渲染时自动按需重建）；返回本次是否实际回收了内存。
pub fn prune_idle_render_caches(idle_after: Duration) -> bool {
    let now = Instant::now();
    let mut reclaimed = false;
    if let Ok(mut guard) = DEFAULT_TEXT_CONTEXT.lock()
        && guard
            .as_ref()
            .is_some_and(|ctx| now.saturating_duration_since(ctx.last_used) >= idle_after)
    {
        *guard = None;
        reclaimed = true;
    }
    if let Ok(mut cache) = HELP_CARD_CACHE.lock() {
        reclaimed |= cache.prune_idle(idle_after);
    }
    reclaimed
}

/// 清空进程内帮助卡片成品缓存（外观图或主题切换后可主动触发立即失效）。
pub fn clear_help_card_cache() {
    if let Ok(mut cache) = HELP_CARD_CACHE.lock() {
        cache.clear();
    }
}

/// 校验上传的帮助卡片顶图 / 背景底图字节是否符合大小上限且为可解码的有效图片。
///
/// # Errors
/// 当文件为空、超过大小上限、无法解码为常见位图或像素尺寸超限时返回错误。
pub fn validate_help_backdrop_image(bytes: &[u8]) -> NuonoResult<()> {
    if bytes.is_empty() {
        return Err(NuonoError::Validation("图片文件为空".to_owned()));
    }
    if bytes.len() > super::MAX_HELP_BACKDROP_BYTES {
        return Err(NuonoError::Validation(format!(
            "图片大小不能超过 {} MiB",
            super::MAX_HELP_BACKDROP_BYTES / (1024 * 1024)
        )));
    }
    let decoded = Image::decode(bytes)
        .map_err(|err| NuonoError::Validation(format!("图片解码失败，请上传有效图片: {err}")))?;
    if decoded.width() == 0
        || decoded.height() == 0
        || decoded.width() > 8192
        || decoded.height() > 8192
    {
        return Err(NuonoError::Validation(
            "图片分辨率不能超过 8192×8192".to_owned(),
        ));
    }
    Ok(())
}

/// 使用内置共享字体将 [`HelpCard`] 渲染为有界位图 [`Image`]。
///
/// # Errors
/// 当画布分配失败时返回错误；单个图标或底图数据损坏不会中断整张帮助卡，会自动降级。
pub fn render_help_card(card: &HelpCard) -> NuonoResult<Image> {
    render_help_card_with_fonts(card, default_font_book())
}

/// 渲染并按宿主图片策略编码帮助卡片，自动命中基于内容指纹的内存缓存。
///
/// 只要卡片文案、前缀、权限视图、图标、外观图或图片编码策略任一变化，指纹即变化并自动重绘；
/// 完全一致时直接 0ms 复用缓存字节。
///
/// # Errors
/// 当渲染或编码失败时返回错误。
pub fn encode_help_card_cached(
    card: &HelpCard,
    settings: &ImageOutputSettings,
) -> NuonoResult<Arc<[u8]>> {
    let key = card.content_fingerprint(settings);
    if let Ok(mut cache) = HELP_CARD_CACHE.lock()
        && let Some(hit) = cache.get(&key)
    {
        return Ok(hit);
    }
    let image = render_help_card(card)?;
    let encoded: Arc<[u8]> = crate::image_output::encode(&image, settings)?.into();
    if let Ok(mut cache) = HELP_CARD_CACHE.lock() {
        cache.insert(key, Arc::clone(&encoded));
    }
    Ok(encoded)
}

/// 使用自定义字体库将 [`HelpCard`] 渲染为有界位图 [`Image`]。
///
/// # Errors
/// 当画布分配失败时返回错误。
pub fn render_help_card_with_fonts(card: &HelpCard, fonts: &FontBook) -> NuonoResult<Image> {
    if std::ptr::eq(fonts, default_font_book()) {
        with_default_text_context(|text_ctx| render_help_card_with_context(card, text_ctx))
    } else {
        let mut text_ctx = fonts.create_context();
        render_help_card_with_context(card, &mut text_ctx)
    }
}

fn render_help_card_with_context(
    card: &HelpCard,
    text_ctx: &mut TextContext,
) -> NuonoResult<Image> {
    let plan = LayoutPlan::new(card);
    let initial_bg = match card.appearance {
        HelpAppearance::Light => Color::rgb(243, 243, 240),
        HelpAppearance::Dark => Color::rgb(12, 13, 15),
    };
    let mut canvas = NuonoCanvas::new(plan.width, plan.height, initial_bg)
        .map_err(|err| NuonoError::Internal(format!("创建帮助卡片画布失败: {err}")))?;

    let has_background = card.background.as_deref().is_some_and(|bg_bytes| {
        draw_background_image(&mut canvas, bg_bytes, card.appearance, card.background_blur)
    });
    let palette = Palette::for_appearance(card.appearance, has_background);
    if !has_background {
        draw_ambient_canvas_gradient(&mut canvas, card.appearance, &palette);
    }

    draw_hero_header(&mut canvas, text_ctx, card, &plan, &palette, has_background);

    for (sec_order, planned) in plan.sections.iter().enumerate() {
        let section = &card.sections[planned.section_index];
        draw_section_header(
            &mut canvas,
            text_ctx,
            planned.y,
            plan.panel_width,
            sec_order + 1,
            section,
            &palette,
        );
        let sheet_y = planned.y + SECTION_HEADER_HEIGHT;
        let sheet_rect = Rect::new(MARGIN, sheet_y, plan.panel_width, planned.body_height);
        draw_section_sheet(&mut canvas, sheet_rect, &palette);

        let items = &section.items[..planned.item_count];
        match planned.cols {
            1 => {
                for (row, item) in items.iter().enumerate() {
                    let y = sheet_y + row as f32 * SINGLE_ROW_HEIGHT;
                    if row > 0 {
                        canvas.stroke_line(
                            Point::new(MARGIN + px(22.0), y),
                            Point::new(MARGIN + plan.panel_width - px(22.0), y),
                            Stroke::new(1.0, palette.inner_hairline),
                        );
                    }
                    draw_single_row(
                        &mut canvas,
                        text_ctx,
                        MARGIN,
                        y,
                        plan.panel_width,
                        item,
                        &palette,
                    );
                }
            }
            2 => {
                let col_w = plan.panel_width / 2.0;
                let rows = items.len().div_ceil(2);
                // 整块卡片内部极细纵向中轴线（0.5pt Retina 细线），彻底消除盒中盒。
                if items.len() > 1 {
                    let mid_x = MARGIN + col_w;
                    canvas.stroke_line(
                        Point::new(mid_x, sheet_y + px(14.0)),
                        Point::new(mid_x, sheet_y + planned.body_height - px(14.0)),
                        Stroke::new(1.0, palette.inner_hairline),
                    );
                }
                for r in 1..rows {
                    let line_y = sheet_y + r as f32 * DOUBLE_ROW_HEIGHT;
                    canvas.stroke_line(
                        Point::new(MARGIN + px(20.0), line_y),
                        Point::new(MARGIN + plan.panel_width - px(20.0), line_y),
                        Stroke::new(1.0, palette.inner_hairline),
                    );
                }
                for (index, item) in items.iter().enumerate() {
                    let col = index % 2;
                    let row = index / 2;
                    let x = MARGIN + col as f32 * col_w;
                    let y = sheet_y + row as f32 * DOUBLE_ROW_HEIGHT;
                    draw_double_cell(&mut canvas, text_ctx, x, y, col_w, item, &palette);
                }
            }
            cols => {
                let cols_usize = usize::from(cols);
                let col_w = plan.panel_width / cols as f32;
                let rows = items.len().div_ceil(cols_usize);
                for c in 1..cols_usize {
                    let vx = MARGIN + c as f32 * col_w;
                    canvas.stroke_line(
                        Point::new(vx, sheet_y + px(12.0)),
                        Point::new(vx, sheet_y + planned.body_height - px(12.0)),
                        Stroke::new(1.0, palette.inner_hairline),
                    );
                }
                for r in 1..rows {
                    let hy = sheet_y + r as f32 * GRID_ROW_HEIGHT;
                    canvas.stroke_line(
                        Point::new(MARGIN + px(16.0), hy),
                        Point::new(MARGIN + plan.panel_width - px(16.0), hy),
                        Stroke::new(1.0, palette.inner_hairline),
                    );
                }
                for (index, item) in items.iter().enumerate() {
                    let col = index % cols_usize;
                    let row = index / cols_usize;
                    let x = MARGIN + col as f32 * col_w;
                    let y = sheet_y + row as f32 * GRID_ROW_HEIGHT;
                    draw_grid_cell(&mut canvas, text_ctx, x, y, col_w, item, &palette);
                }
            }
        }
    }

    if let Some(notes_y) = plan.notes_y {
        for (index, note) in card.notes.iter().take(plan.note_count).enumerate() {
            let y = notes_y + index as f32 * px(26.0);
            canvas.fill_rect(
                Rect::new(MARGIN, y + px(7.5), px(4.0), px(4.0)),
                palette.accent,
            );
            draw_line(
                &mut canvas,
                text_ctx,
                MARGIN + px(14.0),
                y,
                px(12.5),
                palette.muted,
                note,
                plan.panel_width - px(16.0),
                TextAnchor::LeftTop,
            );
        }
    }

    if plan.has_footer {
        draw_footer(&mut canvas, text_ctx, card, &plan, &palette);
    }

    Ok(canvas.into_image())
}

/// 插件二级帮助一键发送助手：优先命中指纹缓存，未命中则受控并发渲染 + 宿主编码，失败自动回退纯文本。
///
/// # Errors
/// 仅当最终发送消息（含纯文本回退）本身失败时返回错误。
pub async fn send_help_card(bot: &Bot, ctx: &PluginContext, card: HelpCard) -> NuonoResult<()> {
    send_help_card_with_buttons(bot, ctx, card, Vec::new()).await
}

/// 发送帮助卡片并可选附带跨平台快捷按钮（例如官 Q 底部常用指令按钮；不支持按钮的平台自动降级）。
///
/// # Errors
/// 仅当最终发送消息（含纯文本回退）本身失败时返回错误。
pub async fn send_help_card_with_buttons(
    bot: &Bot,
    ctx: &PluginContext,
    card: HelpCard,
    buttons: Vec<ButtonOne>,
) -> NuonoResult<()> {
    let fallback_text = card.to_plain_text();
    let settings = ctx.image_output_settings().await.unwrap_or_default();
    let fingerprint = card.content_fingerprint(&settings);

    let cached_bytes = HELP_CARD_CACHE
        .lock()
        .ok()
        .and_then(|mut cache| cache.get(&fingerprint));

    let encoded_bytes = if let Some(bytes) = cached_bytes {
        Some(bytes)
    } else {
        let rendered = tokio::time::timeout(
            Duration::from_secs(8),
            ctx.render("plugin-help-card", move || {
                encode_help_card_cached(&card, &settings).map_err(Into::into)
            }),
        )
        .await;
        match rendered {
            Ok(Ok(bytes)) => Some(bytes),
            result => {
                tracing::warn!(error = ?result, "帮助卡片渲染失败，已自动回退纯文本");
                None
            }
        }
    };

    if let Some(bytes) = encoded_bytes {
        // 仅在目标平台与策略真正支持原生交互按钮时才挂载快捷按钮；
        // 不支持原生按钮的平台（如标准 OneBot v11）直接发纯图，避免在图片上方拼接多余的「可选操作」文字。
        if !buttons.is_empty() && bot.supports_native_buttons().await {
            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes.as_ref());
            let msg = MessageBuilder::new().image(format!("base64://{encoded}"));
            if bot.send_options(msg, buttons).await.is_ok() {
                return Ok(());
            }
            tracing::warn!("带按钮的帮助卡片发送失败，尝试仅发送图片");
        }
        if bot
            .send_image(ImageSource::shared_bytes(bytes))
            .await
            .is_ok()
        {
            return Ok(());
        }
        tracing::warn!("帮助卡片图片发送失败，已自动回退纯文本");
    }

    bot.send(fallback_text).await?;
    Ok(())
}

struct Palette {
    hero_dissolve_bg: Color,
    sheet_top: Color,
    sheet_bottom: Color,
    sheet_border: Color,
    sheet_shadow: Option<Color>,
    inner_hairline: Color,
    tonal_badge_bg: Color,
    keycap_bg: Color,
    keycap_border: Color,
    keycap_ink: Color,
    ink: Color,
    muted: Color,
    sub_ink: Color,
    ink_3: Color,
    accent: Color,
    tag_bg: Color,
    tag_border: Color,
    tag_ink: Color,
    divider: Color,
    tick: Color,
    watermark: Color,
    footer_wordmark: Color,
}

impl Palette {
    fn for_appearance(appearance: HelpAppearance, has_background: bool) -> Self {
        match appearance {
            HelpAppearance::Light => Self {
                hero_dissolve_bg: Color::rgb(243, 243, 240),
                sheet_top: if has_background {
                    Color::rgba(255, 255, 255, 234)
                } else {
                    Color::rgb(255, 255, 255)
                },
                sheet_bottom: if has_background {
                    Color::rgba(252, 252, 250, 224)
                } else {
                    Color::rgb(252, 252, 250)
                },
                sheet_border: Color::rgba(17, 18, 20, 22),
                sheet_shadow: Some(Color::rgba(0, 0, 0, 9)),
                inner_hairline: Color::rgba(17, 18, 20, 18),
                tonal_badge_bg: Color::rgba(17, 18, 20, 12),
                keycap_bg: Color::rgba(17, 18, 20, 9),
                keycap_border: Color::rgba(17, 18, 20, 26),
                keycap_ink: Color::rgb(17, 18, 20),
                ink: Color::rgb(17, 18, 20),
                muted: if has_background {
                    Color::rgb(54, 56, 62)
                } else {
                    Color::rgb(96, 98, 106)
                },
                sub_ink: if has_background {
                    Color::rgb(72, 74, 80)
                } else {
                    Color::rgb(106, 108, 116)
                },
                ink_3: if has_background {
                    Color::rgb(88, 90, 96)
                } else {
                    Color::rgb(142, 144, 152)
                },
                accent: Color::rgb(172, 124, 32),
                tag_bg: Color::rgba(17, 18, 20, 10),
                tag_border: Color::rgba(17, 18, 20, 32),
                tag_ink: Color::rgb(17, 18, 20),
                divider: Color::rgba(17, 18, 20, 22),
                tick: Color::rgba(17, 18, 20, 42),
                watermark: Color::rgba(17, 18, 20, 11),
                footer_wordmark: Color::rgba(17, 18, 20, 178),
            },
            HelpAppearance::Dark => Self {
                hero_dissolve_bg: Color::rgb(12, 13, 15),
                sheet_top: if has_background {
                    Color::rgba(18, 19, 23, 210)
                } else {
                    Color::rgb(26, 27, 32)
                },
                sheet_bottom: if has_background {
                    Color::rgba(11, 12, 15, 202)
                } else {
                    Color::rgb(19, 20, 24)
                },
                sheet_border: if has_background {
                    Color::rgba(255, 255, 255, 28)
                } else {
                    Color::rgba(255, 255, 255, 20)
                },
                sheet_shadow: None,
                inner_hairline: Color::rgba(255, 255, 255, 16),
                tonal_badge_bg: Color::rgba(255, 255, 255, 16),
                keycap_bg: Color::rgba(255, 255, 255, 14),
                keycap_border: Color::rgba(255, 255, 255, 34),
                keycap_ink: Color::rgb(245, 245, 247),
                ink: Color::rgb(245, 245, 247),
                muted: if has_background {
                    Color::rgb(198, 200, 206)
                } else {
                    Color::rgb(142, 144, 152)
                },
                sub_ink: if has_background {
                    Color::rgb(176, 178, 186)
                } else {
                    Color::rgb(148, 150, 158)
                },
                ink_3: if has_background {
                    Color::rgb(156, 158, 166)
                } else {
                    Color::rgb(96, 98, 106)
                },
                accent: Color::rgb(232, 197, 110),
                tag_bg: Color::rgba(255, 255, 255, 12),
                tag_border: Color::rgba(255, 255, 255, 42),
                tag_ink: Color::rgb(236, 236, 240),
                divider: Color::rgba(255, 255, 255, 22),
                tick: Color::rgba(255, 255, 255, 44),
                watermark: Color::rgba(255, 255, 255, 11),
                footer_wordmark: Color::rgba(245, 245, 247, 192),
            },
        }
    }
}

struct PlannedSection {
    section_index: usize,
    y: f32,
    body_height: f32,
    item_count: usize,
    cols: u8,
}

struct LayoutPlan {
    width: u32,
    panel_width: f32,
    sections: Vec<PlannedSection>,
    notes_y: Option<f32>,
    note_count: usize,
    has_footer: bool,
    footer_y: f32,
    height: u32,
}

impl LayoutPlan {
    fn new(card: &HelpCard) -> Self {
        let mut planned_raw = Vec::new();
        let mut remaining_items = MAX_TOTAL_ITEMS;
        let mut max_cols = 1_u8;

        for (index, section) in card.sections.iter().enumerate() {
            if planned_raw.len() >= MAX_SECTIONS || remaining_items == 0 {
                break;
            }
            if section.items.is_empty() {
                continue;
            }
            let item_count = section.items.len().min(remaining_items);
            remaining_items -= item_count;
            let cols = section.columns.resolve(item_count);
            max_cols = max_cols.max(cols);
            planned_raw.push((index, item_count, cols));
        }

        let width = if max_cols >= 3 {
            WIDE_WIDTH
        } else {
            STANDARD_WIDTH
        };
        let panel_width = width as f32 - MARGIN * 2.0;

        let mut cursor = HERO_HEIGHT + px(16.0);
        let mut sections = Vec::with_capacity(planned_raw.len());
        for (section_index, item_count, cols) in planned_raw {
            let y = cursor;
            cursor += SECTION_HEADER_HEIGHT;
            let body_height = match cols {
                1 => item_count as f32 * SINGLE_ROW_HEIGHT,
                2 => item_count.div_ceil(2) as f32 * DOUBLE_ROW_HEIGHT,
                n => item_count.div_ceil(usize::from(n)) as f32 * GRID_ROW_HEIGHT,
            };
            cursor += body_height + SECTION_GAP;
            sections.push(PlannedSection {
                section_index,
                y,
                body_height,
                item_count,
                cols,
            });
        }

        let note_count = card.notes.len().min(MAX_NOTES);
        let notes_y = if note_count > 0 {
            let y = cursor - px(4.0);
            cursor = y + note_count as f32 * px(26.0) + px(16.0);
            Some(y)
        } else {
            None
        };

        let has_footer_text = card
            .footer
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        let has_footer = has_footer_text || card.footer_logo.is_some();
        let footer_y = cursor + px(16.0);
        let total_height = if has_footer {
            footer_y + px(48.0)
        } else {
            cursor + px(24.0)
        };

        Self {
            width,
            panel_width,
            sections,
            notes_y,
            note_count,
            has_footer,
            footer_y,
            height: total_height.ceil() as u32,
        }
    }
}

fn draw_ambient_canvas_gradient(
    canvas: &mut NuonoCanvas,
    appearance: HelpAppearance,
    palette: &Palette,
) {
    let w = canvas.width() as f32;
    let h = canvas.height() as f32;
    let rect = Rect::new(0.0, 0.0, w, h);
    let gradient = match appearance {
        HelpAppearance::Dark => LinearGradient::new(Point::new(0.0, 0.0), Point::new(0.0, h))
            .stop(0.0, Color::rgb(15, 16, 19))
            .stop(1.0, Color::rgb(10, 11, 13)),
        HelpAppearance::Light => LinearGradient::new(Point::new(0.0, 0.0), Point::new(0.0, h))
            .stop(0.0, Color::rgb(245, 245, 242))
            .stop(1.0, Color::rgb(238, 238, 234)),
    };
    canvas.fill_linear_gradient(rect, Radius::ZERO, &gradient);

    // 鹰角/瑞士平面极细定位十字准星（1px 物理细线）。
    let inset = px(20.0);
    let half = px(5.0);
    draw_crosshair(canvas, inset, inset, half, palette.tick);
    draw_crosshair(canvas, w - inset, inset, half, palette.tick);
    draw_crosshair(canvas, inset, h - inset, half, palette.tick);
    draw_crosshair(canvas, w - inset, h - inset, half, palette.tick);
}

fn draw_crosshair(canvas: &mut NuonoCanvas, cx: f32, cy: f32, half: f32, color: Color) {
    canvas.stroke_line(
        Point::new(cx - half, cy),
        Point::new(cx + half, cy),
        Stroke::new(1.0, color),
    );
    canvas.stroke_line(
        Point::new(cx, cy - half),
        Point::new(cx, cy + half),
        Stroke::new(1.0, color),
    );
}

fn draw_background_image(
    canvas: &mut NuonoCanvas,
    bytes: &[u8],
    appearance: HelpAppearance,
    blur: u8,
) -> bool {
    let Ok(decoded) = Image::decode(bytes) else {
        return false;
    };
    let radius = blur.min(super::MAX_HELP_BACKGROUND_BLUR);
    if radius > 0 {
        // 先在 1x 尺寸做高斯模糊再平滑放大至 2x，视觉完全柔和且耗时仅为全尺寸模糊的 1/4。
        let half_w = (canvas.width() / SCALE_U32).max(1);
        let half_h = (canvas.height() / SCALE_U32).max(1);
        let Ok(small) = decoded.resize_fit(half_w, half_h, FitMode::Cover, ResizeFilter::Bilinear)
        else {
            return false;
        };
        let Ok(mut scratch) = NuonoCanvas::new(half_w, half_h, Color::rgb(12, 13, 15)) else {
            return false;
        };
        scratch.paste(&small, 0, 0);
        let _ = scratch.blur(u32::from(radius));
        let Ok(upscaled) = scratch.into_image().resize_fit(
            canvas.width(),
            canvas.height(),
            FitMode::Cover,
            ResizeFilter::Bilinear,
        ) else {
            return false;
        };
        canvas.paste(&upscaled, 0, 0);
    } else {
        let Ok(resized) = decoded.resize_fit(
            canvas.width(),
            canvas.height(),
            FitMode::Cover,
            ResizeFilter::Lanczos3,
        ) else {
            return false;
        };
        canvas.paste(&resized, 0, 0);
    }

    // 纯中性无色偏遮罩，不污染原图色调。
    let scrim = match appearance {
        HelpAppearance::Light => Color::rgba(246, 246, 243, 128),
        HelpAppearance::Dark => Color::rgba(10, 11, 13, 112),
    };
    canvas.fill_rect(
        Rect::new(0.0, 0.0, canvas.width() as f32, canvas.height() as f32),
        scrim,
    );
    true
}

fn draw_hero_header(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    card: &HelpCard,
    plan: &LayoutPlan,
    palette: &Palette,
    has_background: bool,
) {
    let hero_rect = Rect::new(0.0, 0.0, plan.width as f32, HERO_HEIGHT);
    let mut has_custom_banner = false;

    if let Some(banner_bytes) = card.banner.as_deref()
        && let Ok(decoded) = Image::decode(banner_bytes)
        && let Ok(resized) = decoded.resize_fit(
            plan.width,
            HERO_HEIGHT.round() as u32,
            FitMode::Cover,
            ResizeFilter::Lanczos3,
        )
    {
        canvas.paste(&resized, 0, 0);
        has_custom_banner = true;
    }

    let dark_hero_text = has_custom_banner || card.appearance == HelpAppearance::Dark;
    if has_custom_banner {
        let horizontal_scrim =
            LinearGradient::new(Point::new(0.0, 0.0), Point::new(plan.width as f32, 0.0))
                .stop(0.0, Color::rgba(10, 11, 13, 214))
                .stop(0.50, Color::rgba(10, 11, 13, 136))
                .stop(1.0, Color::rgba(10, 11, 13, 32));
        canvas.fill_linear_gradient(hero_rect, Radius::ZERO, &horizontal_scrim);

        let base = palette.hero_dissolve_bg;
        let bottom_fade = LinearGradient::new(Point::new(0.0, 0.0), Point::new(0.0, HERO_HEIGHT))
            .stop(0.0, Color::rgba(base.r, base.g, base.b, 0))
            .stop(0.62, Color::rgba(base.r, base.g, base.b, 0))
            .stop(
                1.0,
                if has_background {
                    Color::rgba(base.r, base.g, base.b, 148)
                } else {
                    base
                },
            );
        canvas.fill_linear_gradient(hero_rect, Radius::ZERO, &bottom_fade);
    } else if !has_background {
        // 默认无图模式：右上角轻印超大品牌暗纹，克制干净且具备辨识度。
        if let Ok(svg) = SvgIcon::from_bytes_padded(NUONO_BRAND_LOGO_SVG, pxu(260), pxu(138), 0.5) {
            canvas.paste_svg_tinted(
                &svg,
                plan.width as i32 - pxu(220) as i32,
                -(pxu(14) as i32),
                palette.watermark,
            );
        }
    } else {
        // 全局背景图模式：顶部加极柔和纵向保护幕。
        let top_veil = if dark_hero_text {
            LinearGradient::new(Point::new(0.0, 0.0), Point::new(0.0, HERO_HEIGHT))
                .stop(0.0, Color::rgba(10, 11, 13, 146))
                .stop(0.70, Color::rgba(10, 11, 13, 56))
                .stop(1.0, Color::rgba(10, 11, 13, 0))
        } else {
            LinearGradient::new(Point::new(0.0, 0.0), Point::new(0.0, HERO_HEIGHT))
                .stop(0.0, Color::rgba(246, 246, 243, 142))
                .stop(0.70, Color::rgba(246, 246, 243, 54))
                .stop(1.0, Color::rgba(246, 246, 243, 0))
        };
        canvas.fill_linear_gradient(hero_rect, Radius::ZERO, &top_veil);
    }

    let title_color = if has_custom_banner {
        Color::rgb(245, 245, 247)
    } else {
        palette.ink
    };
    let subtitle_color = if has_custom_banner {
        Color::rgba(224, 224, 228, 220)
    } else {
        palette.muted
    };

    // 左侧裸放高精品牌标志 + 极细竖向分割线，按 2:1 宽幅给足展示呼吸空间。
    let text_x = if let Some(logo) = card.logo.as_ref() {
        draw_hero_logo_bare(
            canvas,
            MARGIN,
            px(44.0),
            pxu(62),
            pxu(42),
            logo,
            title_color,
        );
        let sep_x = MARGIN + px(76.0);
        canvas.stroke_line(
            Point::new(sep_x, px(44.0)),
            Point::new(sep_x, px(88.0)),
            Stroke::new(1.0, palette.divider),
        );
        MARGIN + px(92.0)
    } else {
        MARGIN
    };

    let has_subtitle = card
        .subtitle
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let title_y = if has_subtitle { px(36.0) } else { px(50.0) };

    // 右侧瑞士平面索引落款。
    let right_edge = plan.width as f32 - MARGIN;
    if !has_custom_banner {
        draw_line_weighted(
            canvas,
            text_ctx,
            right_edge,
            px(44.0),
            px(10.0),
            palette.ink_3,
            "COMMAND INDEX",
            px(140.0),
            TextAnchor::RightTop,
            FontWeight::Bold,
        );
        draw_line(
            canvas,
            text_ctx,
            right_edge,
            px(60.0),
            px(11.0),
            palette.ink_3,
            "nuono",
            px(140.0),
            TextAnchor::RightTop,
        );
    }

    let badge_text = card
        .badge
        .as_deref()
        .map(normalize_single_line)
        .filter(|value| !value.is_empty());
    let badge_reserve = if let Some(badge) = badge_text.as_deref() {
        let style = single_line_style_weighted(
            px(11.5),
            palette.tag_ink,
            px(180.0),
            TextAnchor::LeftTop,
            FontWeight::Bold,
        );
        let measured = text_ctx.measure(badge, &style);
        (measured.width + px(18.0)).clamp(px(52.0), px(180.0)) + px(14.0)
    } else {
        0.0
    };

    let right_reserve = if has_custom_banner { 0.0 } else { px(128.0) };
    let title_max_w = (right_edge - right_reserve - text_x - badge_reserve).max(px(160.0));
    let title_metrics = draw_line_weighted(
        canvas,
        text_ctx,
        text_x,
        title_y,
        px(32.0),
        title_color,
        &card.title,
        title_max_w,
        TextAnchor::LeftTop,
        FontWeight::Bold,
    );

    // 极细线框版本微标（克制通透，不喧宾夺主）。
    if let Some(badge) = badge_text.as_deref() {
        let (t_bg, t_border, t_ink) = if has_custom_banner {
            (
                Color::rgba(255, 255, 255, 18),
                Color::rgba(255, 255, 255, 64),
                Color::rgb(245, 245, 247),
            )
        } else {
            (palette.tag_bg, palette.tag_border, palette.tag_ink)
        };
        let style = single_line_style_weighted(
            px(11.5),
            t_ink,
            px(160.0),
            TextAnchor::CenterTop,
            FontWeight::Bold,
        );
        let measured = text_ctx.measure(badge, &style);
        let pill_w = (measured.width + px(18.0)).clamp(px(52.0), px(160.0));
        let pill_x =
            (text_x + title_metrics.width + px(14.0)).min(right_edge - right_reserve - pill_w);
        let pill_y = title_y + px(10.0);
        let pill_rect = Rect::new(pill_x, pill_y, pill_w, px(22.0));
        canvas.fill_rounded_rect(pill_rect, Radius::uniform(px(5.0)), t_bg);
        canvas.stroke_rounded_rect(
            pill_rect,
            Radius::uniform(px(5.0)),
            Stroke::new(1.0, t_border),
        );
        draw_line_weighted(
            canvas,
            text_ctx,
            pill_x + pill_w / 2.0,
            pill_y + px(4.0),
            px(11.5),
            t_ink,
            badge,
            pill_w - px(10.0),
            TextAnchor::CenterTop,
            FontWeight::Bold,
        );
    }

    if let Some(subtitle) = card
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        draw_line(
            canvas,
            text_ctx,
            text_x,
            title_y + px(44.0),
            px(13.0),
            subtitle_color,
            subtitle,
            (right_edge - right_reserve - text_x).max(px(180.0)),
            TextAnchor::LeftTop,
        );
    }

    // 刊头底部 0.5pt 基准细线 + 香槟金精密锚点。
    let rule_y = HERO_HEIGHT - px(14.0);
    canvas.stroke_line(
        Point::new(MARGIN, rule_y),
        Point::new(MARGIN + plan.panel_width, rule_y),
        Stroke::new(1.0, palette.divider),
    );
    canvas.fill_rect(
        Rect::new(MARGIN, rule_y - px(1.0), px(22.0), px(2.5)),
        palette.accent,
    );
}

fn draw_hero_logo_bare(
    canvas: &mut NuonoCanvas,
    x: f32,
    y: f32,
    width: u32,
    height: u32,
    logo: &HelpIcon,
    tint: Color,
) {
    let bytes = logo.bytes();
    if bytes.is_empty() || bytes.len() > super::MAX_HELP_ICON_BYTES {
        return;
    }
    match logo.kind() {
        HelpIconKind::SvgMonochrome(_) => {
            if let Ok(svg) = SvgIcon::from_bytes_padded(bytes, width, height, px(1.0)) {
                canvas.paste_svg_tinted(&svg, x.round() as i32, y.round() as i32, tint);
            }
        }
        HelpIconKind::SvgOriginal(_) => {
            if let Ok(svg) = SvgIcon::from_bytes_padded(bytes, width, height, px(1.0)) {
                canvas.paste_svg(&svg, x.round() as i32, y.round() as i32);
            }
        }
        HelpIconKind::Raster(_) => {
            if let Ok(decoded) = Image::decode(bytes) {
                let side = width.min(height);
                let offset_x = ((width - side) / 2) as i32;
                let _ = canvas.paste_circle(
                    &decoded,
                    x.round() as i32 + offset_x,
                    y.round() as i32,
                    side,
                );
            }
        }
    }
}

fn draw_section_header(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    y: f32,
    panel_width: f32,
    section_num: usize,
    section: &HelpSection,
    palette: &Palette,
) {
    // 瑞士平面香槟金序号 + 斜杠排版（去生硬白砖块）。
    let idx_label = format!("{section_num:02}");
    let idx_metrics = draw_line_weighted(
        canvas,
        text_ctx,
        MARGIN,
        y + px(3.5),
        px(13.0),
        palette.accent,
        &idx_label,
        px(36.0),
        TextAnchor::LeftTop,
        FontWeight::Bold,
    );
    draw_line(
        canvas,
        text_ctx,
        MARGIN + idx_metrics.width + px(6.0),
        y + px(3.0),
        px(13.0),
        palette.ink_3,
        "/",
        px(16.0),
        TextAnchor::LeftTop,
    );

    let title_x = MARGIN + idx_metrics.width + px(20.0);
    let title_text = normalize_single_line(&section.title);
    let title_metrics = draw_line_weighted(
        canvas,
        text_ctx,
        title_x,
        y,
        px(17.5),
        palette.ink,
        &title_text,
        px(360.0),
        TextAnchor::LeftTop,
        FontWeight::Bold,
    );
    if let Some(subtitle) = section
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let right_edge = MARGIN + panel_width;
        let max_w =
            (panel_width - (title_x - MARGIN) - title_metrics.width - px(16.0)).max(px(100.0));
        draw_line(
            canvas,
            text_ctx,
            right_edge,
            y + px(4.5),
            px(12.0),
            palette.muted,
            subtitle,
            max_w,
            TextAnchor::RightTop,
        );
    }
}

fn draw_section_sheet(canvas: &mut NuonoCanvas, rect: Rect, palette: &Palette) {
    let r = Radius::uniform(SHEET_RADIUS);
    if let Some(shadow) = palette.sheet_shadow {
        canvas.fill_rounded_rect(
            Rect::new(rect.x, rect.y + px(4.0), rect.width, rect.height),
            r,
            shadow,
        );
    }
    let surface_grad = LinearGradient::new(
        Point::new(rect.x, rect.y),
        Point::new(rect.x, rect.y + rect.height),
    )
    .stop(0.0, palette.sheet_top)
    .stop(1.0, palette.sheet_bottom);
    canvas.fill_linear_gradient(rect, r, &surface_grad);
    canvas.stroke_rounded_rect(rect, r, Stroke::new(1.0, palette.sheet_border));
}

fn draw_double_cell(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    width: f32,
    item: &HelpItem,
    palette: &Palette,
) {
    // 裸放高清矢量图标（无多余内嵌方框），统一 24×24 视觉网格保证线宽一致。
    let icon_size = pxu(23);
    let icon_x = x + px(24.0);
    let icon_y = y + (DOUBLE_ROW_HEIGHT - icon_size as f32) / 2.0;
    draw_clean_icon(
        canvas,
        text_ctx,
        icon_x,
        icon_y,
        icon_size,
        item.icon.as_ref(),
        &item.title,
        palette,
        false,
    );

    let content_x = icon_x + icon_size as f32 + px(18.0);
    let content_right = x + width - px(22.0);
    let content_w = (content_right - content_x).max(px(80.0));

    let trigger = item.trigger.trim();
    let secondary = if !trigger.is_empty() {
        Some(trigger)
    } else {
        item.description
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let title_y = if secondary.is_some() {
        y + px(16.0)
    } else {
        y + px(26.0)
    };

    draw_line_weighted(
        canvas,
        text_ctx,
        content_x,
        title_y,
        px(15.5),
        palette.ink,
        &item.title,
        content_w,
        TextAnchor::LeftTop,
        FontWeight::Bold,
    );

    if let Some(sub) = secondary {
        draw_line(
            canvas,
            text_ctx,
            content_x,
            y + px(40.0),
            px(12.0),
            palette.sub_ink,
            sub,
            content_w,
            TextAnchor::LeftTop,
        );
    }
}

fn draw_grid_cell(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    width: f32,
    item: &HelpItem,
    palette: &Palette,
) {
    let icon_size = if width >= px(240.0) { pxu(22) } else { pxu(18) };
    let icon_x = x + px(16.0);
    let icon_y = y + (GRID_ROW_HEIGHT - icon_size as f32) / 2.0;
    draw_clean_icon(
        canvas,
        text_ctx,
        icon_x,
        icon_y,
        icon_size,
        item.icon.as_ref(),
        &item.title,
        palette,
        false,
    );

    let content_x = icon_x + icon_size as f32 + px(12.0);
    let content_right = x + width - px(14.0);
    let content_w = (content_right - content_x).max(px(52.0));
    let trigger = item.trigger.trim();
    let title_y = if trigger.is_empty() {
        y + px(24.0)
    } else {
        y + px(14.0)
    };

    draw_line_weighted(
        canvas,
        text_ctx,
        content_x,
        title_y,
        if width >= px(240.0) {
            px(14.5)
        } else {
            px(13.5)
        },
        palette.ink,
        &item.title,
        content_w,
        TextAnchor::LeftTop,
        FontWeight::Bold,
    );

    if !trigger.is_empty() {
        draw_line(
            canvas,
            text_ctx,
            content_x,
            y + px(38.0),
            if width >= px(240.0) {
                px(11.5)
            } else {
                px(11.0)
            },
            palette.sub_ink,
            trigger,
            content_w,
            TextAnchor::LeftTop,
        );
    }
}

fn draw_single_row(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    width: f32,
    item: &HelpItem,
    palette: &Palette,
) {
    let icon_size = pxu(44);
    let icon_x = x + px(22.0);
    let icon_y = y + (SINGLE_ROW_HEIGHT - icon_size as f32) / 2.0;
    draw_clean_icon(
        canvas,
        text_ctx,
        icon_x,
        icon_y,
        icon_size,
        item.icon.as_ref(),
        &item.title,
        palette,
        true,
    );

    let content_x = icon_x + icon_size as f32 + px(18.0);
    let right_edge = x + width - px(24.0);
    let trigger = item.trigger.trim();

    let keycap_reserve = if !trigger.is_empty() {
        let kw = draw_trigger_keycap_right(
            canvas,
            text_ctx,
            right_edge,
            y + (SINGLE_ROW_HEIGHT - px(28.0)) / 2.0,
            px(200.0),
            trigger,
            px(12.5),
            palette,
        );
        kw + px(18.0)
    } else {
        0.0
    };

    let content_w = (right_edge - keycap_reserve - content_x).max(px(120.0));
    let has_desc = item
        .description
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let top_y = if has_desc { y + px(18.0) } else { y + px(29.0) };

    draw_line_weighted(
        canvas,
        text_ctx,
        content_x,
        top_y,
        px(17.0),
        palette.ink,
        &item.title,
        content_w,
        TextAnchor::LeftTop,
        FontWeight::Bold,
    );

    if let Some(desc) = item
        .description
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        draw_line(
            canvas,
            text_ctx,
            content_x,
            y + px(46.0),
            px(12.5),
            palette.muted,
            desc,
            content_w,
            TextAnchor::LeftTop,
        );
    }
}

fn draw_footer(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    card: &HelpCard,
    plan: &LayoutPlan,
    palette: &Palette,
) {
    let footer_text = card
        .footer
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    canvas.stroke_line(
        Point::new(MARGIN, plan.footer_y - px(16.0)),
        Point::new(MARGIN + plan.panel_width, plan.footer_y - px(16.0)),
        Stroke::new(1.0, palette.divider),
    );

    let mut has_logo = false;
    if let Some(logo) = card.footer_logo.as_ref() {
        let logo_x = if footer_text.is_some() {
            (plan.width as f32 - MARGIN - FOOTER_WORDMARK_W as f32).round() as i32
        } else {
            ((plan.width as f32 - FOOTER_WORDMARK_W as f32) / 2.0).round() as i32
        };
        let logo_y = plan.footer_y.round() as i32;
        has_logo = draw_footer_logo(
            canvas,
            logo_x,
            logo_y,
            FOOTER_WORDMARK_W,
            FOOTER_WORDMARK_H,
            logo,
            palette.footer_wordmark,
        );
    }

    if let Some(footer) = footer_text {
        if has_logo {
            draw_line(
                canvas,
                text_ctx,
                MARGIN,
                plan.footer_y + px(1.0),
                px(12.5),
                palette.muted,
                footer,
                (plan.panel_width - FOOTER_WORDMARK_W as f32 - px(24.0)).max(px(120.0)),
                TextAnchor::LeftTop,
            );
        } else {
            draw_line(
                canvas,
                text_ctx,
                plan.width as f32 / 2.0,
                plan.footer_y + px(1.0),
                px(12.5),
                palette.muted,
                footer,
                plan.panel_width,
                TextAnchor::CenterTop,
            );
        }
    }
}

fn draw_footer_logo(
    canvas: &mut NuonoCanvas,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    logo: &HelpIcon,
    tint: Color,
) -> bool {
    let bytes = logo.bytes();
    if bytes.is_empty() || bytes.len() > super::MAX_HELP_ICON_BYTES {
        return false;
    }
    match logo.kind() {
        HelpIconKind::SvgMonochrome(_) => {
            let Ok(svg) = SvgIcon::from_bytes(bytes, width, height) else {
                return false;
            };
            canvas.paste_svg_tinted(&svg, x, y, tint);
            true
        }
        HelpIconKind::SvgOriginal(_) => {
            let Ok(svg) = SvgIcon::from_bytes(bytes, width, height) else {
                return false;
            };
            canvas.paste_svg(&svg, x, y);
            true
        }
        HelpIconKind::Raster(_) => {
            let Ok(decoded) = Image::decode(bytes) else {
                return false;
            };
            let Ok(resized) =
                decoded.resize_fit(width, height, FitMode::Contain, ResizeFilter::Lanczos3)
            else {
                return false;
            };
            canvas.paste(&resized, x, y);
            true
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "右对齐指令键帽绘制参数直白对应位置、尺寸与调色板"
)]
fn draw_trigger_keycap_right(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    right_x: f32,
    y: f32,
    max_width: f32,
    trigger: &str,
    font_size: f32,
    palette: &Palette,
) -> f32 {
    let text = normalize_single_line(trigger);
    let max_text_w = (max_width - px(22.0)).max(px(36.0));
    let style = single_line_style_weighted(
        font_size,
        palette.keycap_ink,
        max_text_w,
        TextAnchor::CenterTop,
        FontWeight::Bold,
    );
    let measured = text_ctx.measure(&text, &style);
    let keycap_w = (measured.width + px(24.0)).clamp(px(56.0), max_width.max(px(56.0)));
    let keycap_x = right_x - keycap_w;
    let keycap_rect = Rect::new(keycap_x, y, keycap_w, px(28.0));
    let r = Radius::uniform(px(6.0));
    canvas.fill_rounded_rect(keycap_rect, r, palette.keycap_bg);
    canvas.stroke_rounded_rect(keycap_rect, r, Stroke::new(1.0, palette.keycap_border));
    draw_line_weighted(
        canvas,
        text_ctx,
        keycap_x + keycap_w / 2.0,
        y + px(5.5),
        font_size,
        palette.keycap_ink,
        &text,
        keycap_w - px(14.0),
        TextAnchor::CenterTop,
        FontWeight::Bold,
    );
    keycap_w
}

#[expect(
    clippy::too_many_arguments,
    reason = "精简图标绘制参数直白对应坐标、尺寸、图标、是否使用柔和底托与调色板"
)]
fn draw_clean_icon(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    size: u32,
    icon: Option<&HelpIcon>,
    fallback_title: &str,
    palette: &Palette,
    tonal_backing: bool,
) {
    let rect = Rect::new(x, y, size as f32, size as f32);
    let r = Radius::uniform(px(10.0));

    if let Some(icon) = icon {
        let bytes = icon.bytes();
        if !bytes.is_empty() && bytes.len() <= super::MAX_HELP_ICON_BYTES {
            match icon.kind() {
                HelpIconKind::SvgMonochrome(_) => {
                    if tonal_backing {
                        canvas.fill_rounded_rect(rect, r, palette.tonal_badge_bg);
                    }
                    let inner = if tonal_backing {
                        ((size as f32) * 0.52).round().max(px(16.0)) as u32
                    } else {
                        size
                    };
                    if let Ok(svg) = SvgIcon::from_viewbox_padded(bytes, inner, inner, px(1.0)) {
                        let offset = ((size.saturating_sub(inner)) / 2) as i32;
                        canvas.paste_svg_tinted(
                            &svg,
                            x.round() as i32 + offset,
                            y.round() as i32 + offset,
                            if tonal_backing {
                                palette.ink
                            } else {
                                palette.muted
                            },
                        );
                        return;
                    }
                }
                HelpIconKind::SvgOriginal(_) => {
                    if let Ok(svg) = SvgIcon::from_viewbox_padded(bytes, size, size, px(0.5)) {
                        canvas.paste_svg(&svg, x.round() as i32, y.round() as i32);
                        return;
                    }
                }
                HelpIconKind::Raster(_) => {
                    if let Ok(decoded) = Image::decode(bytes)
                        && canvas
                            .paste_circle(&decoded, x.round() as i32, y.round() as i32, size)
                            .is_ok()
                    {
                        return;
                    }
                }
            }
        }
    }

    // 无边框柔和单色底托 + 首字（无冗余描边盒）。
    canvas.fill_rounded_rect(rect, r, palette.tonal_badge_bg);
    let glyph = fallback_monogram(fallback_title);
    let font_size = (size as f32 * 0.44).round();
    let text_y = y + (size as f32 - font_size * 1.2) / 2.0;
    draw_line_weighted(
        canvas,
        text_ctx,
        x + size as f32 / 2.0,
        text_y,
        font_size,
        palette.ink,
        &glyph,
        size as f32 - px(6.0),
        TextAnchor::CenterTop,
        FontWeight::Bold,
    );
}

fn fallback_monogram(title: &str) -> String {
    title
        .trim()
        .chars()
        .find(|ch| !ch.is_whitespace() && !ch.is_control())
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_owned())
}

fn single_line_style_weighted(
    font_size: f32,
    color: Color,
    max_width: f32,
    anchor: TextAnchor,
    weight: FontWeight,
) -> TextStyle {
    TextStyle::new(font_size, color)
        .weight(weight)
        .line_height(font_size * 1.25)
        .max_width(max_width.max(1.0))
        .anchor(anchor)
        .overflow(TextOverflow::Ellipsis { max_lines: 1 })
}

#[expect(
    clippy::too_many_arguments,
    reason = "单行文字绘制辅助函数与坐标/字号/颜色/最大宽度一一对应，保持调用侧直观简洁"
)]
fn draw_line(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    font_size: f32,
    color: Color,
    text: &str,
    max_width: f32,
    anchor: TextAnchor,
) -> nuono_canvas::TextMetrics {
    draw_line_weighted(
        canvas,
        text_ctx,
        x,
        y,
        font_size,
        color,
        text,
        max_width,
        anchor,
        FontWeight::Regular,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "带字重的单行文字绘制辅助函数与坐标/字号/字重/颜色/对齐一一对应"
)]
fn draw_line_weighted(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    font_size: f32,
    color: Color,
    text: &str,
    max_width: f32,
    anchor: TextAnchor,
    weight: FontWeight,
) -> nuono_canvas::TextMetrics {
    let cleaned = normalize_single_line(text);
    let style = single_line_style_weighted(font_size, color, max_width, anchor, weight);
    canvas.draw_text_with_context(text_ctx, &cleaned, x, y, &style)
}

fn normalize_single_line(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::help::{HelpColumns, HelpTheme, NUONO_BRAND_LOGO_SVG, NUONO_BRAND_WORDMARK_SVG};

    const SAMPLE_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="9" fill="#000"/></svg>"##;

    fn sample_png_bytes() -> Vec<u8> {
        let mut icon = NuonoCanvas::new(64, 64, Color::rgb(12, 164, 157)).unwrap();
        icon.fill_circle(32.0, 32.0, 20.0, Color::rgb(255, 255, 255));
        icon.encode_png().unwrap()
    }

    #[test]
    fn renders_level1_and_level2_cards_with_svg_raster_and_fallback_icons() {
        let card = HelpCard::new("Nuono 帮助")
            .subtitle("发送下方对应指令即可进入插件详细菜单")
            .badge("v0.0.26")
            .logo(HelpIcon::svg(NUONO_BRAND_LOGO_SVG))
            .footer_logo(HelpIcon::svg(NUONO_BRAND_WORDMARK_SVG))
            .section(
                HelpSection::new("已启用插件")
                    .subtitle("一级功能入口")
                    .item(
                        HelpItem::new("ww帮助", "鸣潮助手")
                            .description("角色面板、抽卡记录与深塔战绩")
                            .tag("游戏")
                            .icon(HelpIcon::svg(SAMPLE_SVG)),
                    )
                    .item(
                        HelpItem::new("yh帮助", "原核工具")
                            .description("战绩查询与配装速查")
                            .tag("工具")
                            .icon(HelpIcon::image_bytes(sample_png_bytes())),
                    )
                    .item(
                        HelpItem::new("今日帮助", "今日系列")
                            .description("鹿打卡与今日吃什么")
                            .icon(HelpIcon::svg_color(SAMPLE_SVG)),
                    )
                    .item(
                        HelpItem::new("坏图标测试", "损坏图标兜底")
                            .description("无效图标字节不应中断整张帮助图")
                            .icon(HelpIcon::svg(b"not-valid-svg")),
                    ),
            )
            .section(
                HelpSection::new("系统基础指令")
                    .columns(HelpColumns::Single)
                    .item(
                        HelpItem::new("nuono 状态", "运行状态")
                            .description("查看 Nuono 图片状态卡与插件公开统计"),
                    ),
            )
            .note("发送「ww帮助」「yh帮助」可打开对应插件的二级菜单。")
            .footer("发送「nuono 帮助 插件名」可速查该插件指令");

        let image = render_help_card(&card).unwrap();
        assert_eq!(image.width(), STANDARD_WIDTH);
        assert!(image.height() > 450);
        // 直角外框：所有像素（含四个角）均保持完全不透明，确保 JPEG/WebP 编码无白角。
        assert!(
            image
                .to_rgba8()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 255)
        );
    }

    #[test]
    fn renders_dark_theme_banner_blurred_bg_5col_grid_and_hits_fingerprint_cache() {
        clear_help_card_cache();
        let art = sample_png_bytes();
        let mut section = HelpSection::new("高频指令").columns(HelpColumns::Grid(5));
        for i in 1..=25 {
            section = section.item(
                HelpItem::new(format!("ww指令{i}"), format!("功能{i}"))
                    .description("高密度网格测试描述")
                    .icon(HelpIcon::svg(SAMPLE_SVG)),
            );
        }
        let card = HelpCard::new("鸣潮助手")
            .subtitle("遗音扶剑 荡梦而歌")
            .badge("前缀 ww")
            .logo(HelpIcon::svg(NUONO_BRAND_LOGO_SVG))
            .footer_logo(HelpIcon::svg(NUONO_BRAND_WORDMARK_SVG))
            .theme(HelpTheme::teal())
            .appearance(HelpAppearance::Dark)
            .banner_bytes(art.clone())
            .background_bytes(art)
            .background_blur(0)
            .section(section)
            .footer("鸣潮助手 · 暗夜毛玻璃 5 列高密度样板");

        let settings = ImageOutputSettings::default();
        let first = encode_help_card_cached(&card, &settings).unwrap();
        let second = encode_help_card_cached(&card, &settings).unwrap();
        assert_eq!(first, second);
        assert!(
            Arc::ptr_eq(&first, &second),
            "命中帮助卡缓存应零拷贝复用同一份字节切片"
        );

        let decoded = Image::decode(&first).unwrap();
        assert_eq!(decoded.width(), WIDE_WIDTH);
        assert!(
            decoded.height() < pxu(1000),
            "5 列排 25 条应保持紧凑高度: {}",
            decoded.height()
        );
    }

    #[test]
    fn layout_plan_bounds_untrusted_section_and_item_counts() {
        let mut card = HelpCard::new("超大测试");
        for i in 0..100 {
            let mut section = HelpSection::new(format!("分组 {i}"));
            for j in 0..100 {
                section = section.item(HelpItem::new(format!("cmd{j}"), format!("条目 {j}")));
            }
            card = card.section(section);
        }
        for i in 0..50 {
            card = card.note(format!("提示 {i}"));
        }
        let plan = LayoutPlan::new(&card);
        let total_items: usize = plan.sections.iter().map(|s| s.item_count).sum();
        assert!(plan.sections.len() <= MAX_SECTIONS);
        assert_eq!(total_items, MAX_TOTAL_ITEMS);
        assert_eq!(plan.note_count, MAX_NOTES);
        assert!(plan.height < pxu(9000));
    }

    #[test]
    #[ignore = "writes simulated help card visual review PNGs when explicitly requested"]
    fn write_simulated_help_preview() {
        let dir = std::env::var("NUONO_HELP_PREVIEW_DIR").expect("NUONO_HELP_PREVIEW_DIR");
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();

        let icon_help: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9.5"/><path d="M9.1 9a3 3 0 0 1 5.8 1c0 2-2.9 2.6-2.9 3.8"/><path d="M12 17.2h.01"/></svg>"##;
        let icon_status: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M22 12h-3.5l-2.6 8-5.8-16-2.6 8H2"/></svg>"##;
        let icon_clear: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 6h17"/><path d="M18.5 6v13a2 2 0 0 1-2 2h-9a2 2 0 0 1-2-2V6"/><path d="M8.5 6V4.5a1.5 1.5 0 0 1 1.5-1.5h4a1.5 1.5 0 0 1 1.5 1.5V6"/><path d="M10 10.5v6"/><path d="M14 10.5v6"/></svg>"##;
        let icon_bind: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M10 13a5 5 0 0 0 7.54.54l2.5-2.5a5 5 0 0 0-7.07-7.07l-1.5 1.5"/><path d="M14 11a5 5 0 0 0-7.54-.54l-2.5 2.5a5 5 0 0 0 7.07 7.07l1.5-1.5"/></svg>"##;
        let icon_account: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="8" r="4.25"/><path d="M20 20.5a8 8 0 0 0-16 0"/></svg>"##;
        let icon_restart: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M20.5 12a8.5 8.5 0 1 1-8.5-8.5c2.4 0 4.6.96 6.2 2.55L20.5 8.3"/><path d="M20.5 3.5v4.8h-4.8"/></svg>"##;
        let icon_update: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M20.5 15.5v3a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2v-3"/><path d="M7.5 10.5 12 15l4.5-4.5"/><path d="M12 15V3.5"/></svg>"##;

        let plugin_icon = std::env::var("NUONO_HELP_PREVIEW_PLUGIN_ICON")
            .ok()
            .and_then(|p| std::fs::read(p).ok());

        let custom_bg = std::env::var("NUONO_HELP_PREVIEW_BG")
            .ok()
            .and_then(|p| std::fs::read(p).ok());
        let custom_blur = std::env::var("NUONO_HELP_PREVIEW_BLUR")
            .ok()
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(crate::help::DEFAULT_HELP_BACKGROUND_BLUR);

        let build_plugin_item = || {
            let mut item = HelpItem::new("url帮助", "LinkShowNN")
                .description("多平台链接解析、图文卡片渲染与音视频下载插件")
                .tag("工具");
            if let Some(svg) = plugin_icon.as_ref() {
                item = item.icon(HelpIcon::svg_color_bytes(svg.clone()));
            }
            item
        };

        let build_admin = |appearance: HelpAppearance| {
            let mut card = HelpCard::new("nuono 帮助")
                .subtitle("发送插件对应指令即可进入二级功能菜单")
                .badge("v0.0.27")
                .theme(HelpTheme::nuono())
                .appearance(appearance)
                .background_blur(custom_blur)
                .logo(HelpIcon::svg(NUONO_BRAND_LOGO_SVG))
                .footer_logo(HelpIcon::svg(NUONO_BRAND_WORDMARK_SVG))
                .section(
                    HelpSection::new("已启用插件")
                        .subtitle("发送下方指令进入对应插件菜单")
                        .columns(HelpColumns::Single)
                        .item(build_plugin_item()),
                )
                .section(
                    HelpSection::new("系统指令")
                        .subtitle("nuono 框架内置功能")
                        .columns(HelpColumns::Double)
                        .item(
                            HelpItem::new("nuono 帮助 [插件名]", "系统帮助")
                                .description("查看系统指令与当前可用插件目录")
                                .icon(HelpIcon::svg(icon_help)),
                        )
                        .item(
                            HelpItem::new("nuono 状态", "运行状态")
                                .description("查看系统运行状态卡与插件统计")
                                .tag("管理员")
                                .icon(HelpIcon::svg(icon_status)),
                        )
                        .item(
                            HelpItem::new("nuono 清空", "清空 AI 上下文")
                                .description("清空当前会话的 AI 对话上下文（保留长期记忆）")
                                .tag("群管理员")
                                .icon(HelpIcon::svg(icon_clear)),
                        )
                        .item(
                            HelpItem::new("nuono 绑定 [绑定码 | 确认 | 取消]", "账号绑定")
                                .description("发起或确认跨平台账号绑定")
                                .icon(HelpIcon::svg(icon_bind)),
                        )
                        .item(
                            HelpItem::new("nuono 账号 [解绑 <序号>]", "账号管理")
                                .description("查看已绑定平台或安全解绑指定平台")
                                .icon(HelpIcon::svg(icon_account)),
                        )
                        .item(
                            HelpItem::new("nuono 重启", "重启服务")
                                .description("安全重启 Nuono 服务进程")
                                .tag("管理员")
                                .icon(HelpIcon::svg(icon_restart)),
                        )
                        .item(
                            HelpItem::new("nuono 全部更新", "全部更新")
                                .description("检查并更新框架与已安装扩展")
                                .tag("管理员")
                                .icon(HelpIcon::svg(icon_update)),
                        ),
                );
            if let Some(bg) = custom_bg.clone() {
                card = card.background_bytes(bg);
            }
            card
        };

        let mut member_card = HelpCard::new("nuono 帮助")
            .subtitle("发送插件对应指令即可进入二级功能菜单")
            .badge("v0.0.27")
            .theme(HelpTheme::nuono())
            .appearance(HelpAppearance::Dark)
            .background_blur(custom_blur)
            .logo(HelpIcon::svg(NUONO_BRAND_LOGO_SVG))
            .footer_logo(HelpIcon::svg(NUONO_BRAND_WORDMARK_SVG))
            .section(
                HelpSection::new("已启用插件")
                    .subtitle("发送下方指令进入对应插件菜单")
                    .columns(HelpColumns::Single)
                    .item(
                        HelpItem::new("url帮助", "LinkShowNN")
                            .description("多平台链接解析、图文卡片渲染与音视频下载插件")
                            .tag("工具"),
                    ),
            )
            .section(
                HelpSection::new("系统指令")
                    .subtitle("nuono 框架内置功能")
                    .columns(HelpColumns::Double)
                    .item(
                        HelpItem::new("nuono 帮助 [插件名]", "系统帮助")
                            .description("查看系统指令与当前可用插件目录")
                            .icon(HelpIcon::svg(icon_help)),
                    )
                    .item(
                        HelpItem::new("nuono 绑定 [绑定码 | 确认 | 取消]", "账号绑定")
                            .description("发起或确认跨平台账号绑定")
                            .icon(HelpIcon::svg(icon_bind)),
                    )
                    .item(
                        HelpItem::new("nuono 账号 [解绑 <序号>]", "账号管理")
                            .description("查看已绑定平台或安全解绑指定平台")
                            .icon(HelpIcon::svg(icon_account)),
                    ),
            );
        if let Some(bg) = custom_bg.clone() {
            member_card = member_card.background_bytes(bg);
        }

        render_help_card(&build_admin(HelpAppearance::Dark))
            .unwrap()
            .save(dir.join("help-dark-admin.png"))
            .unwrap();
        render_help_card(&build_admin(HelpAppearance::Light))
            .unwrap()
            .save(dir.join("help-light-admin.png"))
            .unwrap();
        render_help_card(&member_card)
            .unwrap()
            .save(dir.join("help-dark-member.png"))
            .unwrap();
    }

    #[test]
    fn prune_idle_render_caches_releases_text_context_and_rebuilds_on_demand() {
        let card = HelpCard::new("空闲回收验证")
            .subtitle("验证回收后再次渲染依然正常")
            .section(HelpSection::new("基础").item(HelpItem::new("ping", "连通测试")));
        let settings = ImageOutputSettings::default();
        let first = encode_help_card_cached(&card, &settings).unwrap();
        assert!(!first.is_empty());
        assert!(DEFAULT_TEXT_CONTEXT.lock().unwrap().is_some());
        assert!(HELP_CARD_CACHE.lock().unwrap().total_bytes > 0);

        prune_idle_render_caches(Duration::ZERO);
        assert!(DEFAULT_TEXT_CONTEXT.lock().unwrap().is_none());
        assert_eq!(HELP_CARD_CACHE.lock().unwrap().total_bytes, 0);

        let second = encode_help_card_cached(&card, &settings).unwrap();
        assert_eq!(first.as_ref(), second.as_ref());
        assert!(DEFAULT_TEXT_CONTEXT.lock().unwrap().is_some());
    }
}
