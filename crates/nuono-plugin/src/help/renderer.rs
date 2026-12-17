//! 基于 `nuono-canvas` 的通用帮助卡片渲染器、指纹缓存与一键发送助手。
//!
//! 支持浅色 SaaS 与深色毛玻璃双皮肤、自定义顶图 Banner 与模糊背景底图、1~5 列自适应高密度网格、
//! 每条指令独立 SVG/位图图标，以及基于 SHA-256 内容指纹的有界成品缓存。

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use base64::Engine;
use nuono_canvas::{
    Canvas as NuonoCanvas, Color, FitMode, FontBook, Image, LinearGradient, Radius, Rect,
    ResizeFilter, Stroke, SvgIcon, TextAnchor, TextContext, TextOverflow, TextStyle,
};

use super::{HelpAppearance, HelpCard, HelpIcon, HelpIconKind, HelpItem, HelpSection};
use crate::api::button::ButtonOne;
use crate::api::segment::MessageBuilder;
use crate::image_output::ImageOutputSettings;
use crate::{Bot, ImageSource, NuonoError, NuonoResult, PluginContext};

const STANDARD_WIDTH: u32 = 1040;
const WIDE_WIDTH: u32 = 1240;
const MARGIN: f32 = 40.0;
const HEADER_HEIGHT: f32 = 152.0;
const BANNER_HEADER_HEIGHT: f32 = 188.0;
const SECTION_HEADER_HEIGHT: f32 = 38.0;
const SECTION_GAP: f32 = 26.0;
const DOUBLE_COL_GAP: f32 = 20.0;
const DOUBLE_CARD_HEIGHT: f32 = 118.0;
const DOUBLE_ROW_GAP: f32 = 16.0;
const GRID_COL_GAP: f32 = 14.0;
const GRID_CARD_HEIGHT: f32 = 126.0;
const GRID_ROW_GAP: f32 = 14.0;
const SINGLE_CARD_HEIGHT: f32 = 76.0;
const SINGLE_ROW_GAP: f32 = 12.0;

const MAX_SECTIONS: usize = 16;
const MAX_TOTAL_ITEMS: usize = 120;
const MAX_NOTES: usize = 6;
const MAX_CACHE_ENTRIES: usize = 32;
const MAX_CACHE_BYTES: usize = 24 * 1024 * 1024;

const DEFAULT_FONT_BYTES: &[u8] = include_bytes!("../../assets/fonts/NuonoStatusSans.ttf");

static DEFAULT_FONTS: LazyLock<FontBook> = LazyLock::new(|| {
    let mut fonts = FontBook::new();
    fonts.load_bytes(DEFAULT_FONT_BYTES);
    fonts
});

struct CacheEntry {
    key: [u8; 32],
    bytes: Vec<u8>,
}

#[derive(Default)]
struct HelpCardCache {
    entries: VecDeque<CacheEntry>,
    total_bytes: usize,
}

impl HelpCardCache {
    fn get(&mut self, key: &[u8; 32]) -> Option<Vec<u8>> {
        let pos = self.entries.iter().position(|entry| &entry.key == key)?;
        let entry = self.entries.remove(pos)?;
        let bytes = entry.bytes.clone();
        self.entries.push_back(entry);
        Some(bytes)
    }

    fn insert(&mut self, key: [u8; 32], bytes: Vec<u8>) {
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
        self.entries.push_back(CacheEntry { key, bytes });
    }

