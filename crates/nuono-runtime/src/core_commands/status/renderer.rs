//! 系统状态快照的独立有界图片渲染器。
//!
//! 本模块不依赖数据库、宿主运行环境或插件 SDK；
//! 状态数据采集与最终图片编码均由调用方负责。

use anyhow::{Context, Result};
use nuono_canvas::{
    Canvas as NuonoCanvas, Color, Image, Point, Radius, Rect, Stroke, TextAnchor, TextMetrics,
    TextOverflow, TextStyle,
};

#[derive(Clone, Debug, Default)]
pub(super) struct StatusCard {
    pub subtitle: String,
    pub uptime: String,
    pub system: Vec<CardMetric>,
    pub current: Option<Vec<CardMetric>>,
    pub all: Option<Vec<CardMetric>>,
    pub traffic: Vec<CardMetric>,
    pub daily: Vec<CardDay>,
    pub plugins: Vec<CardPlugin>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct CardMetric {
    pub label: String,
    pub value: String,
    pub percent: Option<f32>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct CardDay {
    pub label: String,
    pub current_sent: u64,
    pub all_sent: u64,
    pub all_users: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct CardPlugin {
    pub name: String,
    pub metrics: Vec<CardMetric>,
    pub unavailable: bool,
    pub status: Option<String>,
}

const WIDTH: u32 = 1000;
const MARGIN: f32 = 40.0;
const PANEL_WIDTH: f32 = WIDTH as f32 - MARGIN * 2.0;
const MAX_PLUGINS: usize = 24;
const MAX_PLUGIN_METRICS: usize = 6;
const MAX_NOTES: usize = 6;
const MAX_DAYS: usize = 14;
const BACKGROUND: Color = Color::rgb(244, 247, 253);
const WHITE: Color = Color::rgb(255, 255, 255);
const INK: Color = Color::rgb(28, 43, 75);
const MUTED: Color = Color::rgb(113, 126, 149);
const FAINT: Color = Color::rgb(229, 235, 245);
const BLUE: Color = Color::rgb(67, 88, 214);
const TEAL: Color = Color::rgb(12, 164, 157);
const PURPLE: Color = Color::rgb(153, 105, 208);
const AMBER: Color = Color::rgb(205, 135, 53);

/// 在分配位图内存前预先算好各区块坐标；列表项数量不会撑大固定画布尺寸，确保内存占用有界。
#[derive(Debug)]
struct Layout {
    system: f32,
    current: Option<f32>,
    all: Option<f32>,
    today: Option<f32>,
    traffic: f32,
    daily: f32,
    plugins: f32,
    notes: f32,
    footer: f32,
    plugin_count: usize,
    note_count: usize,
    height: u32,
}

impl Layout {
    fn new(card: &StatusCard) -> Self {
        let system = 268.0;
        let mut cursor = system + 264.0 + 28.0;
        let today = (card.current.is_some() || card.all.is_some()).then_some(cursor);
        if today.is_some() {
            cursor += 40.0;
        }
        let current = card.current.as_ref().map(|_| {
            let y = cursor;
            cursor += 144.0;
            y
        });
        let all = card.all.as_ref().map(|_| {
            let y = cursor;
            cursor += 144.0;
            y
        });
        if today.is_some() {
            cursor += 16.0;
        }
        let traffic = cursor;
        cursor += 194.0;
        let daily = cursor;
        cursor += 448.0;
        let plugins = cursor;
        let plugin_count = card.plugins.len().min(MAX_PLUGINS);
        let visible_rows = plugin_count.max(1);
        cursor += 40.0 + visible_rows as f32 * 114.0 - 10.0 + 28.0;
        let notes = cursor;
        let note_count = card.notes.len().min(MAX_NOTES);
        if note_count > 0 {
            cursor += 32.0 + note_count as f32 * 25.0;
        }
        let footer = cursor + 10.0;
        Self {
            system,
            current,
            all,
            today,
            traffic,
            daily,
            plugins,
            notes,
            footer,
            plugin_count,
            note_count,
            height: (footer + 46.0).ceil() as u32,
        }
    }
}

pub(super) fn render(card: &StatusCard) -> Result<Image> {
    let layout = Layout::new(card);
    let mut canvas = Canvas::new(WIDTH, layout.height)?;
    draw_header(&mut canvas, card);
    draw_system(&mut canvas, layout.system, &card.system);
    if let Some(y) = layout.today {
        canvas.section(y, "今日活动", "当日汇总 · 消息与命令");
    }
    if let (Some(y), Some(metrics)) = (layout.current, card.current.as_ref()) {
        draw_activity(&mut canvas, y, "当前机器人", metrics, TEAL);
    }
    if let (Some(y), Some(metrics)) = (layout.all, card.all.as_ref()) {
        draw_activity(&mut canvas, y, "全部机器人", metrics, BLUE);
    }
    draw_traffic(&mut canvas, layout.traffic, &card.traffic);
    draw_daily(&mut canvas, layout.daily, card);
    draw_plugins(&mut canvas, layout.plugins, card, layout.plugin_count);
    if layout.note_count > 0 {
        canvas.text(MARGIN + 4.0, layout.notes, 17.0, MUTED, "统计说明", 180.0);
        for (index, note) in card.notes.iter().take(MAX_NOTES).enumerate() {
            let y = layout.notes + 32.0 + index as f32 * 25.0;
            canvas.circle(MARGIN + 9.0, y + 8.0, 2.5, MUTED);
            canvas.text(MARGIN + 22.0, y, 16.0, MUTED, note, PANEL_WIDTH - 28.0);
        }
    }
    canvas.text_center(
        WIDTH as f32 / 2.0,
        layout.footer,
        15.0,
        MUTED,
        "Nuono · 宿主状态与插件公开统计",
        PANEL_WIDTH,
    );
    Ok(canvas.inner.into_image())
}

fn draw_header(canvas: &mut Canvas, card: &StatusCard) {
    canvas.panel(MARGIN, 40.0, PANEL_WIDTH, 202.0, 24.0);
    // 绘制轻量几何装饰图形，无需依赖外部图片素材即可保证卡片视觉效果。
    canvas.circle(917.0, 81.0, 53.0, Color::rgb(237, 241, 255));
    canvas.circle(881.0, 211.0, 27.0, Color::rgb(232, 249, 246));
    canvas.circle(946.0, 173.0, 9.0, Color::rgb(211, 233, 244));
    canvas.rounded(67.0, 69.0, 7.0, 42.0, 3.5, TEAL);
    canvas.text(89.0, 67.0, 45.0, INK, "Nuono 状态", 645.0);
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    canvas.rounded(794.0, 66.0, 135.0, 34.0, 12.0, BLUE);
    canvas.text_center(861.5, 74.0, 17.0, WHITE, &version, 115.0);
    canvas.text(69.0, 128.0, 20.0, MUTED, &card.subtitle, 812.0);
    canvas.rounded(68.0, 171.0, 760.0, 42.0, 12.0, Color::rgb(245, 248, 253));
    canvas.circle(87.0, 192.0, 4.0, TEAL);
    canvas.text(102.0, 182.0, 17.0, MUTED, "已运行", 70.0);
    canvas.text(179.0, 180.0, 20.0, INK, &card.uptime, 616.0);
}

fn draw_system(canvas: &mut Canvas, y: f32, metrics: &[CardMetric]) {
    canvas.section(y, "系统资源", "宿主当前资源快照");
    for index in 0..4 {
        let x = MARGIN + (index % 2) as f32 * 470.0;
        let row_y = y + 40.0 + (index / 2) as f32 * 116.0;
        canvas.panel(x, row_y, 450.0, 108.0, 18.0);
        let metric = metrics.get(index);
        let percent = metric
            .and_then(|metric| metric.percent)
            .filter(|p| p.is_finite());
        let color = match percent {
            Some(p) if p >= 90.0 => AMBER,
            Some(p) if p >= 75.0 => BLUE,
            _ => TEAL,
        };
        canvas.ring(x + 53.0, row_y + 54.0, 29.0, 5.0, FAINT, 100.0);
        if let Some(percent) = percent {
            canvas.ring(
                x + 53.0,
                row_y + 54.0,
                29.0,
                5.0,
                color,
                percent.clamp(0.0, 100.0),
            );
        }
        let gauge = percent
            .map(|percent| format!("{:.0}%", percent.clamp(0.0, 100.0)))
            .unwrap_or_else(|| "—".to_owned());
        canvas.text_center(x + 53.0, row_y + 45.0, 16.0, INK, &gauge, 52.0);
        canvas.text(
            x + 103.0,
            row_y + 24.0,
            17.0,
            MUTED,
            metric.map_or("暂无指标", |m| m.label.as_str()),
            322.0,
        );
        canvas.text(
            x + 103.0,
            row_y + 54.0,
            23.0,
            INK,
            metric.map_or("—", |m| m.value.as_str()),
            322.0,
        );
    }
}

fn draw_activity(canvas: &mut Canvas, y: f32, title: &str, metrics: &[CardMetric], color: Color) {
    canvas.panel(MARGIN, y, PANEL_WIDTH, 132.0, 18.0);
    canvas.rounded(MARGIN + 21.0, y + 20.0, 4.0, 19.0, 2.0, color);
    canvas.text(MARGIN + 37.0, y + 21.0, 17.0, color, title, 290.0);
    if metrics.is_empty() {
        canvas.text(
            MARGIN + 28.0,
            y + 69.0,
            19.0,
            MUTED,
            "暂无今日记录",
            PANEL_WIDTH - 56.0,
        );
        return;
    }
    let cell_width = (PANEL_WIDTH - 38.0) / 5.0;
    for (index, metric) in metrics.iter().take(5).enumerate() {
        let center = MARGIN + 19.0 + (index as f32 + 0.5) * cell_width;
        if index > 0 {
            canvas.line(
                center - cell_width / 2.0,
                y + 58.0,
                center - cell_width / 2.0,
                y + 111.0,
                1.0,
                FAINT,
            );
        }
        canvas.text_center(
            center,
            y + 58.0,
            31.0,
            INK,
            &metric.value,
            cell_width - 20.0,
        );
        canvas.text_center(
            center,
            y + 99.0,
            17.0,
            MUTED,
            &metric.label,
            cell_width - 20.0,
        );
    }
}

fn draw_traffic(canvas: &mut Canvas, y: f32, metrics: &[CardMetric]) {
    canvas.section(y, "处理概况", "本次进程 · 插件回调");
    canvas.panel(MARGIN, y + 40.0, PANEL_WIDTH, 126.0, 18.0);
    if metrics.is_empty() {
        canvas.text(
            MARGIN + 28.0,
            y + 94.0,
            19.0,
            MUTED,
            "暂无回调统计",
            PANEL_WIDTH - 56.0,
        );
        return;
    }
    let cell_width = (PANEL_WIDTH - 38.0) / 4.0;
    for (index, metric) in metrics.iter().take(4).enumerate() {
        let center = MARGIN + 19.0 + (index as f32 + 0.5) * cell_width;
        if index > 0 {
            canvas.line(
                center - cell_width / 2.0,
                y + 71.0,
                center - cell_width / 2.0,
                y + 141.0,
                1.0,
                FAINT,
            );
        }
        canvas.text_center(
            center,
            y + 72.0,
            29.0,
            BLUE,
            &metric.value,
            cell_width - 22.0,
        );
        canvas.text_center(
            center,
            y + 117.0,
            17.0,
            MUTED,
            &metric.label,
            cell_width - 22.0,
        );
    }
}

fn draw_daily(canvas: &mut Canvas, y: f32, card: &StatusCard) {
    canvas.section(y, "近 14 日活动", "消息发送与活跃用户");
    let panel_y = y + 40.0;
    canvas.panel(MARGIN, panel_y, PANEL_WIDTH, 380.0, 18.0);
    canvas.text(
        MARGIN + 24.0,
        panel_y + 22.0,
        18.0,
        INK,
        "消息发送量",
        180.0,
    );
    if card.current.is_some() {
        canvas.legend(566.0, panel_y + 23.0, TEAL, "当前机器人");
    }
    canvas.legend(752.0, panel_y + 23.0, BLUE, "全部机器人");
    let days = &card.daily[card.daily.len().saturating_sub(MAX_DAYS)..];
    let left = 116.0;
    let right = 913.0;
    let message_top = panel_y + 69.0;
    let message_bottom = panel_y + 203.0;
    let sent_max = nice_max(
        days.iter()
            .map(|day| {
                if card.current.is_some() {
                    day.all_sent.max(day.current_sent)
                } else {
                    day.all_sent
                }
            })
            .max()
            .unwrap_or(0),
    );
    draw_grid(canvas, left, right, message_top, message_bottom, sent_max);
    if card.current.is_some() {
        draw_series(
            canvas,
            days,
            left,
            right,
            message_top,
            message_bottom,
            sent_max,
            TEAL,
            |day| day.current_sent,
        );
    }
    draw_series(
        canvas,
        days,
        left,
        right,
        message_top,
        message_bottom,
        sent_max,
        BLUE,
        |day| day.all_sent,
    );
    canvas.text(
        MARGIN + 24.0,
        panel_y + 230.0,
        18.0,
        INK,
        "活跃用户 · 全部机器人",
        350.0,
    );
    canvas.circle(896.0, panel_y + 239.0, 4.0, PURPLE);
    let user_top = panel_y + 267.0;
    let user_bottom = panel_y + 321.0;
    let user_max = nice_max(days.iter().map(|day| day.all_users).max().unwrap_or(0));
    draw_grid(canvas, left, right, user_top, user_bottom, user_max);
    draw_series(
        canvas,
        days,
        left,
        right,
        user_top,
        user_bottom,
        user_max,
        PURPLE,
        |day| day.all_users,
    );
    if days.is_empty() {
        canvas.text_center(
            (left + right) / 2.0,
            message_top + 50.0,
            20.0,
            MUTED,
            "暂无历史记录",
            650.0,
        );
    } else {
        for (index, day) in days.iter().enumerate() {
            if index % 3 == 0 || index + 1 == days.len() {
                let x = chart_x(index, days.len(), left, right);
                canvas.text_center(x, user_bottom + 11.0, 14.0, MUTED, &day.label, 78.0);
            }
        }
    }
    canvas.text_center(
        WIDTH as f32 / 2.0,
        panel_y + 357.0,
        14.0,
        MUTED,
        "发送消息与活跃用户分别使用独立纵轴",
        800.0,
    );
}

fn draw_grid(canvas: &mut Canvas, left: f32, right: f32, top: f32, bottom: f32, maximum: f64) {
    for index in 0..=2 {
        let fraction = index as f32 / 2.0;
        let y = bottom - (bottom - top) * fraction;
        canvas.line(left, y, right, y, 1.0, FAINT);
        canvas.text_right(
            left - 16.0,
            y - 7.0,
            14.0,
            MUTED,
            &compact_count(maximum * fraction as f64),
            60.0,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_series(
    canvas: &mut Canvas,
    days: &[CardDay],
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    maximum: f64,
    color: Color,
    value: impl Fn(&CardDay) -> u64,
) {
    let mut previous = None;
    for (index, day) in days.iter().enumerate() {
        let x = chart_x(index, days.len(), left, right);
        let fraction = (value(day) as f64 / maximum).clamp(0.0, 1.0) as f32;
        let y = bottom - (bottom - top) * fraction;
        if let Some((previous_x, previous_y)) = previous {
            canvas.line(previous_x, previous_y, x, y, 2.5, color);
        }
        canvas.circle(x, y, 4.3, WHITE);
        canvas.circle(x, y, 2.9, color);
        previous = Some((x, y));
    }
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

fn draw_plugins(canvas: &mut Canvas, y: f32, card: &StatusCard, plugin_count: usize) {
    canvas.section(y, "插件公开统计", "由插件声明并提供");
    if plugin_count == 0 {
        canvas.panel(MARGIN, y + 40.0, PANEL_WIDTH, 104.0, 18.0);
        canvas.text(
            MARGIN + 28.0,
            y + 64.0,
            22.0,
            INK,
            "暂无可展示的插件统计",
            PANEL_WIDTH - 56.0,
        );
        canvas.text(
            MARGIN + 28.0,
            y + 99.0,
            16.0,
            MUTED,
            "插件尚未提供公开指标，或统计暂不可用",
            PANEL_WIDTH - 56.0,
        );
        return;
    }
    for (index, plugin) in card.plugins.iter().take(MAX_PLUGINS).enumerate() {
        let row_y = y + 40.0 + index as f32 * 114.0;
        canvas.panel(MARGIN, row_y, PANEL_WIDTH, 104.0, 18.0);
        let color = if plugin.unavailable { AMBER } else { BLUE };
        canvas.rounded(
            MARGIN + 18.0,
            row_y + 16.0,
            34.0,
            34.0,
            11.0,
            Color::rgb(238, 242, 254),
        );
        let initial = plugin.name.chars().next().unwrap_or('P').to_string();
        canvas.text_center(MARGIN + 35.0, row_y + 23.0, 20.0, color, &initial, 25.0);
        canvas.text(MARGIN + 18.0, row_y + 64.0, 17.0, INK, &plugin.name, 188.0);
        canvas.line(
            MARGIN + 221.0,
            row_y + 22.0,
            MARGIN + 221.0,
            row_y + 82.0,
            1.0,
            FAINT,
        );
        if plugin.unavailable || plugin.metrics.is_empty() {
            canvas.text(
                MARGIN + 252.0,
                row_y + 44.0,
                19.0,
                if plugin.unavailable { AMBER } else { MUTED },
                if plugin.unavailable {
                    plugin.status.as_deref().unwrap_or("暂时无法获取")
                } else {
                    "暂无公开数据"
                },
                PANEL_WIDTH - 280.0,
            );
            continue;
        }
        let count = plugin.metrics.len().min(MAX_PLUGIN_METRICS);
        let cell_width = (PANEL_WIDTH - 246.0) / count as f32;
        for (metric_index, metric) in plugin.metrics.iter().take(MAX_PLUGIN_METRICS).enumerate() {
            let center = MARGIN + 238.0 + (metric_index as f32 + 0.5) * cell_width;
            canvas.text_center(
                center,
                row_y + 26.0,
                27.0,
                INK,
                &metric.value,
                cell_width - 14.0,
            );
            canvas.text_center(
                center,
                row_y + 67.0,
                16.0,
                MUTED,
                &metric.label,
                cell_width - 14.0,
            );
        }
    }
}

struct Canvas {
    inner: NuonoCanvas,
}

impl Canvas {
    fn new(width: u32, height: u32) -> Result<Self> {
        let inner = NuonoCanvas::new(width, height, BACKGROUND).context("创建状态卡片画布失败")?;
        Ok(Self { inner })
    }

    fn panel(&mut self, x: f32, y: f32, width: f32, height: f32, radius: f32) {
        let r = Radius::uniform(radius);
        self.inner.fill_rounded_rect(
            Rect::new(x, y + 4.0, width, height),
            r,
            Color::rgba(56, 79, 123, 7),
        );
        self.inner
            .fill_rounded_rect(Rect::new(x, y, width, height), r, WHITE);
    }

    fn rounded(&mut self, x: f32, y: f32, width: f32, height: f32, radius: f32, color: Color) {
        self.inner.fill_rounded_rect(
            Rect::new(x, y, width, height),
            Radius::uniform(radius),
            color,
        );
    }

    fn circle(&mut self, x: f32, y: f32, radius: f32, color: Color) {
        self.inner.fill_circle(x, y, radius, color);
    }

    fn ring(&mut self, x: f32, y: f32, radius: f32, thickness: f32, color: Color, percent: f32) {
        self.inner
            .stroke_ring(x, y, radius, thickness, percent, color);
    }

    #[allow(clippy::too_many_arguments)]
    fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, thickness: f32, color: Color) {
        self.inner.stroke_line(
            Point::new(x1, y1),
            Point::new(x2, y2),
            Stroke::new(thickness, color),
        );
    }

    fn section(&mut self, y: f32, title: &str, detail: &str) {
        self.text(MARGIN + 4.0, y, 25.0, INK, title, 440.0);
        self.text_right(
            WIDTH as f32 - MARGIN - 4.0,
            y + 7.0,
            15.0,
            MUTED,
            detail,
            380.0,
        );
    }

    fn legend(&mut self, x: f32, y: f32, color: Color, label: &str) {
        self.line(x, y + 8.0, x + 23.0, y + 8.0, 3.0, color);
        self.circle(x + 11.5, y + 8.0, 3.0, color);
        self.text(x + 34.0, y, 15.0, MUTED, label, 145.0);
    }

    fn text(&mut self, x: f32, y: f32, size: f32, color: Color, value: &str, maximum: f32) {
        self.draw_single_line(x, y, size, color, value, maximum, TextAnchor::LeftTop);
    }

    fn text_center(
        &mut self,
        center: f32,
        y: f32,
        size: f32,
        color: Color,
        value: &str,
        maximum: f32,
    ) {
        self.draw_single_line(
            center,
            y,
            size,
            color,
            value,
            maximum,
            TextAnchor::CenterTop,
        );
    }

    fn text_right(
        &mut self,
        right: f32,
        y: f32,
        size: f32,
        color: Color,
        value: &str,
        maximum: f32,
    ) {
        self.draw_single_line(right, y, size, color, value, maximum, TextAnchor::RightTop);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_single_line(
        &mut self,
        x: f32,
        y: f32,
        size: f32,
        color: Color,
        value: &str,
        maximum: f32,
        anchor: TextAnchor,
    ) -> TextMetrics {
        if maximum <= 0.0 {
            return TextMetrics::default();
        }
        let normalized = normalize_single_line(value);
        let style = TextStyle::new(size, color)
            .max_width(maximum)
            .overflow(TextOverflow::Ellipsis { max_lines: 1 })
            .anchor(anchor);
        self.inner.draw_text(
            nuono_plugin::help::default_font_book(),
            &normalized,
            x,
            y,
            &style,
        )
    }
}

/// 过滤换行等控制字符并限制单次排版字符上限，防止不可信插件名破坏单行布局。
fn normalize_single_line(value: &str) -> String {
    value
        .chars()
        .take(1024)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metric(label: &str, value: &str, percent: Option<f32>) -> CardMetric {
        CardMetric {
            label: label.to_owned(),
            value: value.to_owned(),
            percent,
        }
    }

    fn preview_card() -> StatusCard {
        StatusCard {
            subtitle: "演示预览 · 模拟数据 · 2026-10-14 14:32:08".to_owned(),
            uptime: "3 天 06 小时 18 分钟".to_owned(),
            system: vec![
                metric("CPU 使用率", "18.2%", Some(18.2)),
                metric("系统内存", "6.4 / 16.0 GiB", Some(40.0)),
                metric("进程内存 RSS", "384 MiB", None),
                metric("数据盘已用", "112.0 / 512.0 GiB", Some(21.9)),
            ],
            current: Some(vec![
                metric("今日接收", "7,148", None),
                metric("今日发送", "775", None),
                metric("触发命令", "550", None),
                metric("活跃群组", "6", None),
                metric("活跃用户", "184", None),
            ]),
            all: Some(vec![
                metric("今日接收", "72,516", None),
                metric("今日发送", "7,603", None),
                metric("触发命令", "3,127", None),
                metric("活跃群组", "92", None),
                metric("活跃用户", "1,028", None),
            ]),
            traffic: vec![
                metric("完成回调", "18,420", None),
                metric("正在执行", "7", None),
                metric("平均耗时", "31.6 ms", None),
                metric("最大耗时", "1240.0 ms", None),
            ],
            daily: (0..14)
                .map(|day| CardDay {
                    label: format!("10/{:02}", day + 1),
                    current_sent: [
                        426, 613, 587, 821, 775, 692, 930, 722, 1024, 882, 1203, 967, 1455, 775,
                    ][day],
                    all_sent: [
                        4600, 5900, 5700, 6800, 7100, 6400, 8000, 6800, 8200, 7700, 11300, 8400,
                        12700, 7603,
                    ][day],
                    all_users: [
                        664, 702, 693, 743, 811, 740, 825, 783, 897, 860, 1061, 923, 1128, 1028,
                    ][day],
                })
                .collect(),
            plugins: vec![
                CardPlugin {
                    name: "示例工具".to_owned(),
                    metrics: vec![
                        metric("绑定 UID", "2.9 万", None),
                        metric("登录账号", "1.8 万", None),
                        metric("今日签到", "3,027", None),
                    ],
                    unavailable: false,
                    status: None,
                },
                CardPlugin {
                    name: "社区签到".to_owned(),
                    metrics: vec![
                        metric("开启签到", "2,934", None),
                        metric("今日成功", "2,871", None),
                        metric("今日失败", "12", None),
                    ],
                    unavailable: false,
                    status: None,
                },
                CardPlugin {
                    name: "四项指标示例".to_owned(),
                    metrics: (1..=4)
                        .map(|index| {
                            metric(
                                &format!("公开指标 {index}"),
                                &format!("{}", index * 137),
                                None,
                            )
                        })
                        .collect(),
                    unavailable: false,
                    status: None,
                },
                CardPlugin {
                    name: "统计超时示例".to_owned(),
                    metrics: Vec::new(),
                    unavailable: true,
                    status: Some("统计超时".to_owned()),
                },
            ],
            notes: vec![
                "本图为模拟数据，仅用于验证状态卡片排版。".to_owned(),
                "每日记录来自数据库；处理概况仅统计本次进程内的插件回调。".to_owned(),
                "插件只显示主动声明的公开指标，不展示账号与凭据。".to_owned(),
            ],
        }
    }

    fn test_canvas() -> Canvas {
        Canvas::new(400, 200).unwrap()
    }

    #[test]
    fn layout_caps_untrusted_collection_sizes() {
        let mut card = preview_card();
        card.plugins = vec![CardPlugin::default(); 10_000];
        card.notes = vec!["long note".to_owned(); 10_000];
        let layout = Layout::new(&card);
        assert_eq!(layout.plugin_count, MAX_PLUGINS);
        assert_eq!(layout.note_count, MAX_NOTES);
        assert!(layout.height <= 4_700, "height was {}", layout.height);
        assert!(layout.footer + 25.0 < layout.height as f32);
    }

    #[test]
    fn long_strings_are_truncated_to_pixel_width_and_missing_glyphs_fall_back() {
        let mut canvas = test_canvas();
        let metrics = canvas.draw_single_line(
            0.0,
            0.0,
            20.0,
            INK,
            &"很长的插件名称与统计值 1234567890".repeat(100),
            125.0,
            TextAnchor::LeftTop,
        );
        assert_eq!(metrics.line_count, 1);
        assert!(metrics.width <= 125.5, "width was {}", metrics.width);

        let normalized = normalize_single_line("\u{10ffff}\n");
        assert!(!normalized.contains('\n'));
        let fallback_metrics = canvas.draw_single_line(
            0.0,
            40.0,
            20.0,
            INK,
            &normalized,
            125.0,
            TextAnchor::LeftTop,
        );
        assert!(fallback_metrics.line_count <= 1);
    }

    #[test]
    fn chart_scale_covers_values_and_single_day_is_centered() {
        for value in [0, 1, 9, 17, 775, 1_234, 100_000, u64::MAX] {
            assert!(nice_max(value) >= value.max(1) as f64);
        }
        assert_eq!(chart_x(0, 1, 100.0, 900.0), 500.0);
        assert_eq!(chart_x(0, 14, 100.0, 900.0), 100.0);
        assert_eq!(chart_x(13, 14, 100.0, 900.0), 900.0);
    }

    #[test]
    fn renderer_handles_empty_data_and_non_finite_percentages() {
        let card = StatusCard {
            system: vec![
                metric("CPU", "未知", Some(f32::NAN)),
                metric("内存", "未知", Some(f32::INFINITY)),
            ],
            ..StatusCard::default()
        };
        let image = render(&card).unwrap();
        assert_eq!(image.width(), WIDTH);
        assert_eq!(image.height(), Layout::new(&card).height);
        assert_eq!(image.pixel(45, 140), Some(WHITE));
        assert_eq!(image.pixel(0, 0), Some(BACKGROUND));
        assert!(
            image
                .to_rgba8()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 255)
        );
    }

    /// 配合环境变量 `NUONO_STATUS_PREVIEW_PATH=/absolute/path/status.png` 与 `--ignored` 运行，
    /// 可生成供人工视觉检查的状态卡片预览图。
    #[test]
    #[ignore = "writes a simulated visual review fixture when explicitly requested"]
    fn write_simulated_status_preview() {
        let path = std::env::var_os("NUONO_STATUS_PREVIEW_PATH")
            .expect("set NUONO_STATUS_PREVIEW_PATH to the preview PNG path");
        render(&preview_card()).unwrap().save(path).unwrap();
    }
}
