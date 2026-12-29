//! 系统状态快照的独立有界图片渲染器（V6 2x Retina 错缝非对称 Bento 布局）。
//!
//! - 采用 1720px（2x Retina）超清画布与 0px 直角外框（兼容 JPEG/WebP 无白角），0.5pt 物理极细结构线；
//! - 严格遵循「主次分层 + 同主题内聚 + 错缝咬合」的真·便当视觉引导：
//!   1. Row 1（58/42 非对称主舞台）：左 Hero「01 / 用户活跃」（大号 DAU + WAU/MAU + 内嵌 14 日柱图），右「02 / 运行表现」（当前 vs 全部对照表 + 内嵌 14 日双曲线）；
//!   2. Row 2（66/34 错缝遥测区）：左「03 / 宿主机资源」（三联 270° 精密矢量圆弧仪表 + RSS 底带），右「04 / 调度与吞吐」（大号回调计数 + 并发/耗时）；
//!   3. Row 3（可选扩展区）：整板毛玻璃「05 / 插件运行统计」，无插件时自动隐藏；
//! - 支持与「系统帮助」共用的曜石碳黑 / 建筑暖白皮肤、自定义全局背景图与 0~24px 可调模糊度。

use anyhow::{Context, Result};
use nuono_canvas::{
    Canvas as NuonoCanvas, Color, FitMode, FontWeight, Image, LinearGradient, Point, Radius, Rect,
    ResizeFilter, Stroke, SvgIcon, TextAnchor, TextContext, TextMetrics, TextOverflow, TextStyle,
};
use nuono_plugin::help::{
    DEFAULT_HELP_BACKGROUND_BLUR, HelpAppearance, MAX_HELP_BACKGROUND_BLUR, NUONO_BRAND_LOGO_SVG,
    NUONO_BRAND_WORDMARK_SVG, with_default_text_context,
};

#[derive(Clone, Debug)]
pub(super) struct StatusCard {
    pub appearance: HelpAppearance,
    pub background: Option<Vec<u8>>,
    pub background_blur: u8,
    /// 当前机器人的原生头像字节；解码成功时在顶部左侧圆形展示，否则平滑回退为品牌图标。
    pub bot_avatar: Option<Vec<u8>>,
    pub version: String,
    pub instance_label: String,
    pub timestamp_label: String,
    pub uptime: String,
    pub interaction: Option<InteractionBlock>,
    /// 当前机器人今日（UTC+08）运行表现。
    pub today_current: Option<TodayScope>,
    /// 全部机器人今日（UTC+08）累计表现。
    pub today_all: Option<TodayScope>,
    pub daily: Vec<CardDay>,
    pub vitals: SystemVitals,
    pub callbacks: Option<CallbackSummary>,
    pub plugins: Vec<CardPlugin>,
}