    fn clear(&mut self) {
        self.entries.clear();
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

/// 清空进程内帮助卡片成品缓存（一般无需手动调用，内容指纹变化会自动失效）。
pub fn clear_help_card_cache() {
    if let Ok(mut cache) = HELP_CARD_CACHE.lock() {
        cache.clear();
    }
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
/// 只要卡片文案、前缀、权限视图、图标或图片编码策略任一变化，指纹即变化并自动重绘；
/// 完全一致时直接 0ms 复用缓存字节。
///
/// # Errors
/// 当渲染或编码失败时返回错误。
pub fn encode_help_card_cached(
    card: &HelpCard,
    settings: &ImageOutputSettings,
) -> NuonoResult<Vec<u8>> {
    let key = card.content_fingerprint(settings);
    if let Ok(mut cache) = HELP_CARD_CACHE.lock()
        && let Some(hit) = cache.get(&key)
    {
        return Ok(hit);
    }
    let image = render_help_card(card)?;
    let encoded = crate::image_output::encode(&image, settings)?;
    if let Ok(mut cache) = HELP_CARD_CACHE.lock() {
        cache.insert(key, encoded.clone());
    }
    Ok(encoded)
}

/// 使用自定义字体库将 [`HelpCard`] 渲染为有界位图 [`Image`]。
///
/// # Errors
/// 当画布分配失败时返回错误。
pub fn render_help_card_with_fonts(card: &HelpCard, fonts: &FontBook) -> NuonoResult<Image> {
    let plan = LayoutPlan::new(card);
    let accent = Color::rgb(
        card.theme.accent.0,
        card.theme.accent.1,
        card.theme.accent.2,
    );
    let secondary = Color::rgb(
        card.theme.secondary.0,
        card.theme.secondary.1,
        card.theme.secondary.2,
    );
    let palette = Palette::for_appearance(card.appearance, accent, secondary);

    let mut canvas = NuonoCanvas::new(plan.width, plan.height, palette.canvas_bg)
        .map_err(|err| NuonoError::Internal(format!("创建帮助卡片画布失败: {err}")))?;
    let mut text_ctx = fonts.create_context();

    // 若提供了背景底图，则铺满画布并做柔化模糊 + 可读性半透明遮罩。
    if let Some(bg_bytes) = card.background.as_deref() {
        draw_background_image(&mut canvas, bg_bytes, card.appearance);
    }

    draw_header(&mut canvas, &mut text_ctx, card, &plan, &palette);

    for planned in &plan.sections {
        let section = &card.sections[planned.section_index];
        draw_section_header(
            &mut canvas,
            &mut text_ctx,
            planned.y,
            plan.panel_width,
            section,
            &palette,
        );
        let items_y = planned.y + SECTION_HEADER_HEIGHT;
        let items = &section.items[..planned.item_count];
        match planned.cols {
            1 => {
                for (row, item) in items.iter().enumerate() {
                    let y = items_y + row as f32 * (SINGLE_CARD_HEIGHT + SINGLE_ROW_GAP);
                    draw_single_card(
                        &mut canvas,
                        &mut text_ctx,
                        MARGIN,
                        y,
                        plan.panel_width,
                        item,
                        &palette,
                    );
                }
            }
            2 => {
                let card_w = (plan.panel_width - DOUBLE_COL_GAP) / 2.0;
                for (index, item) in items.iter().enumerate() {
                    let col = index % 2;
                    let row = index / 2;
                    let x = MARGIN + col as f32 * (card_w + DOUBLE_COL_GAP);
                    let y = items_y + row as f32 * (DOUBLE_CARD_HEIGHT + DOUBLE_ROW_GAP);
                    draw_double_card(&mut canvas, &mut text_ctx, x, y, card_w, item, &palette);
                }
            }
            cols => {
                let cols_usize = usize::from(cols);
                let card_w = (plan.panel_width - GRID_COL_GAP * (cols as f32 - 1.0)) / cols as f32;
                for (index, item) in items.iter().enumerate() {
                    let col = index % cols_usize;
                    let row = index / cols_usize;
                    let x = MARGIN + col as f32 * (card_w + GRID_COL_GAP);
                    let y = items_y + row as f32 * (GRID_CARD_HEIGHT + GRID_ROW_GAP);
                    draw_grid_card(&mut canvas, &mut text_ctx, x, y, card_w, item, &palette);
                }
            }
        }
    }

    if let Some(notes_y) = plan.notes_y {
        for (index, note) in card.notes.iter().take(plan.note_count).enumerate() {
            let y = notes_y + index as f32 * 26.0;
            canvas.fill_circle(MARGIN + 10.0, y + 10.0, 3.0, palette.accent);
            draw_line(
                &mut canvas,
                &mut text_ctx,
                MARGIN + 22.0,
                y,
                15.0,
                palette.muted,
                note,
                plan.panel_width - 24.0,
                TextAnchor::LeftTop,
            );
        }
    }

    if let Some(footer) = card
        .footer
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        draw_line(
            &mut canvas,
            &mut text_ctx,
            plan.width as f32 / 2.0,
            plan.footer_y,
            14.0,
            palette.muted,
            footer,
            plan.panel_width,
            TextAnchor::CenterTop,
        );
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
            let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let msg = MessageBuilder::new().image(format!("base64://{encoded}"));
            if bot.send_options(msg, buttons).await.is_ok() {
                return Ok(());
            }
            tracing::warn!("带按钮的帮助卡片发送失败，尝试仅发送图片");
        }
        if bot.send_image(ImageSource::Bytes(bytes)).await.is_ok() {
            return Ok(());
        }
        tracing::warn!("帮助卡片图片发送失败，已自动回退纯文本");
    }

    bot.send(fallback_text).await?;
    Ok(())
}

struct Palette {
    canvas_bg: Color,
    card_bg: Color,
    card_border: Color,
    ink: Color,
    muted: Color,
    tag_bg: Color,
    tag_ink: Color,
    icon_box_bg: Color,
    pill_bg: Color,
    pill_border: Color,
    pill_ink: Color,
    accent: Color,
    secondary: Color,
    orb_a: Color,
    orb_b: Color,
    orb_c: Color,
    section_sub: Color,
}

impl Palette {
    fn for_appearance(appearance: HelpAppearance, accent: Color, secondary: Color) -> Self {
        match appearance {
            HelpAppearance::Light => Self {
                canvas_bg: Color::rgb(244, 247, 253),
                card_bg: Color::rgb(255, 255, 255),
                card_border: Color::rgb(225, 232, 244),
                ink: Color::rgb(28, 43, 75),
                muted: Color::rgb(104, 118, 144),
                tag_bg: Color::rgb(240, 244, 251),
                tag_ink: Color::rgb(104, 118, 144),
                icon_box_bg: mix_color(accent, Color::rgb(255, 255, 255), 0.89),
                pill_bg: mix_color(accent, Color::rgb(255, 255, 255), 0.89),
                pill_border: mix_color(accent, Color::rgb(255, 255, 255), 0.72),
                pill_ink: accent,
                accent,
                secondary,
                orb_a: mix_color(accent, Color::rgb(255, 255, 255), 0.90),
                orb_b: mix_color(secondary, Color::rgb(255, 255, 255), 0.88),
                orb_c: mix_color(accent, Color::rgb(255, 255, 255), 0.82),
                section_sub: mix_color(accent, Color::rgb(255, 255, 255), 0.35),
            },
            HelpAppearance::Dark => {
                let luminous_accent = mix_color(accent, Color::rgb(255, 255, 255), 0.28);
                let luminous_secondary = mix_color(secondary, Color::rgb(255, 255, 255), 0.22);
                Self {
                    canvas_bg: Color::rgb(11, 17, 32),
                    card_bg: Color::rgba(22, 32, 51, 224),
                    card_border: Color::rgba(255, 255, 255, 26),
                    ink: Color::rgb(241, 245, 249),
                    muted: Color::rgb(148, 163, 184),
                    tag_bg: Color::rgba(255, 255, 255, 18),
                    tag_ink: Color::rgb(203, 213, 225),
                    icon_box_bg: Color::rgba(accent.r, accent.g, accent.b, 46),
                    pill_bg: Color::rgba(accent.r, accent.g, accent.b, 42),
                    pill_border: Color::rgba(
                        luminous_accent.r,
                        luminous_accent.g,
                        luminous_accent.b,
                        92,
                    ),
                    pill_ink: luminous_accent,
                    accent: luminous_accent,
                    secondary: luminous_secondary,
                    orb_a: Color::rgba(accent.r, accent.g, accent.b, 38),
                    orb_b: Color::rgba(secondary.r, secondary.g, secondary.b, 34),
                    orb_c: Color::rgba(luminous_accent.r, luminous_accent.g, luminous_accent.b, 56),
                    section_sub: Color::rgb(148, 163, 184),
                }
            }
        }
    }
}

struct PlannedSection {
    section_index: usize,
    y: f32,
    item_count: usize,
    cols: u8,
}

struct LayoutPlan {
    width: u32,
    panel_width: f32,
    header_height: f32,
    sections: Vec<PlannedSection>,
    notes_y: Option<f32>,
    note_count: usize,
    footer_y: f32,
    height: u32,
}

impl LayoutPlan {
    fn new(card: &HelpCard) -> Self {
        let header_height = if card.banner.is_some() {
            BANNER_HEADER_HEIGHT
        } else {
            HEADER_HEIGHT
        };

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

        let mut cursor = MARGIN + header_height + SECTION_GAP;
        let mut sections = Vec::with_capacity(planned_raw.len());
        for (section_index, item_count, cols) in planned_raw {
            let y = cursor;
            cursor += SECTION_HEADER_HEIGHT;
            let body_height = match cols {
                1 => {
                    item_count as f32 * SINGLE_CARD_HEIGHT
                        + item_count.saturating_sub(1) as f32 * SINGLE_ROW_GAP
                }
                2 => {
                    let rows = item_count.div_ceil(2);
                    rows as f32 * DOUBLE_CARD_HEIGHT
                        + rows.saturating_sub(1) as f32 * DOUBLE_ROW_GAP
                }
                n => {
                    let rows = item_count.div_ceil(usize::from(n));
                    rows as f32 * GRID_CARD_HEIGHT + rows.saturating_sub(1) as f32 * GRID_ROW_GAP
                }
            };
            cursor += body_height + SECTION_GAP;
            sections.push(PlannedSection {
                section_index,
                y,
                item_count,
                cols,
            });
        }

        let note_count = card.notes.len().min(MAX_NOTES);
        let notes_y = if note_count > 0 {
            let y = cursor - 6.0;
            cursor = y + note_count as f32 * 26.0 + 18.0;
            Some(y)
        } else {
            None
        };

        let has_footer = card
            .footer
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        let footer_y = cursor;
        let total_height = if has_footer {
            footer_y + 42.0
        } else {
            cursor + 18.0
        };

        Self {
            width,
            panel_width,
            header_height,
            sections,
            notes_y,
            note_count,
            footer_y,
            height: total_height.ceil() as u32,
        }
    }
}

fn draw_background_image(canvas: &mut NuonoCanvas, bytes: &[u8], appearance: HelpAppearance) {
    let Ok(decoded) = Image::decode(bytes) else {
        return;
    };
    let Ok(resized) = decoded.resize_fit(
        canvas.width(),
        canvas.height(),
        FitMode::Cover,
        ResizeFilter::Bilinear,
    ) else {
        return;
    };
    canvas.paste(&resized, 0, 0);
    let _ = canvas.blur(10);
    let scrim = match appearance {
        HelpAppearance::Light => Color::rgba(244, 247, 253, 212),
        HelpAppearance::Dark => Color::rgba(11, 17, 32, 198),
    };
    canvas.fill_rect(
        Rect::new(0.0, 0.0, canvas.width() as f32, canvas.height() as f32),
        scrim,
    );
}

fn draw_header(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    card: &HelpCard,
    plan: &LayoutPlan,
    palette: &Palette,
) {
    let header_rect = Rect::new(MARGIN, MARGIN, plan.panel_width, plan.header_height);
    let mut has_banner = false;

    if let Some(banner_bytes) = card.banner.as_deref()
        && let Ok(decoded) = Image::decode(banner_bytes)
        && let Ok(resized) = decoded.resize_fit(
            plan.panel_width.round() as u32,
            plan.header_height.round() as u32,
            FitMode::Cover,
            ResizeFilter::Lanczos3,
        )
    {
        canvas.paste_rounded(
            &resized,
            MARGIN.round() as i32,
            MARGIN.round() as i32,
            Radius::uniform(24.0),
        );
        let scrim = LinearGradient::vertical(
            MARGIN,
            MARGIN + plan.header_height,
            Color::rgba(10, 16, 30, 56),
            Color::rgba(10, 16, 30, 212),
        );
        canvas.fill_linear_gradient(header_rect, Radius::uniform(24.0), &scrim);
        canvas.stroke_rounded_rect(
            header_rect,
            Radius::uniform(24.0),
            Stroke::new(1.0, Color::rgba(255, 255, 255, 38)),
        );
        has_banner = true;
    }

    if !has_banner {
        canvas.fill_rounded_rect(header_rect, Radius::uniform(24.0), palette.card_bg);
        canvas.stroke_rounded_rect(
            header_rect,
            Radius::uniform(24.0),
            Stroke::new(1.0, palette.card_border),
        );
        canvas.fill_circle(
            MARGIN + plan.panel_width - 46.0,
            MARGIN + 44.0,
            52.0,
            palette.orb_a,
        );
        canvas.fill_circle(
            MARGIN + plan.panel_width - 92.0,
            MARGIN + plan.header_height - 24.0,
            24.0,
            palette.orb_b,
        );
        canvas.fill_circle(
            MARGIN + plan.panel_width - 28.0,
            MARGIN + plan.header_height - 44.0,
            9.0,
            palette.orb_c,
        );
    }

    let title_color = if has_banner {
        Color::rgb(255, 255, 255)
    } else {
        palette.ink
    };
    let subtitle_color = if has_banner {
        Color::rgba(241, 245, 249, 224)
    } else {
        palette.muted
    };
    let title_top = if has_banner {
        MARGIN + plan.header_height - 96.0
    } else {
        MARGIN + 26.0
    };

    canvas.fill_rounded_rect(
        Rect::new(MARGIN + 28.0, title_top + 4.0, 7.0, 42.0),
        Radius::uniform(3.5),
        palette.accent,
    );

    let mut title_max_width = plan.panel_width - 100.0;
    if let Some(badge) = card
        .badge
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let badge_text = normalize_single_line(badge);
        let style = single_line_style(
            15.0,
            Color::rgb(255, 255, 255),
            220.0,
            TextAnchor::CenterTop,
        );
        let measured = text_ctx.measure(&badge_text, &style);
        let pill_w = (measured.width + 28.0).clamp(72.0, 240.0);
        let pill_x = MARGIN + plan.panel_width - 28.0 - pill_w;
        let pill_y = if has_banner {
            MARGIN + 24.0
        } else {
            MARGIN + 33.0
        };
        canvas.fill_rounded_rect(
            Rect::new(pill_x, pill_y, pill_w, 34.0),
            Radius::uniform(12.0),
            palette.accent,
        );
        draw_line(
            canvas,
            text_ctx,
            pill_x + pill_w / 2.0,
            pill_y + 7.0,
            15.0,
            Color::rgb(255, 255, 255),
            &badge_text,
            pill_w - 16.0,
            TextAnchor::CenterTop,
        );
        if !has_banner {
            title_max_width = (pill_x - (MARGIN + 52.0) - 18.0).max(200.0);
        }
    }

    draw_line(
        canvas,
        text_ctx,
        MARGIN + 50.0,
        title_top,
        38.0,
        title_color,
        &card.title,
        title_max_width,
        TextAnchor::LeftTop,
    );

    if let Some(subtitle) = card
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        draw_line(
            canvas,
            text_ctx,
            MARGIN + 28.0,
            title_top + 60.0,
            18.0,
            subtitle_color,
            subtitle,
            plan.panel_width - 140.0,
            TextAnchor::LeftTop,
        );
    }
}

fn draw_section_header(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    y: f32,
    panel_width: f32,
    section: &HelpSection,
    palette: &Palette,
) {
    canvas.fill_circle(MARGIN + 9.0, y + 14.0, 4.5, palette.secondary);
    let title_text = normalize_single_line(&section.title);
    let title_metrics = draw_line(
        canvas,
        text_ctx,
        MARGIN + 22.0,
        y + 1.0,
        21.0,
        palette.ink,
        &title_text,
        480.0,
        TextAnchor::LeftTop,
    );
    if let Some(subtitle) = section
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let sub_x = MARGIN + 22.0 + title_metrics.width + 14.0;
        let max_w = (MARGIN + panel_width - sub_x).max(60.0);
        draw_line(
            canvas,
            text_ctx,
            sub_x,
            y + 6.0,
            15.0,
            palette.section_sub,
            subtitle,
            max_w,
            TextAnchor::LeftTop,
        );
    }
}