impl Default for StatusCard {
    fn default() -> Self {
        Self {
            appearance: HelpAppearance::Dark,
            background: None,
            background_blur: DEFAULT_HELP_BACKGROUND_BLUR,
            bot_avatar: None,
            version: format!("v{}", env!("CARGO_PKG_VERSION")),
            instance_label: String::new(),
            timestamp_label: String::new(),
            uptime: "0分钟".into(),
            interaction: None,
            today_current: None,
            today_all: None,
            daily: Vec::new(),
            vitals: SystemVitals::default(),
            callbacks: None,
            plugins: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct InteractionBlock {
    pub dau: u64,
    pub yesterday_dau: u64,
    pub wau: u64,
    pub mau: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct TodayScope {
    pub received: u64,
    pub sent: u64,
    pub commands: u64,
    pub active_groups: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct CardDay {
    pub label: String,
    pub interaction_dau: u64,
    /// 全部机器人当日发送量。
    pub all_sent: u64,
    /// 当前机器人当日发送量。
    pub current_sent: u64,
}

#[derive(Clone, Debug)]
pub(super) struct SystemVitals {
    pub cpu_value: String,
    pub cpu_percent: Option<f32>,
    pub mem_value: String,
    pub mem_percent: Option<f32>,
    pub disk_value: String,
    pub disk_percent: Option<f32>,
    pub rss_value: String,
    pub rss_note: String,
}

impl Default for SystemVitals {
    fn default() -> Self {
        Self {
            cpu_value: "—".into(),
            cpu_percent: None,
            mem_value: "—".into(),
            mem_percent: None,
            disk_value: "—".into(),
            disk_percent: None,
            rss_value: "—".into(),
            rss_note: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct CallbackSummary {
    pub completed: u64,
    pub in_flight: u64,
    pub average_ms: f64,
    pub max_ms: f64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct CardMetric {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, Default)]
pub(super) struct CardPlugin {
    pub name: String,
    pub metrics: Vec<CardMetric>,
    pub unavailable: bool,
    pub status: Option<String>,
}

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

const WIDTH: u32 = pxu(860);
const MARGIN: f32 = px(48.0);
const PANEL_WIDTH: f32 = WIDTH as f32 - MARGIN * 2.0;
const CARD_GAP: f32 = px(18.0);
const CARD_RADIUS: f32 = px(14.0);

// 顶部刊头留白区：头像与正文便当卡之间保留充裕呼吸空间（同步 nuono 帮助的刊头气韵）。
const HEADER_Y: f32 = px(42.0);
const HEADER_RULE_Y: f32 = px(130.0);

// Row 1：58 / 42 非对称核心舞台（同主题 KPI + 14 日趋势内聚在单张便当卡内）
const ROW1_Y: f32 = px(158.0);
const ROW1_H: f32 = px(354.0);
const ROW1_LEFT_W: f32 = px(436.0);
const ROW1_RIGHT_W: f32 = PANEL_WIDTH - ROW1_LEFT_W - CARD_GAP;
/// Row 1 左右两卡共享的水平中轴基线（上方数据 / 下方 14 日趋势）。
const ROW1_SPLIT_OFFSET: f32 = px(174.0);

// Row 2：66 / 34 错缝系统遥测区（竖缝相对 Row 1 向右错开 60pt，形成真·便当节奏）
const ROW2_Y: f32 = ROW1_Y + ROW1_H + CARD_GAP;
const ROW2_H: f32 = px(210.0);
const ROW2_LEFT_W: f32 = px(496.0);
const ROW2_RIGHT_W: f32 = PANEL_WIDTH - ROW2_LEFT_W - CARD_GAP;

// Row 3：可选插件运行统计整板毛玻璃
const ROW3_Y: f32 = ROW2_Y + ROW2_H + CARD_GAP;
const PLUGIN_SHEET_HEADER_H: f32 = px(42.0);
const PLUGIN_ITEM_H: f32 = px(64.0);

const MAX_PLUGINS: usize = 24;
const MAX_PLUGIN_METRICS: usize = 5;
const MAX_DAYS: usize = 14;
const FOOTER_WORDMARK_W: u32 = pxu(96);
const FOOTER_WORDMARK_H: u32 = pxu(18);

struct Palette {
    card_top: Color,
    card_bottom: Color,
    card_border: Color,
    card_shadow: Option<Color>,
    micro_footer_bg: Color,
    avatar_ring: Color,
    ink_1: Color,
    ink_2: Color,
    ink_3: Color,
    backdrop_sub_ink: Color,
    footer_ink: Color,
    accent: Color,
    tag_bg: Color,
    tag_border: Color,
    tag_ink: Color,
    hairline: Color,
    gridline: Color,
    gridline_base: Color,
    tick: Color,
    live_dot: Color,
    delta_up_bg: Color,
    delta_up_ink: Color,
    delta_down_bg: Color,
    delta_down_ink: Color,
    delta_flat_bg: Color,
    delta_flat_ink: Color,
    series_primary: Color,
    series_primary_fill: Color,
    series_primary_halo: Color,
    series_current: Color,
    series_current_halo: Color,
    bar_top: Color,
    bar_bottom: Color,
    bar_today_top: Color,
    bar_today_bottom: Color,
    avg_line: Color,
    dial_track: Color,
    dial_fill: Color,
    warn_amber: Color,
    warn_rose: Color,
    plugin_tile_bg: Color,
    footer_wordmark: Color,
}

impl Palette {
    fn for_appearance(appearance: HelpAppearance, has_background: bool) -> Self {
        match appearance {
            HelpAppearance::Light => Self {
                card_top: if has_background {
                    Color::rgba(255, 255, 255, 236)
                } else {
                    Color::rgb(255, 255, 255)
                },
                card_bottom: if has_background {
                    Color::rgba(252, 252, 250, 224)
                } else {
                    Color::rgb(252, 252, 250)
                },
                card_border: Color::rgba(17, 18, 20, 22),
                card_shadow: Some(Color::rgba(0, 0, 0, 9)),
                micro_footer_bg: Color::rgba(244, 244, 240, 214),
                avatar_ring: Color::rgba(17, 18, 20, 32),
                ink_1: Color::rgb(17, 18, 20),
                ink_2: Color::rgb(94, 96, 104),
                ink_3: Color::rgb(140, 142, 150),
                backdrop_sub_ink: if has_background {
                    Color::rgb(52, 54, 60)
                } else {
                    Color::rgb(94, 96, 104)
                },
                footer_ink: if has_background {
                    Color::rgba(17, 18, 20, 188)
                } else {
                    Color::rgb(140, 142, 150)
                },
                accent: Color::rgb(172, 124, 32),
                tag_bg: Color::rgba(17, 18, 20, 10),
                tag_border: Color::rgba(17, 18, 20, 32),
                tag_ink: Color::rgb(17, 18, 20),
                hairline: Color::rgba(17, 18, 20, 20),
                gridline: Color::rgba(17, 18, 20, 14),
                gridline_base: Color::rgba(17, 18, 20, 32),
                tick: Color::rgba(17, 18, 20, 40),
                live_dot: Color::rgb(22, 163, 74),
                delta_up_bg: Color::rgba(22, 163, 74, 24),
                delta_up_ink: Color::rgb(21, 128, 61),
                delta_down_bg: Color::rgba(220, 38, 38, 22),
                delta_down_ink: Color::rgb(185, 28, 28),
                delta_flat_bg: Color::rgba(17, 18, 20, 14),
                delta_flat_ink: Color::rgb(94, 96, 104),
                series_primary: Color::rgb(17, 18, 20),
                series_primary_fill: Color::rgba(17, 18, 20, 14),
                series_primary_halo: Color::rgba(17, 18, 20, 44),
                series_current: Color::rgb(172, 124, 32),
                series_current_halo: Color::rgba(172, 124, 32, 54),
                bar_top: Color::rgba(17, 18, 20, 56),
                bar_bottom: Color::rgba(17, 18, 20, 14),
                bar_today_top: Color::rgb(196, 144, 42),
                bar_today_bottom: Color::rgba(172, 124, 32, 92),
                avg_line: Color::rgba(17, 18, 20, 76),
                dial_track: Color::rgba(17, 18, 20, 18),
                dial_fill: Color::rgb(17, 18, 20),
                warn_amber: Color::rgb(172, 124, 32),
                warn_rose: Color::rgb(220, 38, 38),
                plugin_tile_bg: Color::rgba(17, 18, 20, 12),
                footer_wordmark: Color::rgba(17, 18, 20, 180),
            },
            _ => Self {
                card_top: if has_background {
                    Color::rgba(18, 19, 23, 214)
                } else {
                    Color::rgb(26, 27, 32)
                },
                card_bottom: if has_background {
                    Color::rgba(11, 12, 15, 204)
                } else {
                    Color::rgb(19, 20, 24)
                },
                card_border: if has_background {
                    Color::rgba(255, 255, 255, 28)
                } else {
                    Color::rgba(255, 255, 255, 20)
                },
                card_shadow: None,
                micro_footer_bg: Color::rgba(8, 9, 11, 138),
                avatar_ring: Color::rgba(255, 255, 255, 44),
                ink_1: Color::rgb(245, 245, 247),
                ink_2: Color::rgb(154, 156, 164),
                ink_3: Color::rgb(106, 108, 116),
                backdrop_sub_ink: if has_background {
                    Color::rgb(206, 208, 214)
                } else {
                    Color::rgb(154, 156, 164)
                },
                footer_ink: if has_background {
                    Color::rgba(245, 245, 247, 178)
                } else {
                    Color::rgb(106, 108, 116)
                },
                accent: Color::rgb(232, 197, 110),
                tag_bg: Color::rgba(255, 255, 255, 12),
                tag_border: Color::rgba(255, 255, 255, 36),
                tag_ink: Color::rgb(236, 236, 240),
                hairline: Color::rgba(255, 255, 255, 18),
                gridline: Color::rgba(255, 255, 255, 12),
                gridline_base: Color::rgba(255, 255, 255, 28),
                tick: Color::rgba(255, 255, 255, 38),
                live_dot: Color::rgb(52, 211, 153),
                delta_up_bg: Color::rgba(52, 211, 153, 30),
                delta_up_ink: Color::rgb(110, 231, 183),
                delta_down_bg: Color::rgba(248, 113, 113, 28),
                delta_down_ink: Color::rgb(252, 165, 165),
                delta_flat_bg: Color::rgba(255, 255, 255, 16),
                delta_flat_ink: Color::rgb(168, 170, 178),
                series_primary: Color::rgb(245, 245, 247),
                series_primary_fill: Color::rgba(245, 245, 247, 16),
                series_primary_halo: Color::rgba(245, 245, 247, 50),
                series_current: Color::rgb(232, 197, 110),
                series_current_halo: Color::rgba(232, 197, 110, 62),
                bar_top: Color::rgba(255, 255, 255, 92),
                bar_bottom: Color::rgba(255, 255, 255, 22),
                bar_today_top: Color::rgb(242, 211, 132),
                bar_today_bottom: Color::rgba(232, 197, 110, 74),
                avg_line: Color::rgba(255, 255, 255, 68),
                dial_track: Color::rgba(255, 255, 255, 20),
                dial_fill: Color::rgb(245, 245, 247),
                warn_amber: Color::rgb(232, 197, 110),
                warn_rose: Color::rgb(248, 113, 113),
                plugin_tile_bg: Color::rgba(255, 255, 255, 16),
                footer_wordmark: Color::rgba(245, 245, 247, 194),
            },
        }
    }
}

struct Layout {
    plugins_y: Option<f32>,
    plugins_h: f32,
    plugin_count: usize,
    footer_y: f32,
    height: u32,
}

impl Layout {
    fn new(card: &StatusCard) -> Self {
        let plugin_count = card.plugins.len().min(MAX_PLUGINS);
        let (plugins_y, plugins_h, next_y) = if plugin_count > 0 {
            let h = PLUGIN_SHEET_HEADER_H + plugin_count as f32 * PLUGIN_ITEM_H;
            (Some(ROW3_Y), h, ROW3_Y + h + px(28.0))
        } else {
            (None, 0.0, ROW2_Y + ROW2_H + px(28.0))
        };
        let footer_y = next_y;
        let height = (footer_y + px(56.0)).ceil() as u32;
        Self {
            plugins_y,
            plugins_h,
            plugin_count,
            footer_y,
            height,
        }
    }
}

pub(super) fn render(card: &StatusCard) -> Result<Image> {
    let layout = Layout::new(card);
    let custom_bg = card
        .background
        .as_deref()
        .and_then(|bytes| prepare_backdrop(bytes, WIDTH, layout.height, card.background_blur));
    let has_background = custom_bg.is_some();
    let palette = Palette::for_appearance(card.appearance, has_background);

    let mut canvas = NuonoCanvas::new(WIDTH, layout.height, Color::rgb(12, 13, 16))
        .context("初始化状态卡片画布失败")?;

    draw_backdrop(
        &mut canvas,
        layout.height,
        card.appearance,
        custom_bg.as_ref(),
    );
    if !has_background {
        draw_corner_crosshairs(&mut canvas, layout.height, palette.tick);
    }

    with_default_text_context(|text_ctx| {
        draw_header(&mut canvas, text_ctx, card, &palette);
        draw_row1_activity_hero(&mut canvas, text_ctx, card, &palette);
        draw_row1_performance_scope(&mut canvas, text_ctx, card, &palette);
        draw_row2_host_dials(&mut canvas, text_ctx, card, &palette);
        draw_row2_runtime_engine(&mut canvas, text_ctx, card, &palette);

        if let Some(plugins_y) = layout.plugins_y {
            draw_row3_plugins_sheet(
                &mut canvas,
                text_ctx,
                plugins_y,
                layout.plugins_h,
                card,
                layout.plugin_count,
                &palette,
            );
        }

        draw_footer(&mut canvas, text_ctx, layout.footer_y, card, &palette);
    });

    Ok(canvas.into_image())
}

fn prepare_backdrop(bytes: &[u8], width: u32, height: u32, blur: u8) -> Option<Image> {
    let decoded = Image::decode(bytes).ok()?;
    let radius = u32::from(blur.min(MAX_HELP_BACKGROUND_BLUR));
    if radius == 0 {
        return decoded
            .resize_fit(width, height, FitMode::Cover, ResizeFilter::Lanczos3)
            .ok();
    }
    let half_w = (width / SCALE_U32).max(1);
    let half_h = (height / SCALE_U32).max(1);
    let resized = decoded
        .resize_fit(half_w, half_h, FitMode::Cover, ResizeFilter::Lanczos3)
        .ok()?;
    let mut tmp = NuonoCanvas::from_image(resized);
    let _ = tmp.blur(radius);
    tmp.into_image()
        .resize_fit(width, height, FitMode::Cover, ResizeFilter::Bilinear)
        .ok()
}

fn draw_backdrop(
    canvas: &mut NuonoCanvas,
    height: u32,
    appearance: HelpAppearance,
    custom_bg: Option<&Image>,
) {
    let full = Rect::new(0.0, 0.0, WIDTH as f32, height as f32);
    if let Some(bg) = custom_bg {
        canvas.paste(bg, 0, 0);
        let scrim = match appearance {
            HelpAppearance::Light => {
                LinearGradient::new(Point::new(0.0, 0.0), Point::new(0.0, height as f32))
                    .stop(0.0, Color::rgba(246, 246, 243, 186))
                    .stop(0.20, Color::rgba(246, 246, 243, 98))
                    .stop(0.84, Color::rgba(246, 246, 243, 98))
                    .stop(1.0, Color::rgba(246, 246, 243, 178))
            }
            _ => LinearGradient::new(Point::new(0.0, 0.0), Point::new(0.0, height as f32))
                .stop(0.0, Color::rgba(11, 12, 15, 198))
                .stop(0.20, Color::rgba(11, 12, 15, 114))
                .stop(0.84, Color::rgba(11, 12, 15, 114))
                .stop(1.0, Color::rgba(11, 12, 15, 194)),
        };
        canvas.fill_linear_gradient(full, Radius::ZERO, &scrim);
        return;
    }

    let base_grad = match appearance {
        HelpAppearance::Light => {
            LinearGradient::new(Point::new(0.0, 0.0), Point::new(0.0, height as f32))
                .stop(0.0, Color::rgb(246, 246, 243))
                .stop(1.0, Color::rgb(239, 239, 235))
        }
        _ => LinearGradient::new(Point::new(0.0, 0.0), Point::new(0.0, height as f32))
            .stop(0.0, Color::rgb(13, 14, 17))
            .stop(1.0, Color::rgb(9, 10, 12)),
    };
    canvas.fill_linear_gradient(full, Radius::ZERO, &base_grad);
}

fn draw_corner_crosshairs(canvas: &mut NuonoCanvas, height: u32, color: Color) {
    let inset = px(18.0);
    let arm = px(4.5);
    let s = Stroke::new(1.0, color);
    let corners = [
        (inset, inset),
        (WIDTH as f32 - inset, inset),
        (inset, height as f32 - inset),
        (WIDTH as f32 - inset, height as f32 - inset),
    ];
    for (cx, cy) in corners {
        canvas.stroke_line(Point::new(cx - arm, cy), Point::new(cx + arm, cy), s);
        canvas.stroke_line(Point::new(cx, cy - arm), Point::new(cx, cy + arm), s);
    }
}

fn draw_bento_card(canvas: &mut NuonoCanvas, rect: Rect, palette: &Palette) {
    let r = Radius::uniform(CARD_RADIUS);
    if let Some(shadow) = palette.card_shadow {
        canvas.fill_rounded_rect(
            Rect::new(rect.x, rect.y + px(3.5), rect.width, rect.height),
            r,
            shadow,
        );
    }
    let grad = LinearGradient::new(
        Point::new(rect.x, rect.y),
        Point::new(rect.x, rect.y + rect.height),
    )
    .stop(0.0, palette.card_top)
    .stop(1.0, palette.card_bottom);
    canvas.fill_linear_gradient(rect, r, &grad);
    canvas.stroke_rounded_rect(rect, r, Stroke::new(1.0, palette.card_border));
}

#[expect(
    clippy::too_many_arguments,
    reason = "绘图辅助函数直接传入卡片坐标、序号标题与色板"
)]
fn draw_indexed_title(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    x: f32,
    y: f32,
    index: &str,
    title: &str,
    max_width: f32,
    palette: &Palette,
) {
    let idx_metrics = draw_bold(
        canvas,
        ctx,
        x,
        y,
        px(11.5),
        palette.accent,
        index,
        px(32.0),
        TextAnchor::LeftTop,
    );
    draw_text(
        canvas,
        ctx,
        x + idx_metrics.width + px(5.0),
        y - px(0.5),
        px(11.5),
        palette.ink_3,
        "/",
        px(14.0),
        TextAnchor::LeftTop,
    );
    let title_x = x + idx_metrics.width + px(17.0);
    draw_bold(
        canvas,
        ctx,
        title_x,
        y - px(0.5),
        px(12.5),
        palette.ink_1,
        title,
        (max_width - (title_x - x)).max(px(60.0)),
        TextAnchor::LeftTop,
    );
}

fn draw_header(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    card: &StatusCard,
    palette: &Palette,
) {
    let avatar_size = pxu(52);
    let avatar_x = MARGIN;
    let avatar_y = HEADER_Y + px(2.0);
    draw_header_identity(
        canvas,
        avatar_x,
        avatar_y,
        avatar_size,
        card.bot_avatar.as_deref(),
        palette,
    );

    // 头像与标题间 0.5pt 极细竖线，与 nuono 帮助刊头一脉相承。
    let sep_x = avatar_x + avatar_size as f32 + px(14.0);
    canvas.stroke_line(
        Point::new(sep_x, avatar_y + px(4.0)),
        Point::new(sep_x, avatar_y + avatar_size as f32 - px(4.0)),
        Stroke::new(1.0, palette.hairline),
    );

    let title_x = sep_x + px(14.0);
    let title_metrics = draw_bold(
        canvas,
        ctx,
        title_x,
        HEADER_Y,
        px(28.0),
        palette.ink_1,
        "nuono 运行状态",
        px(320.0),
        TextAnchor::LeftTop,
    );

    let version = card.version.trim();
    if !version.is_empty() {
        let style = single_line_style_weighted(
            px(11.0),
            palette.tag_ink,
            px(120.0),
            TextAnchor::CenterTop,
            FontWeight::Bold,
        );
        let measured = ctx.measure(version, &style);
        let pill_w = (measured.width + px(16.0)).clamp(px(46.0), px(120.0));
        let pill_x = title_x + title_metrics.width + px(12.0);
        let pill_y = HEADER_Y + px(9.0);
        let pill_rect = Rect::new(pill_x, pill_y, pill_w, px(20.0));
        canvas.fill_rounded_rect(pill_rect, Radius::uniform(px(5.0)), palette.tag_bg);
        canvas.stroke_rounded_rect(
            pill_rect,
            Radius::uniform(px(5.0)),
            Stroke::new(1.0, palette.tag_border),
        );
        draw_bold(
            canvas,
            ctx,
            pill_x + pill_w / 2.0,
            pill_y + px(3.5),
            px(11.0),
            palette.tag_ink,
            version,
            pill_w - px(8.0),
            TextAnchor::CenterTop,
        );
    }

    let sub = match (
        card.instance_label.trim().is_empty(),
        card.timestamp_label.trim().is_empty(),
    ) {
        (false, false) => format!(
            "{}  ·  {} UTC+08",
            card.instance_label.trim(),
            card.timestamp_label.trim()
        ),
        (false, true) => card.instance_label.trim().to_owned(),
        (true, false) => format!("{} UTC+08", card.timestamp_label.trim()),
        (true, true) => "实时运行快照".to_owned(),
    };
    draw_text(
        canvas,
        ctx,
        title_x,
        HEADER_Y + px(39.0),
        px(12.0),
        palette.backdrop_sub_ink,
        &sub,
        px(410.0),
        TextAnchor::LeftTop,
    );

    // 右侧连续运行态簇
    let right_x = WIDTH as f32 - MARGIN;
    let status_label = "在线 · 连续运行";
    let status_style = single_line_style(
        px(11.5),
        palette.backdrop_sub_ink,
        px(150.0),
        TextAnchor::RightTop,
    );
    let status_m = ctx.measure(status_label, &status_style);
    canvas.fill_circle(
        right_x - status_m.width - px(9.5),
        HEADER_Y + px(10.5),
        px(3.2),
        palette.live_dot,
    );
    draw_text(
        canvas,
        ctx,
        right_x,
        HEADER_Y + px(3.5),
        px(11.5),
        palette.backdrop_sub_ink,
        status_label,
        px(150.0),
        TextAnchor::RightTop,
    );
    draw_bold(
        canvas,
        ctx,
        right_x,
        HEADER_Y + px(24.0),
        px(21.5),
        palette.ink_1,
        card.uptime.trim(),
        px(210.0),
        TextAnchor::RightTop,
    );

    // 刊头基准发丝线 + 左侧香槟金标尺
    canvas.stroke_line(
        Point::new(MARGIN, HEADER_RULE_Y),
        Point::new(WIDTH as f32 - MARGIN, HEADER_RULE_Y),
        Stroke::new(1.0, palette.hairline),
    );
    canvas.fill_rect(
        Rect::new(MARGIN, HEADER_RULE_Y - px(1.0), px(22.0), px(2.5)),
        palette.accent,
    );
}

fn draw_header_identity(
    canvas: &mut NuonoCanvas,
    x: f32,
    y: f32,
    size: u32,
    avatar_bytes: Option<&[u8]>,
    palette: &Palette,
) {
    let cx = x + size as f32 / 2.0;
    let cy = y + size as f32 / 2.0;
    let radius = size as f32 / 2.0;

    if let Some(bytes) = avatar_bytes
        && let Ok(decoded) = Image::decode(bytes)
        && canvas
            .paste_circle(&decoded, x.round() as i32, y.round() as i32, size)
            .is_ok()
    {
        canvas.stroke_circle(cx, cy, radius, Stroke::new(1.0, palette.avatar_ring));
        return;
    }

    canvas.fill_circle(cx, cy, radius, palette.card_top);
    canvas.stroke_circle(cx, cy, radius, Stroke::new(1.0, palette.card_border));
    let logo_w = ((size as f32) * 0.68).round() as u32;
    let logo_h = ((size as f32) * 0.44).round() as u32;
    if let Ok(svg) = SvgIcon::from_bytes_padded(NUONO_BRAND_LOGO_SVG, logo_w, logo_h, px(1.0)) {
        let lx = (cx - logo_w as f32 / 2.0).round() as i32;
        let ly = (cy - logo_h as f32 / 2.0).round() as i32;
        canvas.paste_svg_tinted(&svg, lx, ly, palette.ink_1);
    }
}

/// Row 1 左 Hero 便当卡（58% 宽）：全图第一视觉落点，将今日 DAU 大字、WAU/MAU 粘性与近 14 日趋势柱图合为一体。
fn draw_row1_activity_hero(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    card: &StatusCard,
    palette: &Palette,
) {
    let rect = Rect::new(MARGIN, ROW1_Y, ROW1_LEFT_W, ROW1_H);
    draw_bento_card(canvas, rect, palette);

    let pad = px(22.0);
    let inner_x = rect.x + pad;
    let inner_right = rect.right() - pad;

    draw_indexed_title(
        canvas,
        ctx,
        inner_x,
        rect.y + px(20.0),
        "01",
        "用户活跃",
        px(200.0),
        palette,
    );

    if let Some(inter) = card.interaction.as_ref() {
        let (badge_text, badge_bg, badge_ink) = format_dau_delta(inter, palette);
        let style = single_line_style_weighted(
            px(10.5),
            badge_ink,
            px(136.0),
            TextAnchor::CenterTop,
            FontWeight::Bold,
        );
        let measured = ctx.measure(&badge_text, &style);
        let pill_w = (measured.width + px(16.0)).clamp(px(58.0), px(142.0));
        let pill_rect = Rect::new(inner_right - pill_w, rect.y + px(16.0), pill_w, px(21.0));
        canvas.fill_rounded_rect(pill_rect, Radius::uniform(px(6.0)), badge_bg);
        draw_bold(
            canvas,
            ctx,
            pill_rect.x + pill_w / 2.0,
            pill_rect.y + px(4.0),
            px(10.5),
            badge_ink,
            &badge_text,
            pill_w - px(8.0),
            TextAnchor::CenterTop,
        );

        // 全图最大号主数字（视觉第一落点）
        let dau_text = format_commas(inter.dau);
        let dau_metrics = draw_bold(
            canvas,
            ctx,
            inner_x,
            rect.y + px(48.0),
            px(52.0),
            palette.ink_1,
            &dau_text,
            px(210.0),
            TextAnchor::LeftTop,
        );
        draw_text(
            canvas,
            ctx,
            inner_x + dau_metrics.width + px(10.0),
            rect.y + px(83.0),
            px(12.5),
            palette.ink_2,
            "位今日真实互动用户",
            px(180.0),
            TextAnchor::LeftTop,
        );

        let stickiness = if inter.mau > 0 {
            format!("{:.1}%", inter.dau as f64 / inter.mau as f64 * 100.0)
        } else {
            "—".to_owned()
        };
        let col_w = (rect.width - pad * 2.0) / 3.0;
        for (idx, (label, val)) in [
            ("WAU · 7日", format_commas(inter.wau)),
            ("MAU · 30日", format_commas(inter.mau)),
            ("用户粘性", stickiness),
        ]
        .into_iter()
        .enumerate()
        {
            let cx = inner_x + idx as f32 * col_w;
            draw_text(
                canvas,
                ctx,
                cx,
                rect.y + px(120.0),
                px(10.5),
                palette.ink_3,
                label,
                col_w - px(8.0),
                TextAnchor::LeftTop,
            );
            draw_bold(
                canvas,
                ctx,
                cx,
                rect.y + px(137.0),
                px(18.5),
                palette.ink_1,
                &val,
                col_w - px(8.0),
                TextAnchor::LeftTop,
            );
        }
    } else {
        draw_bold(
            canvas,
            ctx,
            inner_x,
            rect.y + px(56.0),
            px(42.0),
            palette.ink_3,
            "—",
            px(100.0),
            TextAnchor::LeftTop,
        );
        draw_text(
            canvas,
            ctx,
            inner_x,
            rect.y + px(114.0),
            px(12.0),
            palette.ink_3,
            "暂无今日互动统计数据",
            px(240.0),
            TextAnchor::LeftTop,
        );
    }

    // 与右卡完全对齐的水平中轴发丝线
    let split_y = rect.y + ROW1_SPLIT_OFFSET;
    canvas.stroke_line(
        Point::new(inner_x, split_y),
        Point::new(inner_right, split_y),
        Stroke::new(1.0, palette.hairline),
    );

    // 下半区：直接内聚的近 14 日互动 DAU 柱图（香槟金今日高亮）
    draw_text(
        canvas,
        ctx,
        inner_x,
        split_y + px(13.0),
        px(11.0),
        palette.ink_2,
        "近 14 日互动趋势",
        px(160.0),
        TextAnchor::LeftTop,
    );

    let days: &[CardDay] = &card.daily[..card.daily.len().min(MAX_DAYS)];
    if !days.is_empty() {
        let peak = days.iter().map(|d| d.interaction_dau).max().unwrap_or(0);
        let avg = days.iter().map(|d| d.interaction_dau).sum::<u64>() as f64 / days.len() as f64;
        draw_text(
            canvas,
            ctx,
            inner_right,
            split_y + px(13.5),
            px(10.5),
            palette.ink_3,
            &format!("峰 {} · 均 {:.0}", format_commas(peak), avg),
            px(180.0),
            TextAnchor::RightTop,
        );
    }

    let plot = Rect::new(
        inner_x + px(34.0),
        split_y + px(38.0),
        rect.width - pad * 2.0 - px(38.0),
        px(104.0),
    );
    draw_dau_bars_in_plot(canvas, ctx, plot, days, palette);
}

fn draw_dau_bars_in_plot(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    plot: Rect,
    days: &[CardDay],
    palette: &Palette,
) {
    if days.is_empty() {
        draw_text(
            canvas,
            ctx,
            plot.x + plot.width / 2.0,
            plot.y + plot.height / 2.0 - px(7.0),
            px(12.0),
            palette.ink_3,
            "暂无近 14 日数据",
            px(160.0),
            TextAnchor::CenterTop,
        );
        return;
    }

    let peak = days.iter().map(|d| d.interaction_dau).max().unwrap_or(0);
    let y_max = nice_max(peak);
    draw_chart_y_grid(canvas, ctx, plot, y_max, palette);

    // 14 日均值虚线参考线
    let avg = days.iter().map(|d| d.interaction_dau).sum::<u64>() as f64 / days.len() as f64;
    if avg > 0.0 {
        let avg_y = plot.bottom() - (avg / y_max) as f32 * plot.height;
        draw_dashed_hline(canvas, plot.x, plot.right(), avg_y, palette.avg_line);
    }

    let count = days.len();
    let slot_w = plot.width / count as f32;
    let bar_w = (slot_w * 0.56).clamp(px(8.0), px(16.0));

    for (idx, day) in days.iter().enumerate() {
        let ratio = (day.interaction_dau as f64 / y_max).clamp(0.0, 1.0) as f32;
        let bar_h = (ratio * plot.height).max(if day.interaction_dau > 0 {
            px(3.0)
        } else {
            0.0
        });
        if bar_h <= 0.0 {
            continue;
        }
        let bx = plot.x + idx as f32 * slot_w + (slot_w - bar_w) / 2.0;
        let by = plot.bottom() - bar_h;
        let is_today = idx + 1 == count;
        let (top_c, bot_c) = if is_today {
            (palette.bar_today_top, palette.bar_today_bottom)
        } else {
            (palette.bar_top, palette.bar_bottom)
        };
        let bar_rect = Rect::new(bx, by, bar_w, bar_h);
        let grad = LinearGradient::new(Point::new(bx, by), Point::new(bx, plot.bottom()))
            .stop(0.0, top_c)
            .stop(1.0, bot_c);
        canvas.fill_linear_gradient(
            bar_rect,
            Radius::new(px(3.5), px(3.5), px(1.0), px(1.0)),
            &grad,
        );
    }

    draw_x_axis_labels(canvas, ctx, plot, days, true, palette);
}

/// Row 1 右对照便当卡（42% 宽）：当前机器人 vs 全部机器人今日表 + 直接内聚的近 14 日发送双曲线。
fn draw_row1_performance_scope(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    card: &StatusCard,
    palette: &Palette,
) {
    let rect = Rect::new(
        MARGIN + ROW1_LEFT_W + CARD_GAP,
        ROW1_Y,
        ROW1_RIGHT_W,
        ROW1_H,
    );
    draw_bento_card(canvas, rect, palette);

    let pad = px(22.0);
    let inner_x = rect.x + pad;
    let inner_right = rect.right() - pad;

    draw_indexed_title(
        canvas,
        ctx,
        inner_x,
        rect.y + px(20.0),
        "02",
        "运行表现",
        px(136.0),
        palette,
    );

    // 紧凑列头图例（与下方曲线同色编码）
    let curr_right = inner_right - px(72.0);
    let all_right = inner_right;
    draw_legend_item_right(
        canvas,
        ctx,
        curr_right,
        rect.y + px(20.5),
        "当前",
        palette.series_current,
        palette.ink_2,
    );
    draw_legend_item_right(
        canvas,
        ctx,
        all_right,
        rect.y + px(20.5),
        "全部",
        palette.series_primary,
        palette.ink_2,
    );

    let curr = card.today_current.as_ref();
    let all = card.today_all.as_ref();
    let rows = [
        (
            "今日接收",
            curr.map(|s| format_commas(s.received)),
            all.map(|s| format_commas(s.received)),
            false,
        ),
        (
            "今日发送",
            curr.map(|s| format_commas(s.sent)),
            all.map(|s| format_commas(s.sent)),
            true,
        ),
        (
            "触发指令",
            curr.map(|s| format_commas(s.commands)),
            all.map(|s| format_commas(s.commands)),
            false,
        ),
        (
            "活跃群组",
            curr.map(|s| format_commas(s.active_groups)),
            all.map(|s| format_commas(s.active_groups)),
            false,
        ),
    ];

    let table_top = rect.y + px(52.0);
    let row_h = px(29.0);
    for (idx, (label, curr_val, all_val, highlight_curr)) in rows.into_iter().enumerate() {
        let ry = table_top + idx as f32 * row_h;
        if idx > 0 {
            canvas.stroke_line(
                Point::new(inner_x, ry),
                Point::new(inner_right, ry),
                Stroke::new(1.0, palette.gridline),
            );
        }
        draw_text(
            canvas,
            ctx,
            inner_x,
            ry + px(7.0),
            px(11.5),
            palette.ink_2,
            label,
            px(86.0),
            TextAnchor::LeftTop,
        );
        let curr_text = curr_val.unwrap_or_else(|| "—".to_owned());
        let all_text = all_val.unwrap_or_else(|| "—".to_owned());
        draw_bold(
            canvas,
            ctx,
            curr_right,
            ry + px(5.5),
            px(14.5),
            if highlight_curr && curr_text != "—" {
                palette.series_current
            } else if curr_text == "—" {
                palette.ink_3
            } else {
                palette.ink_1
            },
            &curr_text,
            px(72.0),
            TextAnchor::RightTop,
        );
        draw_bold(
            canvas,
            ctx,
            all_right,
            ry + px(5.5),
            px(14.5),
            if all_text == "—" {
                palette.ink_3
            } else {
                palette.ink_1
            },
            &all_text,
            px(72.0),
            TextAnchor::RightTop,
        );
    }

    // 与左卡完全对齐的水平中轴发丝线
    let split_y = rect.y + ROW1_SPLIT_OFFSET;
    canvas.stroke_line(
        Point::new(inner_x, split_y),
        Point::new(inner_right, split_y),
        Stroke::new(1.0, palette.hairline),
    );

    // 下半区：直接内聚的近 14 日消息发送双曲线
    draw_text(
        canvas,
        ctx,
        inner_x,
        split_y + px(13.0),
        px(11.0),
        palette.ink_2,
        "近 14 日消息发送",
        px(150.0),
        TextAnchor::LeftTop,
    );

    if let (Some(c), Some(a)) = (curr, all)
        && a.sent > 0
    {
        let share = (c.sent as f64 / a.sent as f64 * 100.0).min(100.0);
        draw_text(
            canvas,
            ctx,
            inner_right,
            split_y + px(13.5),
            px(10.5),
            palette.accent,
            &format!("当前占 {share:.0}%"),
            px(110.0),
            TextAnchor::RightTop,
        );
    }

    let days: &[CardDay] = &card.daily[..card.daily.len().min(MAX_DAYS)];
    let plot = Rect::new(
        inner_x + px(36.0),
        split_y + px(38.0),
        rect.width - pad * 2.0 - px(40.0),
        px(104.0),
    );
    draw_sent_lines_in_plot(canvas, ctx, plot, days, palette);
}

fn draw_sent_lines_in_plot(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    plot: Rect,
    days: &[CardDay],
    palette: &Palette,
) {
    if days.is_empty() {
        draw_text(
            canvas,
            ctx,
            plot.x + plot.width / 2.0,
            plot.y + plot.height / 2.0 - px(7.0),
            px(12.0),
            palette.ink_3,
            "暂无近 14 日数据",
            px(160.0),
            TextAnchor::CenterTop,
        );
        return;
    }

    let peak = days
        .iter()
        .map(|d| d.all_sent.max(d.current_sent))
        .max()
        .unwrap_or(0);
    let y_max = nice_max(peak);
    draw_chart_y_grid(canvas, ctx, plot, y_max, palette);

    let count = days.len();
    let all_pts: Vec<Point> = days
        .iter()
        .enumerate()
        .map(|(i, day)| {
            let x = chart_x(i, count, plot.x + px(4.0), plot.right() - px(4.0));
            let ratio = (day.all_sent as f64 / y_max).clamp(0.0, 1.0) as f32;
            Point::new(x, plot.bottom() - ratio * plot.height)
        })
        .collect();

    let curr_pts: Vec<Point> = days
        .iter()
        .enumerate()
        .map(|(i, day)| {
            let x = chart_x(i, count, plot.x + px(4.0), plot.right() - px(4.0));
            let ratio = (day.current_sent as f64 / y_max).clamp(0.0, 1.0) as f32;
            Point::new(x, plot.bottom() - ratio * plot.height)
        })
        .collect();

    if all_pts.len() >= 2 {
        let mut poly = Vec::with_capacity(all_pts.len() + 2);
        poly.extend_from_slice(&all_pts);
        poly.push(Point::new(all_pts[all_pts.len() - 1].x, plot.bottom()));
        poly.push(Point::new(all_pts[0].x, plot.bottom()));
        canvas.fill_polygon(&poly, palette.series_primary_fill);
        canvas.stroke_polyline(&all_pts, Stroke::new(px(1.9), palette.series_primary));
    }
    if let Some(last) = all_pts.last() {
        canvas.fill_circle(last.x, last.y, px(5.0), palette.series_primary_halo);
        canvas.fill_circle(last.x, last.y, px(2.8), palette.series_primary);
    }

    let has_current = days.iter().any(|d| d.current_sent > 0);
    if has_current {
        if curr_pts.len() >= 2 {
            canvas.stroke_polyline(&curr_pts, Stroke::new(px(1.75), palette.series_current));
        }
        if let Some(last) = curr_pts.last() {
            canvas.fill_circle(last.x, last.y, px(4.8), palette.series_current_halo);
            canvas.fill_circle(last.x, last.y, px(2.6), palette.series_current);
        }
    }

    draw_x_axis_labels(canvas, ctx, plot, days, false, palette);
}

/// Row 2 左卡（66% 宽，与 Row 1 错缝咬合）：三联 270° 矢量圆弧仪表 + 底部 RSS 常驻内存带。
fn draw_row2_host_dials(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    card: &StatusCard,
    palette: &Palette,
) {
    let rect = Rect::new(MARGIN, ROW2_Y, ROW2_LEFT_W, ROW2_H);
    draw_bento_card(canvas, rect, palette);

    let pad = px(22.0);
    let inner_x = rect.x + pad;
    let inner_right = rect.right() - pad;

    draw_indexed_title(
        canvas,
        ctx,
        inner_x,
        rect.y + px(16.0),
        "03",
        "宿主机资源",
        px(200.0),
        palette,
    );

    let max_load = [
        card.vitals.cpu_percent,
        card.vitals.mem_percent,
        card.vitals.disk_percent,
    ]
    .into_iter()
    .flatten()
    .filter(|p| p.is_finite())
    .fold(0.0_f32, f32::max);
    let (health_text, health_color) = if max_load >= 90.0 {
        ("高负载告警", palette.warn_rose)
    } else if max_load >= 75.0 {
        ("负载偏高", palette.warn_amber)
    } else {
        ("运行平稳", palette.ink_3)
    };
    draw_text(
        canvas,
        ctx,
        inner_right,
        rect.y + px(17.0),
        px(10.5),
        health_color,
        health_text,
        px(120.0),
        TextAnchor::RightTop,
    );

    // 三联 270° 矢量精密仪表环（CPU / 系统内存 / 数据盘）
    let col_w = (rect.width - pad * 2.0) / 3.0;
    let dial_cy = rect.y + px(88.0);
    let dial_r = px(32.0);

    let cpu_sub = card
        .vitals
        .cpu_percent
        .filter(|p| p.is_finite())
        .map(|p| {
            if p >= 85.0 {
                "负载偏高"
            } else if p >= 60.0 {
                "中等负载"
            } else {
                "负载正常"
            }
        })
        .unwrap_or("采样不可用");
    let mem_pct_label = card
        .vitals
        .mem_percent
        .filter(|p| p.is_finite())
        .map(|p| format!("{:.0}%", p.clamp(0.0, 100.0)))
        .unwrap_or_else(|| "—".to_owned());
    let disk_pct_label = card
        .vitals
        .disk_percent
        .filter(|p| p.is_finite())
        .map(|p| format!("{:.0}%", p.clamp(0.0, 100.0)))
        .unwrap_or_else(|| "—".to_owned());

    let gauges = [
        (
            "CPU",
            card.vitals.cpu_value.as_str(),
            card.vitals.cpu_percent,
            cpu_sub,
        ),
        (
            "系统内存",
            mem_pct_label.as_str(),
            card.vitals.mem_percent,
            card.vitals.mem_value.as_str(),
        ),
        (
            "数据盘",
            disk_pct_label.as_str(),
            card.vitals.disk_percent,
            card.vitals.disk_value.as_str(),
        ),
    ];

    for (idx, (label, center_val, pct, detail)) in gauges.into_iter().enumerate() {
        let cx = inner_x + col_w * (idx as f32 + 0.5);
        draw_arc_dial(
            canvas, ctx, cx, dial_cy, dial_r, label, center_val, pct, detail, col_w, palette,
        );
    }

    // 底部内聚 RSS 进程常驻内存条
    let footer_top = rect.bottom() - px(42.0);
    canvas.fill_rounded_rect(
        Rect::new(rect.x + 1.0, footer_top, rect.width - 2.0, px(41.0)),
        Radius::new(0.0, 0.0, CARD_RADIUS - 1.0, CARD_RADIUS - 1.0),
        palette.micro_footer_bg,
    );
    canvas.stroke_line(
        Point::new(rect.x + 1.0, footer_top),
        Point::new(rect.right() - 1.0, footer_top),
        Stroke::new(1.0, palette.hairline),
    );
    draw_text(
        canvas,
        ctx,
        inner_x,
        footer_top + px(13.0),
        px(11.5),
        palette.ink_2,
        "进程常驻内存 · RSS",
        px(180.0),
        TextAnchor::LeftTop,
    );

    let rss_note = card.vitals.rss_note.trim();
    if rss_note.is_empty() {
        draw_bold(
            canvas,
            ctx,
            inner_right,
            footer_top + px(11.5),
            px(13.5),
            palette.ink_1,
            &card.vitals.rss_value,
            px(180.0),
            TextAnchor::RightTop,
        );
    } else {
        let note_metrics = draw_text(
            canvas,
            ctx,
            inner_right,
            footer_top + px(13.5),
            px(11.0),
            palette.ink_3,
            rss_note,
            px(160.0),
            TextAnchor::RightTop,
        );
        draw_bold(
            canvas,
            ctx,
            inner_right - note_metrics.width - px(10.0),
            footer_top + px(11.5),
            px(13.5),
            palette.ink_1,
            &card.vitals.rss_value,
            px(120.0),
            TextAnchor::RightTop,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "圆弧仪表绘制函数直白映射圆心、半径、指标文本与色板"
)]
fn draw_arc_dial(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    cx: f32,
    cy: f32,
    radius: f32,
    label: &str,
    center_value: &str,
    percent: Option<f32>,
    detail: &str,
    col_width: f32,
    palette: &Palette,
) {
    let thickness = px(4.5);
    // 270° 底部开口仪表盘：从 135°（左下）顺时针扫到 45°（右下）
    canvas.stroke_arc(
        cx,
        cy,
        radius,
        135.0,
        270.0,
        Stroke::new(thickness, palette.dial_track),
    );
    if let Some(pct) = percent.filter(|p| p.is_finite()) {
        let clamped = pct.clamp(0.0, 100.0);
        if clamped > 0.0 {
            let sweep = (270.0 * clamped / 100.0).max(4.0);
            let arc_color = if clamped >= 90.0 {
                palette.warn_rose
            } else if clamped >= 75.0 {
                palette.warn_amber
            } else {
                palette.dial_fill
            };
            canvas.stroke_arc(
                cx,
                cy,
                radius,
                135.0,
                sweep,
                Stroke::new(thickness, arc_color),
            );
        }
    }

    draw_bold(
        canvas,
        ctx,
        cx,
        cy - px(11.0),
        px(14.5),
        palette.ink_1,
        center_value,
        radius * 1.65,
        TextAnchor::CenterTop,
    );
    draw_text(
        canvas,
        ctx,
        cx,
        cy + px(8.0),
        px(9.5),
        palette.ink_3,
        label,
        radius * 1.65,
        TextAnchor::CenterTop,
    );
    draw_text(
        canvas,
        ctx,
        cx,
        cy + radius + px(8.0),
        px(11.0),
        palette.ink_2,
        detail,
        col_width - px(10.0),
        TextAnchor::CenterTop,
    );
}

/// Row 2 右卡（34% 宽）：独立聚焦的运行时回调吞吐模块。
fn draw_row2_runtime_engine(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    card: &StatusCard,
    palette: &Palette,
) {
    let rect = Rect::new(
        MARGIN + ROW2_LEFT_W + CARD_GAP,
        ROW2_Y,
        ROW2_RIGHT_W,
        ROW2_H,
    );
    draw_bento_card(canvas, rect, palette);

    let pad = px(20.0);
    let inner_x = rect.x + pad;
    let inner_right = rect.right() - pad;

    draw_indexed_title(
        canvas,
        ctx,
        inner_x,
        rect.y + px(16.0),
        "04",
        "调度与吞吐",
        rect.width - pad * 2.0,
        palette,
    );

    if let Some(cb) = card.callbacks.as_ref() {
        draw_bold(
            canvas,
            ctx,
            inner_x,
            rect.y + px(44.0),
            px(30.0),
            palette.ink_1,
            &format_commas(cb.completed),
            rect.width - pad * 2.0,
            TextAnchor::LeftTop,
        );
        draw_text(
            canvas,
            ctx,
            inner_x,
            rect.y + px(83.0),
            px(10.5),
            palette.ink_3,
            "本次启动累计完成回调",
            rect.width - pad * 2.0,
            TextAnchor::LeftTop,
        );

        let split_y = rect.y + px(108.0);
        canvas.stroke_line(
            Point::new(inner_x, split_y),
            Point::new(inner_right, split_y),
            Stroke::new(1.0, palette.hairline),
        );

        let rows = [
            ("正在执行", format_commas(cb.in_flight), cb.in_flight > 0),
            ("平均耗时", format!("{:.1} ms", cb.average_ms), false),
            ("最大耗时", format!("{:.1} ms", cb.max_ms), false),
        ];
        for (idx, (label, val, accent_val)) in rows.into_iter().enumerate() {
            let ry = split_y + px(13.0) + idx as f32 * px(26.5);
            draw_text(
                canvas,
                ctx,
                inner_x,
                ry + px(1.0),
                px(11.5),
                palette.ink_2,
                label,
                px(92.0),
                TextAnchor::LeftTop,
            );
            draw_bold(
                canvas,
                ctx,
                inner_right,
                ry,
                px(13.0),
                if accent_val {
                    palette.accent
                } else {
                    palette.ink_1
                },
                &val,
                px(110.0),
                TextAnchor::RightTop,
            );
        }
    } else {
        draw_bold(
            canvas,
            ctx,
            inner_x,
            rect.y + px(54.0),
            px(30.0),
            palette.ink_3,
            "—",
            px(80.0),
            TextAnchor::LeftTop,
        );
        draw_text(
            canvas,
            ctx,
            inner_x,
            rect.y + px(98.0),
            px(11.5),
            palette.ink_3,
            "本次运行暂无回调记录",
            rect.width - pad * 2.0,
            TextAnchor::LeftTop,
        );
    }
}

/// Row 3 可选插件统计：整板建筑毛玻璃 + 极细 0.5pt 发丝线分隔，与 `nuono 帮助` 保持同一视觉家族。
fn draw_row3_plugins_sheet(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    start_y: f32,
    height: f32,
    card: &StatusCard,
    plugin_count: usize,
    palette: &Palette,
) {
    let rect = Rect::new(MARGIN, start_y, PANEL_WIDTH, height);
    draw_bento_card(canvas, rect, palette);

    let pad = px(22.0);
    let inner_x = rect.x + pad;
    let inner_right = rect.right() - pad;

    draw_indexed_title(
        canvas,
        ctx,
        inner_x,
        rect.y + px(13.5),
        "05",
        "插件运行统计",
        px(240.0),
        palette,
    );
    draw_text(
        canvas,
        ctx,
        inner_right,
        rect.y + px(14.5),
        px(10.5),
        palette.ink_3,
        &format!("共 {plugin_count} 个已上报扩展"),
        px(160.0),
        TextAnchor::RightTop,
    );

    let list_top = rect.y + PLUGIN_SHEET_HEADER_H;
    for (idx, plugin) in card.plugins.iter().take(plugin_count).enumerate() {
        let row_y = list_top + idx as f32 * PLUGIN_ITEM_H;
        canvas.stroke_line(
            Point::new(inner_x, row_y),
            Point::new(inner_right, row_y),
            Stroke::new(1.0, palette.hairline),
        );

        let tile_size = px(36.0);
        let tile = Rect::new(
            inner_x,
            row_y + (PLUGIN_ITEM_H - tile_size) / 2.0,
            tile_size,
            tile_size,
        );
        canvas.fill_rounded_rect(tile, Radius::uniform(px(9.0)), palette.plugin_tile_bg);
        let initial = plugin
            .name
            .trim()
            .chars()
            .next()
            .unwrap_or('P')
            .to_uppercase()
            .to_string();
        draw_bold(
            canvas,
            ctx,
            tile.x + tile_size / 2.0,
            tile.y + px(8.5),
            px(14.5),
            if plugin.unavailable {
                palette.warn_amber
            } else {
                palette.ink_1
            },
            &initial,
            px(26.0),
            TextAnchor::CenterTop,
        );

        let name_x = inner_x + tile_size + px(14.0);
        draw_bold(
            canvas,
            ctx,
            name_x,
            row_y + px(13.0),
            px(15.0),
            palette.ink_1,
            &plugin.name,
            px(220.0),
            TextAnchor::LeftTop,
        );
        draw_text(
            canvas,
            ctx,
            name_x,
            row_y + px(35.0),
            px(11.0),
            palette.ink_3,
            "公开指标快照",
            px(160.0),
            TextAnchor::LeftTop,
        );

        if plugin.unavailable || plugin.metrics.is_empty() {
            let status_text = if plugin.unavailable {
                plugin.status.as_deref().unwrap_or("统计暂不可用")
            } else {
                "暂无运行指标"
            };
            draw_text(
                canvas,
                ctx,
                inner_right,
                row_y + px(23.0),
                px(12.5),
                if plugin.unavailable {
                    palette.warn_amber
                } else {
                    palette.ink_3
                },
                status_text,
                px(280.0),
                TextAnchor::RightTop,
            );
            continue;
        }

        let metrics: Vec<&CardMetric> = plugin.metrics.iter().take(MAX_PLUGIN_METRICS).collect();
        let right_zone_w = (PANEL_WIDTH - px(310.0)).max(px(200.0));
        let col_w = (right_zone_w / metrics.len() as f32).min(px(116.0));
        let total_w = col_w * metrics.len() as f32;
        let zone_start_x = inner_right - total_w;

        for (m_idx, metric) in metrics.into_iter().enumerate() {
            let col_right = zone_start_x + (m_idx + 1) as f32 * col_w;
            draw_bold(
                canvas,
                ctx,
                col_right,
                row_y + px(13.0),
                px(15.5),
                palette.ink_1,
                &metric.value,
                col_w - px(10.0),
                TextAnchor::RightTop,
            );
            draw_text(
                canvas,
                ctx,
                col_right,
                row_y + px(36.0),
                px(10.5),
                palette.ink_3,
                &metric.label,
                col_w - px(10.0),
                TextAnchor::RightTop,
            );
        }
    }
}

fn draw_legend_item_right(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    right_x: f32,
    y: f32,
    label: &str,
    dot_color: Color,
    text_color: Color,
) {
    let style = single_line_style(px(10.5), text_color, px(56.0), TextAnchor::RightTop);
    let m = ctx.measure(label, &style);
    canvas.fill_circle(right_x - m.width - px(7.5), y + px(6.5), px(2.8), dot_color);
    draw_text(
        canvas,
        ctx,
        right_x,
        y,
        px(10.5),
        text_color,
        label,
        px(56.0),
        TextAnchor::RightTop,
    );
}

fn draw_chart_y_grid(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    plot: Rect,
    y_max: f64,
    palette: &Palette,
) {
    for (step, ratio) in [1.0_f32, 0.5, 0.0].into_iter().enumerate() {
        let y = plot.y + plot.height * (1.0 - ratio);
        canvas.stroke_line(
            Point::new(plot.x, y),
            Point::new(plot.right(), y),
            Stroke::new(
                1.0,
                if step == 2 {
                    palette.gridline_base
                } else {
                    palette.gridline
                },
            ),
        );
        let tick = compact_count(y_max * f64::from(ratio));
        draw_text(
            canvas,
            ctx,
            plot.x - px(7.0),
            y - px(5.5),
            px(9.5),
            palette.ink_3,
            &tick,
            px(34.0),
            TextAnchor::RightTop,
        );
    }
}

fn draw_x_axis_labels(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    plot: Rect,
    days: &[CardDay],
    is_bar: bool,
    palette: &Palette,
) {
    let count = days.len();
    if count == 0 {
        return;
    }
    let label_y = plot.bottom() + px(7.0);
    let slot_w = plot.width / count as f32;
    let x_for = |idx: usize| {
        if is_bar {
            plot.x + idx as f32 * slot_w + slot_w / 2.0
        } else {
            chart_x(idx, count, plot.x + px(4.0), plot.right() - px(4.0))
        }
    };

    if count == 1 {
        draw_text(
            canvas,
            ctx,
            x_for(0),
            label_y,
            px(9.5),
            palette.ink_2,
            "今日",
            px(44.0),
            TextAnchor::CenterTop,
        );
        return;
    }

    draw_text(
        canvas,
        ctx,
        plot.x,
        label_y,
        px(9.5),
        palette.ink_3,
        &days[0].label,
        px(54.0),
        TextAnchor::LeftTop,
    );
    if count >= 5 {
        let mid = count / 2;
        draw_text(
            canvas,
            ctx,
            x_for(mid),
            label_y,
            px(9.5),
            palette.ink_3,
            &days[mid].label,
            px(54.0),
            TextAnchor::CenterTop,
        );
    }
    draw_bold(
        canvas,
        ctx,
        plot.right(),
        label_y,
        px(9.5),
        palette.ink_2,
        "今日",
        px(44.0),
        TextAnchor::RightTop,
    );
}

fn draw_dashed_hline(canvas: &mut NuonoCanvas, x0: f32, x1: f32, y: f32, color: Color) {
    let dash = px(4.0);
    let gap = px(3.5);
    let mut x = x0;
    let stroke = Stroke::new(1.0, color);
    while x < x1 {
        let end = (x + dash).min(x1);
        canvas.stroke_line(Point::new(x, y), Point::new(end, y), stroke);
        x += dash + gap;
    }
}

fn format_dau_delta(inter: &InteractionBlock, palette: &Palette) -> (String, Color, Color) {
    if inter.yesterday_dau == 0 {
        if inter.dau == 0 {
            return (
                "持平昨日".into(),
                palette.delta_flat_bg,
                palette.delta_flat_ink,
            );
        }
        return (
            format!("+{} 新增", format_commas(inter.dau)),
            palette.delta_up_bg,
            palette.delta_up_ink,
        );
    }
    let diff = inter.dau as f64 - inter.yesterday_dau as f64;
    let pct = diff / inter.yesterday_dau as f64 * 100.0;
    if pct.abs() < 0.05 {
        (
            "持平昨日".into(),
            palette.delta_flat_bg,
            palette.delta_flat_ink,
        )
    } else if pct > 0.0 {
        (
            format!("+{pct:.1}% 较昨日"),
            palette.delta_up_bg,
            palette.delta_up_ink,
        )
    } else {
        (
            format!("{pct:.1}% 较昨日"),
            palette.delta_down_bg,
            palette.delta_down_ink,
        )
    }
}

fn draw_footer(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    footer_y: f32,
    card: &StatusCard,
    palette: &Palette,
) {
    canvas.stroke_line(
        Point::new(MARGIN, footer_y),
        Point::new(WIDTH as f32 - MARGIN, footer_y),
        Stroke::new(1.0, palette.hairline),
    );
    let left_text = if card.timestamp_label.trim().is_empty() {
        "nuono runtime".to_owned()
    } else {
        format!("nuono runtime · {} UTC+08", card.timestamp_label.trim())
    };
    draw_text(
        canvas,
        ctx,
        MARGIN,
        footer_y + px(15.0),
        px(11.5),
        palette.footer_ink,
        &left_text,
        PANEL_WIDTH - FOOTER_WORDMARK_W as f32 - px(24.0),
        TextAnchor::LeftTop,
    );
    if let Ok(svg) = SvgIcon::from_bytes_padded(
        NUONO_BRAND_WORDMARK_SVG,
        FOOTER_WORDMARK_W,
        FOOTER_WORDMARK_H,
        px(0.5),
    ) {
        let logo_x = (WIDTH as f32 - MARGIN - FOOTER_WORDMARK_W as f32).round() as i32;
        let logo_y = (footer_y + px(14.0)).round() as i32;
        canvas.paste_svg_tinted(&svg, logo_x, logo_y, palette.footer_wordmark);
    }
}

fn single_line_style(size: f32, color: Color, max_width: f32, anchor: TextAnchor) -> TextStyle {
    single_line_style_weighted(size, color, max_width, anchor, FontWeight::Regular)
}

fn single_line_style_weighted(
    size: f32,
    color: Color,
    max_width: f32,
    anchor: TextAnchor,
    weight: FontWeight,
) -> TextStyle {
    TextStyle::new(size, color)
        .weight(weight)
        .max_width(max_width.max(1.0))
        .overflow(TextOverflow::Ellipsis { max_lines: 1 })
        .anchor(anchor)
}

#[expect(
    clippy::too_many_arguments,
    reason = "单行文字绘制函数直白映射坐标、字号、颜色与对齐方式"
)]
fn draw_text(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    x: f32,
    y: f32,
    size: f32,
    color: Color,
    value: &str,
    max_width: f32,
    anchor: TextAnchor,
) -> TextMetrics {
    draw_text_weighted(
        canvas,
        ctx,
        x,
        y,
        size,
        color,
        value,
        max_width,
        anchor,
        FontWeight::Regular,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "粗体单行文字绘制函数直白映射坐标、字号、颜色与对齐方式"
)]
fn draw_bold(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    x: f32,
    y: f32,
    size: f32,
    color: Color,
    value: &str,
    max_width: f32,
    anchor: TextAnchor,
) -> TextMetrics {
    draw_text_weighted(
        canvas,
        ctx,
        x,
        y,
        size,
        color,
        value,
        max_width,
        anchor,
        FontWeight::Bold,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "带字重的单行文字绘制函数直白映射坐标、字号、字重、颜色与对齐方式"
)]
fn draw_text_weighted(
    canvas: &mut NuonoCanvas,
    ctx: &mut TextContext,
    x: f32,
    y: f32,
    size: f32,
    color: Color,
    value: &str,
    max_width: f32,
    anchor: TextAnchor,
    weight: FontWeight,
) -> TextMetrics {
    if max_width <= 0.0 {
        return TextMetrics::default();
    }
    let normalized = normalize_single_line(value);
    let style = single_line_style_weighted(size, color, max_width, anchor, weight);
    canvas.draw_text_with_context(ctx, &normalized, x, y, &style)
}

fn normalize_single_line(value: &str) -> String {
    value
        .chars()
        .take(1024)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn chart_x(index: usize, count: usize, left: f32, right: f32) -> f32 {
    if count <= 1 {
        (left + right) / 2.0
    } else {
        left + (right - left) * index as f32 / (count - 1) as f32
    }
}

fn nice_max(value: u64) -> f64 {
    let value = value.max(1) as f64;
    let magnitude = 10.0_f64.powf(value.log10().floor());
    let leading = value / magnitude;
    let step = if leading <= 1.0 {
        1.0
    } else if leading <= 2.0 {
        2.0
    } else if leading <= 5.0 {
        5.0
    } else {
        10.0
    };
    magnitude * step
}

fn compact_count(value: f64) -> String {
    if value >= 100_000_000.0 {
        format!("{:.1}亿", value / 100_000_000.0)
    } else if value >= 10_000.0 {
        format!("{:.1}万", value / 10_000.0)
    } else if value >= 1_000.0 {
        format!("{:.1}千", value / 1_000.0)
    } else if value > 0.0 && value < 1.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.0}")
    }
}

fn format_commas(value: u64) -> String {
    let raw = value.to_string();
    let len = raw.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in raw.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview_card(appearance: HelpAppearance) -> StatusCard {
        StatusCard {
            appearance,
            background: None,
            background_blur: DEFAULT_HELP_BACKGROUND_BLUR,
            bot_avatar: None,
            version: "v0.0.27".into(),
            instance_label: "实例 2963217494".into(),
            timestamp_label: "2026-12-24 16:39".into(),
            uptime: "3天 14:28".into(),
            interaction: Some(InteractionBlock {
                dau: 142,
                yesterday_dau: 120,
                wau: 418,
                mau: 892,
            }),
            today_current: Some(TodayScope {
                received: 1284,
                sent: 312,
                commands: 86,
                active_groups: 9,
            }),
            today_all: Some(TodayScope {
                received: 3842,
                sent: 946,
                commands: 214,
                active_groups: 24,
            }),
            daily: (0..14)
                .map(|day| CardDay {
                    label: format!("12-{:02}", 11 + day),
                    interaction_dau: [
                        82, 98, 90, 128, 114, 144, 120, 160, 118, 148, 134, 186, 120, 142,
                    ][day],
                    all_sent: [
                        420, 510, 480, 690, 620, 810, 720, 890, 740, 930, 840, 1020, 870, 946,
                    ][day],
                    current_sent: [
                        140, 178, 162, 238, 212, 275, 240, 295, 248, 310, 282, 342, 290, 312,
                    ][day],
                })
                .collect(),
            vitals: SystemVitals {
                cpu_value: "18.4%".into(),
                cpu_percent: Some(18.4),
                mem_value: "2.5 / 4.0G".into(),
                mem_percent: Some(62.5),
                disk_value: "23.1 / 50.0G".into(),
                disk_percent: Some(46.2),
                rss_value: "142 MiB".into(),
                rss_note: "占系统内存 3.5%".into(),
            },
            callbacks: Some(CallbackSummary {
                completed: 4812,
                in_flight: 1,
                average_ms: 18.4,
                max_ms: 246.0,
            }),
            plugins: vec![CardPlugin {
                name: "LinkShowNN".into(),
                metrics: vec![
                    CardMetric {
                        label: "今日解析".into(),
                        value: "428".into(),
                    },
                    CardMetric {
                        label: "成功率".into(),
                        value: "99.1%".into(),
                    },
                    CardMetric {
                        label: "平均耗时".into(),
                        value: "1.2 s".into(),
                    },
                ],
                unavailable: false,
                status: None,
            }],
        }
    }

    #[test]
    fn layout_caps_untrusted_plugin_count_and_hides_empty_section() {
        let mut card = preview_card(HelpAppearance::Dark);
        card.plugins = vec![CardPlugin::default(); 10_000];
        let capped = Layout::new(&card);
        assert_eq!(capped.plugin_count, MAX_PLUGINS);
        assert!(capped.height <= pxu(2_800), "height was {}", capped.height);

        card.plugins.clear();
        let compact = Layout::new(&card);
        assert!(compact.plugins_y.is_none());
        assert_eq!(compact.plugin_count, 0);
        assert!(compact.height < pxu(900));
    }

    #[test]
    fn chart_scale_covers_values_and_single_day_is_centered() {
        for value in [0, 1, 9, 17, 775, 1_234, 100_000, u64::MAX] {
            assert!(nice_max(value) >= value.max(1) as f64);
        }
        assert_eq!(chart_x(0, 1, 100.0, 900.0), 500.0);
        assert_eq!(chart_x(0, 14, 100.0, 900.0), 100.0);
        assert_eq!(chart_x(13, 14, 100.0, 900.0), 900.0);
        assert_eq!(format_commas(0), "0");
        assert_eq!(format_commas(1284), "1,284");
        assert_eq!(format_commas(1_234_567), "1,234,567");
    }

    #[test]
    fn renderer_handles_empty_data_non_finite_percentages_and_square_corners() {
        let card = StatusCard {
            appearance: HelpAppearance::Light,
            vitals: SystemVitals {
                cpu_value: "未知".into(),
                cpu_percent: Some(f32::NAN),
                mem_value: "未知".into(),
                mem_percent: Some(f32::INFINITY),
                ..SystemVitals::default()
            },
            ..StatusCard::default()
        };
        let image = render(&card).unwrap();
        assert_eq!(image.width(), WIDTH);
        assert_eq!(image.height(), Layout::new(&card).height);
        // 0px 直角外框：四角及全部像素保持完全不透明，确保 JPEG/WebP 编码无白角。
        assert!(
            image
                .to_rgba8()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 255)
        );
    }

    /// 配合环境变量 `NUONO_STATUS_PREVIEW_DIR=/absolute/dir` 与 `--ignored` 运行，
    /// 生成深色与浅色两版实图渲染预览（可选 `NUONO_STATUS_PREVIEW_BG` / `NUONO_STATUS_PREVIEW_BLUR` / `NUONO_STATUS_PREVIEW_AVATAR`）。
    #[test]
    #[ignore = "writes simulated status card visual review PNGs when explicitly requested"]
    fn write_simulated_status_preview() {
        let dir = std::env::var_os("NUONO_STATUS_PREVIEW_DIR")
            .expect("set NUONO_STATUS_PREVIEW_DIR to the preview directory");
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bg = std::env::var_os("NUONO_STATUS_PREVIEW_BG")
            .map(|p| std::fs::read(p).expect("read NUONO_STATUS_PREVIEW_BG"));
        let blur = std::env::var("NUONO_STATUS_PREVIEW_BLUR")
            .ok()
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(DEFAULT_HELP_BACKGROUND_BLUR);
        let avatar = std::env::var_os("NUONO_STATUS_PREVIEW_AVATAR")
            .map(|p| std::fs::read(p).expect("read NUONO_STATUS_PREVIEW_AVATAR"));
        for (appearance, name) in [
            (HelpAppearance::Dark, "status-dark.png"),
            (HelpAppearance::Light, "status-light.png"),
        ] {
            let mut card = preview_card(appearance);
            card.background = bg.clone();
            card.background_blur = blur;
            card.bot_avatar = avatar.clone();
            render(&card).unwrap().save(dir.join(name)).unwrap();
        }
    }
}