fn draw_double_card(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    width: f32,
    item: &HelpItem,
    palette: &Palette,
) {
    let rect = Rect::new(x, y, width, DOUBLE_CARD_HEIGHT);
    canvas.fill_rounded_rect(rect, Radius::uniform(18.0), palette.card_bg);
    canvas.stroke_rounded_rect(
        rect,
        Radius::uniform(18.0),
        Stroke::new(1.0, palette.card_border),
    );

    draw_icon_box(
        canvas,
        text_ctx,
        x + 18.0,
        y + 18.0,
        48,
        14.0,
        item.icon.as_ref(),
        &item.title,
        palette,
    );

    let content_x = x + 80.0;
    let content_right = x + width - 18.0;
    let mut title_max_w = content_right - content_x;

    if let Some(tag) = item
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let tag_w = draw_tag_pill(canvas, text_ctx, content_right, y + 17.0, tag, palette);
        title_max_w = (content_right - tag_w - content_x - 10.0).max(80.0);
    }

    draw_line(
        canvas,
        text_ctx,
        content_x,
        y + 16.0,
        19.0,
        palette.ink,
        &item.title,
        title_max_w,
        TextAnchor::LeftTop,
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
            y + 46.0,
            14.5,
            palette.muted,
            desc,
            content_right - content_x,
            TextAnchor::LeftTop,
        );
    }

    let trigger = item.trigger.trim();
    if !trigger.is_empty() {
        draw_trigger_pill(
            canvas,
            text_ctx,
            content_x,
            y + 76.0,
            content_right - content_x,
            trigger,
            14.5,
            palette,
        );
    }
}

fn draw_grid_card(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    width: f32,
    item: &HelpItem,
    palette: &Palette,
) {
    let rect = Rect::new(x, y, width, GRID_CARD_HEIGHT);
    canvas.fill_rounded_rect(rect, Radius::uniform(16.0), palette.card_bg);
    canvas.stroke_rounded_rect(
        rect,
        Radius::uniform(16.0),
        Stroke::new(1.0, palette.card_border),
    );

    draw_icon_box(
        canvas,
        text_ctx,
        x + 14.0,
        y + 14.0,
        36,
        11.0,
        item.icon.as_ref(),
        &item.title,
        palette,
    );

    let title_x = x + 60.0;
    let right = x + width - 14.0;
    let mut title_max_w = (right - title_x).max(60.0);

    if let Some(tag) = item
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        && width >= 250.0
    {
        let tag_w = draw_tag_pill(canvas, text_ctx, right, y + 14.0, tag, palette);
        title_max_w = (right - tag_w - title_x - 8.0).max(52.0);
    }

    draw_line(
        canvas,
        text_ctx,
        title_x,
        y + 20.0,
        16.5,
        palette.ink,
        &item.title,
        title_max_w,
        TextAnchor::LeftTop,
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
            x + 14.0,
            y + 59.0,
            13.0,
            palette.muted,
            desc,
            width - 28.0,
            TextAnchor::LeftTop,
        );
    }

    let trigger = item.trigger.trim();
    if !trigger.is_empty() {
        draw_trigger_pill(
            canvas,
            text_ctx,
            x + 14.0,
            y + 86.0,
            width - 28.0,
            trigger,
            13.5,
            palette,
        );
    }
}

fn draw_single_card(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    width: f32,
    item: &HelpItem,
    palette: &Palette,
) {
    let rect = Rect::new(x, y, width, SINGLE_CARD_HEIGHT);
    canvas.fill_rounded_rect(rect, Radius::uniform(16.0), palette.card_bg);
    canvas.stroke_rounded_rect(
        rect,
        Radius::uniform(16.0),
        Stroke::new(1.0, palette.card_border),
    );

    draw_icon_box(
        canvas,
        text_ctx,
        x + 16.0,
        y + 18.0,
        40,
        12.0,
        item.icon.as_ref(),
        &item.title,
        palette,
    );

    let right_edge = x + width - 18.0;
    let mut text_right = right_edge;
    if let Some(tag) = item
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let tag_w = draw_tag_pill(canvas, text_ctx, right_edge, y + 25.0, tag, palette);
        text_right = right_edge - tag_w - 14.0;
    }

    let trigger = item.trigger.trim();
    let trigger_x = x + 70.0;
    let info_x = if !trigger.is_empty() {
        let pill_w = draw_trigger_pill(
            canvas,
            text_ctx,
            trigger_x,
            y + 23.0,
            310.0,
            trigger,
            14.5,
            palette,
        );
        trigger_x + pill_w + 18.0
    } else {
        trigger_x
    };

    let info_w = (text_right - info_x).max(120.0);
    let has_desc = item
        .description
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    if has_desc {
        draw_line(
            canvas,
            text_ctx,
            info_x,
            y + 15.0,
            17.0,
            palette.ink,
            &item.title,
            info_w,
            TextAnchor::LeftTop,
        );
        if let Some(desc) = item.description.as_deref() {
            draw_line(
                canvas,
                text_ctx,
                info_x,
                y + 42.0,
                14.0,
                palette.muted,
                desc,
                info_w,
                TextAnchor::LeftTop,
            );
        }
    } else {
        draw_line(
            canvas,
            text_ctx,
            info_x,
            y + 26.0,
            17.5,
            palette.ink,
            &item.title,
            info_w,
            TextAnchor::LeftTop,
        );
    }
}

fn draw_tag_pill(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    right_edge: f32,
    y: f32,
    tag: &str,
    palette: &Palette,
) -> f32 {
    let tag_text = normalize_single_line(tag);
    let style = single_line_style(12.0, palette.tag_ink, 110.0, TextAnchor::CenterTop);
    let measured = text_ctx.measure(&tag_text, &style);
    let tag_w = (measured.width + 18.0).clamp(40.0, 120.0);
    let tag_x = right_edge - tag_w;
    canvas.fill_rounded_rect(
        Rect::new(tag_x, y, tag_w, 24.0),
        Radius::uniform(8.0),
        palette.tag_bg,
    );
    draw_line(
        canvas,
        text_ctx,
        tag_x + tag_w / 2.0,
        y + 4.0,
        12.0,
        palette.tag_ink,
        &tag_text,
        tag_w - 10.0,
        TextAnchor::CenterTop,
    );
    tag_w
}

#[expect(
    clippy::too_many_arguments,
    reason = "触发词胶囊绘制参数直白对应坐标、尺寸与主题调色板，无需额外包装结构体"
)]
fn draw_trigger_pill(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    max_width: f32,
    trigger: &str,
    font_size: f32,
    palette: &Palette,
) -> f32 {
    let text = normalize_single_line(trigger);
    let max_text_w = (max_width - 20.0).max(36.0);
    let style = single_line_style(font_size, palette.pill_ink, max_text_w, TextAnchor::LeftTop);
    let measured = text_ctx.measure(&text, &style);
    let pill_w = (measured.width + 20.0).clamp(52.0, max_width.max(52.0));
    let pill_rect = Rect::new(x, y, pill_w, 28.0);
    canvas.fill_rounded_rect(pill_rect, Radius::uniform(9.0), palette.pill_bg);
    canvas.stroke_rounded_rect(
        pill_rect,
        Radius::uniform(9.0),
        Stroke::new(1.0, palette.pill_border),
    );
    draw_line(
        canvas,
        text_ctx,
        x + 10.0,
        y + 5.0,
        font_size,
        palette.pill_ink,
        &text,
        pill_w - 20.0,
        TextAnchor::LeftTop,
    );
    pill_w
}

#[expect(
    clippy::too_many_arguments,
    reason = "内部图标盒绘制函数集中了位置、尺寸、圆角与回退首字参数，避免引入一次性中间结构体"
)]
fn draw_icon_box(
    canvas: &mut NuonoCanvas,
    text_ctx: &mut TextContext,
    x: f32,
    y: f32,
    size: u32,
    radius: f32,
    icon: Option<&HelpIcon>,
    fallback_title: &str,
    palette: &Palette,
) {
    let box_rect = Rect::new(x, y, size as f32, size as f32);
    canvas.fill_rounded_rect(box_rect, Radius::uniform(radius), palette.icon_box_bg);

    if let Some(icon) = icon
        && draw_custom_icon(canvas, x, y, size, radius, icon, palette.accent)
    {
        return;
    }

    let glyph = fallback_monogram(fallback_title);
    let font_size = (size as f32 * 0.45).round();
    let text_y = y + (size as f32 - font_size * 1.2) / 2.0;
    draw_line(
        canvas,
        text_ctx,
        x + size as f32 / 2.0,
        text_y,
        font_size,
        palette.accent,
        &glyph,
        size as f32 - 8.0,
        TextAnchor::CenterTop,
    );
}

fn draw_custom_icon(
    canvas: &mut NuonoCanvas,
    x: f32,
    y: f32,
    size: u32,
    radius: f32,
    icon: &HelpIcon,
    accent: Color,
) -> bool {
    let bytes = icon.bytes();
    if bytes.is_empty() || bytes.len() > super::MAX_HELP_ICON_BYTES {
        return false;
    }
    match icon.kind() {
        HelpIconKind::SvgMonochrome(_) => {
            let inner = ((size as f32) * 0.64).round().max(16.0) as u32;
            let Ok(svg) = SvgIcon::from_bytes_padded(bytes, inner, inner, 1.0) else {
                return false;
            };
            let offset = ((size.saturating_sub(inner)) / 2) as i32;
            canvas.paste_svg_tinted(
                &svg,
                x.round() as i32 + offset,
                y.round() as i32 + offset,
                accent,
            );
            true
        }
        HelpIconKind::SvgOriginal(_) => {
            let inner = ((size as f32) * 0.72).round().max(16.0) as u32;
            let Ok(svg) = SvgIcon::from_bytes_padded(bytes, inner, inner, 1.0) else {
                return false;
            };
            let offset = ((size.saturating_sub(inner)) / 2) as i32;
            canvas.paste_svg(&svg, x.round() as i32 + offset, y.round() as i32 + offset);
            true
        }
        HelpIconKind::Raster(_) => {
            let Ok(decoded) = Image::decode(bytes) else {
                return false;
            };
            let Ok(resized) =
                decoded.resize_fit(size, size, FitMode::Cover, ResizeFilter::Lanczos3)
            else {
                return false;
            };
            canvas.paste_rounded(
                &resized,
                x.round() as i32,
                y.round() as i32,
                Radius::uniform(radius),
            );
            true
        }
    }
}

fn fallback_monogram(title: &str) -> String {
    title
        .trim()
        .chars()
        .find(|ch| !ch.is_whitespace() && !ch.is_control())
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_owned())
}

fn mix_color(base: Color, target: Color, target_ratio: f32) -> Color {
    let r = (f32::from(base.r) * (1.0 - target_ratio) + f32::from(target.r) * target_ratio).round()
        as u8;
    let g = (f32::from(base.g) * (1.0 - target_ratio) + f32::from(target.g) * target_ratio).round()
        as u8;
    let b = (f32::from(base.b) * (1.0 - target_ratio) + f32::from(target.b) * target_ratio).round()
        as u8;
    Color::rgb(r, g, b)
}

fn single_line_style(
    font_size: f32,
    color: Color,
    max_width: f32,
    anchor: TextAnchor,
) -> TextStyle {
    TextStyle::new(font_size, color)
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
    let cleaned = normalize_single_line(text);
    let style = single_line_style(font_size, color, max_width, anchor);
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
    use crate::help::{HelpColumns, HelpTheme};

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
            .badge("v0.0.16")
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
            .footer("Nuono · 插件总览与帮助目录");

        let image = render_help_card(&card).unwrap();
        assert_eq!(image.width(), STANDARD_WIDTH);
        assert!(image.height() > 500);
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
            .theme(HelpTheme::teal())
            .appearance(HelpAppearance::Dark)
            .banner_bytes(art.clone())
            .background_bytes(art)
            .section(section)
            .footer("鸣潮助手 · 暗夜毛玻璃 5 列高密度样板");

        let settings = ImageOutputSettings::default();
        let first = encode_help_card_cached(&card, &settings).unwrap();
        let second = encode_help_card_cached(&card, &settings).unwrap();
        assert_eq!(first, second);

        let decoded = Image::decode(&first).unwrap();
        assert_eq!(decoded.width(), WIDE_WIDTH);
        assert!(
            decoded.height() < 1200,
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
        assert!(plan.height < 9000);
    }
}
