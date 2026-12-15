//! 可复用 Fluent 控件（即时模式，控件内部保留交互状态）。
//!
//! 约定：
//! * 控件的矩形一律使用 DIP，绘制前经 [`UiContext::rect`] 换算成物理像素；
//! * 动画统一为 150ms 指数衰减近似 `cubic-bezier(0.4, 0, 0.2, 1)`；
//! * 控件只在第一帧创建，之后每帧只更新状态，不重建 GPU 资源。

use crate::gpu::{Align, Rect, Renderer};
use crate::ui::theme::{Color, Theme};

/// 动画时间常数（秒）：约 150ms 到位。
const ANIM_TAU: f32 = 0.15;
/// 悬浮提示延迟（秒）。
const TOOLTIP_DELAY: f32 = 0.4;

/// 控件交互结果。
#[derive(Clone, Copy, Debug, Default)]
pub struct WidgetResponse {
    pub hovered: bool,
    pub pressed: bool,
    pub clicked: bool,
    pub changed: bool,
}

/// 输入快照（坐标为物理像素）。
#[derive(Clone, Copy, Debug, Default)]
pub struct InputState {
    pub cursor: (f32, f32),
    /// 左键当前是否按下。
    pub down: bool,
    /// 本帧是否出现按下动作（上升沿）。
    pub pressed: bool,
    /// 本帧是否出现抬起动作（下降沿）。
    pub released: bool,
}

/// 每帧的绘制上下文。
pub struct UiContext<'a> {
    pub renderer: &'a mut Renderer,
    pub theme: &'a Theme,
    pub scale: f32,
    /// 帧间隔（秒）。
    pub dt: f32,
    /// 运行累计时间（秒）。
    pub time: f32,
    pub input: InputState,
    /// 本帧是否仍有动画在推进（用于继续请求重绘）。
    pub animating: bool,
}

impl UiContext<'_> {
    pub fn px(&self, dip: f32) -> f32 {
        dip * self.scale
    }

    /// DIP 矩形 → 物理像素矩形。
    pub fn rect(&self, r: Rect) -> Rect {
        Rect::new(
            r.x * self.scale,
            r.y * self.scale,
            r.w * self.scale,
            r.h * self.scale,
        )
    }

    /// 光标是否落在矩形内（矩形为 DIP）。
    fn hit(&self, r: Rect) -> bool {
        let p = self.input.cursor;
        p.0 >= r.x * self.scale
            && p.0 < (r.x + r.w) * self.scale
            && p.1 >= r.y * self.scale
            && p.1 < (r.y + r.h) * self.scale
    }

    /// 光标位置（DIP）。
    fn cursor_dip(&self) -> (f32, f32) {
        (
            self.input.cursor.0 / self.scale,
            self.input.cursor.1 / self.scale,
        )
    }
}

/// 推进一个动画值，返回是否仍在变化。
fn approach(current: &mut f32, target: f32, dt: f32) -> bool {
    let delta = target - *current;
    if delta.abs() <= 0.002 {
        *current = target;
        return false;
    }
    let k = 1.0 - (-dt / ANIM_TAU).exp();
    *current += delta * k;
    true
}

/// 两个矩形的交集（无交集时宽高为 0）。
pub fn intersect(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    Rect::new(x, y, (right - x).max(0.0), (bottom - y).max(0.0))
}

/// 文本宽度估算（没有排版器时的近似值，用于状态栏 / 浮层 / 输入框光标定位）。
pub fn estimate_text_width(text: &str, px: f32) -> f32 {
    text.chars()
        .map(|c| if c.is_ascii() { px * 0.55 } else { px })
        .sum()
}

/// 文字按钮。
pub struct Button {
    label: String,
    enabled: bool,
    hover: f32,
    press: f32,
    active: bool,
}

impl Button {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            enabled: true,
            hover: 0.0,
            press: 0.0,
            active: false,
        }
    }

    /// 绘制并处理交互，`rect` 为 DIP。
    pub fn show(&mut self, ui: &mut UiContext, rect: Rect) -> WidgetResponse {
        let mut response = WidgetResponse::default();
        let hit = self.enabled && ui.hit(rect);
        response.hovered = hit;

        if hit && ui.input.pressed {
            self.active = true;
        }
        if ui.input.released {
            response.clicked = self.active && hit;
            self.active = false;
        }
        response.pressed = self.active && hit;

        let hover_target = if hit { 1.0 } else { 0.0 };
        let press_target = if response.pressed { 1.0 } else { 0.0 };
        ui.animating |= approach(&mut self.hover, hover_target, ui.dt);
        ui.animating |= approach(&mut self.press, press_target, ui.dt);

        let theme = ui.theme;
        let px = ui.rect(rect);
        let radius = ui.px(theme.radii.small);
        if self.enabled {
            if self.hover > 0.002 {
                ui.renderer
                    .draw_rect(px, radius, fade(theme.control_hover, self.hover));
            }
            if self.press > 0.002 {
                ui.renderer
                    .draw_rect(px, radius, fade(theme.control_pressed, self.press));
            }
        }
        let color = if self.enabled {
            theme.text_primary
        } else {
            fade(theme.text_secondary, 0.5)
        };
        ui.renderer.draw_text(
            &self.label,
            px,
            ui.px(theme.fonts.body),
            400,
            color,
            Align::Center,
            true,
        );
        response
    }
}

/// 图标按钮：32×32 DIP 方形，16px 图标，hover 时出现圆角背景。
pub struct IconButton {
    glyph: char,
    enabled: bool,
    selected: bool,
    hover: f32,
    press: f32,
    active: bool,
}

impl IconButton {
    pub fn new(glyph: char) -> Self {
        Self {
            glyph,
            enabled: true,
            selected: false,
            hover: 0.0,
            press: 0.0,
            active: false,
        }
    }

    /// 每帧更新可用状态。
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// 选中态：常驻 hover 底色（用于侧栏切换等开关型按钮）。
    pub fn set_selected(&mut self, selected: bool) {
        self.selected = selected;
    }

    pub fn show(&mut self, ui: &mut UiContext, rect: Rect) -> WidgetResponse {
        let mut response = WidgetResponse::default();
        let hit = self.enabled && ui.hit(rect);
        response.hovered = hit;

        if hit && ui.input.pressed {
            self.active = true;
        }
        if ui.input.released {
            response.clicked = self.active && hit;
            self.active = false;
        }
        response.pressed = self.active && hit;

        let hover_target = if hit || self.selected { 1.0 } else { 0.0 };
        let press_target = if response.pressed { 1.0 } else { 0.0 };
        ui.animating |= approach(&mut self.hover, hover_target, ui.dt);
        ui.animating |= approach(&mut self.press, press_target, ui.dt);

        let theme = ui.theme;
        let px = ui.rect(rect);
        let radius = ui.px(theme.radii.small);
        if self.enabled {
            if self.hover > 0.002 {
                ui.renderer
                    .draw_rect(px, radius, fade(theme.control_hover, self.hover));
            }
            if self.press > 0.002 {
                ui.renderer
                    .draw_rect(px, radius, fade(theme.control_pressed, self.press));
            }
        }
        let color = if self.enabled {
            theme.text_primary
        } else {
            // 禁用态：40% 不透明度，且不响应 hover（命中判定已排除）。
            fade(theme.text_primary, 0.4)
        };
        ui.renderer.draw_icon(self.glyph, px, ui.px(16.0), color);
        response
    }
}

/// 滚动条外观参数（DIP）。
const SCROLL_TRACK_W: f32 = 12.0;
const SCROLL_THUMB_W: f32 = 6.0;
const SCROLL_THUMB_W_HOVER: f32 = 10.0;
const SCROLL_MIN_THUMB: f32 = 24.0;

/// 滚动位置。
#[derive(Clone, Copy, Debug, Default)]
pub struct ScrollState {
    /// 滚动位置 0..=1。
    pub pos: f32,
    /// 视口占内容的比例 0..=1（决定 thumb 高度）。
    pub visible: f32,
}

/// 竖直细滚动条：hover 变粗、可拖动，点击轨道按一屏翻页。
pub struct ScrollBar {
    hover: f32,
    press: f32,
    active: bool,
    grab: Option<f32>,
}

impl ScrollBar {
    pub fn new() -> Self {
        Self {
            hover: 0.0,
            press: 0.0,
            active: false,
            grab: None,
        }
    }

    /// 返回（交互结果，拖动后的位置 0..=1）。
    pub fn show(
        &mut self,
        ui: &mut UiContext,
        rect: Rect,
        state: ScrollState,
    ) -> (WidgetResponse, f32) {
        let mut response = WidgetResponse::default();
        let track_h = rect.h.max(1.0);
        let visible = state.visible.clamp(0.0, 1.0);
        let thumb_h = (track_h * visible).max(SCROLL_MIN_THUMB).min(track_h);
        let max_offset = (track_h - thumb_h).max(0.0);
        let mut pos = state.pos.clamp(0.0, 1.0);
        let mut thumb_y = rect.y + pos * max_offset;

        // 命中区域取整条 12dip 宽的轨道，便于抓取。
        let hit = ui.hit(Rect::new(rect.x, rect.y, SCROLL_TRACK_W, rect.h));
        response.hovered = hit;
        let cursor = ui.cursor_dip();

        if hit && ui.input.pressed {
            self.active = true;
            // 点中滑块本体：按抓取偏移拖动；点中空白轨道：上下翻一屏。
            let on_thumb = cursor.1 >= thumb_y && cursor.1 <= thumb_y + thumb_h;
            if !on_thumb {
                let dir = if cursor.1 < thumb_y { -1.0 } else { 1.0 };
                pos = (pos + dir * visible).clamp(0.0, 1.0);
                response.changed = (pos - state.pos).abs() > 1e-4;
                thumb_y = rect.y + pos * max_offset;
            }
            self.grab = Some(cursor.1 - thumb_y);
        }
        if !ui.input.down {
            self.active = false;
            self.grab = None;
        }
        if self.active {
            if let Some(grab) = self.grab {
                let y = cursor.1 - grab;
                pos = if max_offset > 0.0 {
                    ((y - rect.y) / max_offset).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                thumb_y = rect.y + pos * max_offset;
                response.changed = (pos - state.pos).abs() > 1e-4;
            }
        }
        response.pressed = self.active;

        ui.animating |= approach(&mut self.hover, if hit { 1.0 } else { 0.0 }, ui.dt);
        ui.animating |= approach(&mut self.press, if self.active { 1.0 } else { 0.0 }, ui.dt);

        let theme = ui.theme;
        let width = SCROLL_THUMB_W + (SCROLL_THUMB_W_HOVER - SCROLL_THUMB_W) * self.hover;
        let x = rect.x + (SCROLL_TRACK_W - width) * 0.5;
        let alpha = (0x40 as f32 + 0x40 as f32 * self.hover + 0x20 as f32 * self.press)
            .min(0xC0 as f32) as u8;
        let color = theme.text_secondary.with_alpha(alpha);
        let thumb = Rect::new(x, thumb_y, width, thumb_h);
        ui.renderer
            .draw_rect(ui.rect(thumb), ui.px(width * 0.5), color);
        (response, pos)
    }
}

impl Default for ScrollBar {
    fn default() -> Self {
        Self::new()
    }
}

/// 单行输入框。
pub struct TextBox {
    text: String,
    /// 光标位置（字符数）。
    cursor: usize,
    placeholder: String,
    icon: Option<char>,
    enabled: bool,
    focused: bool,
    hover: f32,
    edited: bool,
}

/// 输入框内部几何（DIP）。
const TEXTBOX_PAD: f32 = 8.0;
const TEXTBOX_ICON: f32 = 16.0;

impl TextBox {
    pub fn new(placeholder: impl Into<String>) -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            placeholder: placeholder.into(),
            icon: None,
            enabled: true,
            focused: false,
            hover: 0.0,
            edited: false,
        }
    }

    pub fn icon(mut self, glyph: char) -> Self {
        self.icon = Some(glyph);
        self
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// 清空内容并复位光标。
    pub fn clear(&mut self) {
        if self.text.is_empty() && self.cursor == 0 {
            return;
        }
        self.text.clear();
        self.cursor = 0;
        self.edited = true;
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn focus(&mut self) {
        self.focused = true;
    }

    pub fn blur(&mut self) {
        self.focused = false;
    }

    /// 追加文本；返回内容是否变化。
    pub fn insert(&mut self, text: &str) -> bool {
        if !self.enabled || text.is_empty() {
            return false;
        }
        let mut chars: Vec<char> = self.text.chars().collect();
        let mut cursor = self.cursor.min(chars.len());
        for c in text.chars().filter(|c| !c.is_control()) {
            chars.insert(cursor, c);
            cursor += 1;
        }
        if cursor == self.cursor {
            return false;
        }
        self.text = chars.into_iter().collect();
        self.cursor = cursor;
        self.edited = true;
        true
    }

    /// 删除光标前一个字符。
    pub fn backspace(&mut self) -> bool {
        if !self.enabled || self.cursor == 0 {
            return false;
        }
        let mut chars: Vec<char> = self.text.chars().collect();
        let cursor = self.cursor.min(chars.len());
        chars.remove(cursor - 1);
        self.text = chars.into_iter().collect();
        self.cursor = cursor - 1;
        self.edited = true;
        true
    }

    /// 左右移动光标。
    pub fn move_cursor(&mut self, delta: i32) -> bool {
        let len = self.text.chars().count();
        let next = if delta < 0 {
            self.cursor.saturating_sub(delta.unsigned_abs() as usize)
        } else {
            (self.cursor + delta as usize).min(len)
        };
        if next == self.cursor {
            return false;
        }
        self.cursor = next;
        true
    }

    /// 光标前的文本（用于定位光标）。
    fn prefix(&self) -> String {
        self.text.chars().take(self.cursor).collect()
    }

    pub fn show(&mut self, ui: &mut UiContext, rect: Rect) -> WidgetResponse {
        let mut response = WidgetResponse::default();
        let hit = self.enabled && ui.hit(rect);
        response.hovered = hit;
        if hit && ui.input.pressed {
            self.focused = true;
        }
        ui.animating |= approach(&mut self.hover, if hit { 1.0 } else { 0.0 }, ui.dt);

        let theme = ui.theme;
        let px = ui.rect(rect);
        let radius = ui.px(theme.radii.small);

        // 底色 + 描边；聚焦时描边换强调色并加底部 2dip 焦点线。
        let border = if self.focused {
            theme.accent
        } else if self.hover > 0.4 {
            theme.text_secondary.with_alpha(0x50)
        } else {
            theme.text_secondary.with_alpha(0x2E)
        };
        ui.renderer.draw_rect_with_border(
            px,
            radius,
            Color::from_argb(0xFFFD_FDFD),
            ui.px(1.0),
            border,
        );
        if self.focused {
            let line_h = ui.px(2.0);
            ui.renderer.draw_rect(
                Rect::new(
                    px.x + ui.px(TEXTBOX_PAD * 0.5),
                    px.bottom() - line_h,
                    px.w - ui.px(TEXTBOX_PAD),
                    line_h,
                ),
                ui.px(1.0),
                theme.accent,
            );
        }

        // 左侧图标 + 文本区域（全部以 DIP 计算）。
        let mut text_x = rect.x + TEXTBOX_PAD;
        if let Some(glyph) = self.icon {
            let icon_rect = Rect::new(
                text_x,
                rect.y + (rect.h - TEXTBOX_ICON) * 0.5,
                TEXTBOX_ICON,
                TEXTBOX_ICON,
            );
            let color = if self.focused {
                theme.accent
            } else {
                theme.text_secondary
            };
            ui.renderer
                .draw_icon(glyph, ui.rect(icon_rect), ui.px(TEXTBOX_ICON), color);
            text_x += TEXTBOX_ICON + 6.0;
        }
        let text_rect = Rect::new(
            text_x,
            rect.y,
            (rect.right() - TEXTBOX_PAD - text_x).max(0.0),
            rect.h,
        );
        let font = theme.fonts.body;
        if self.text.is_empty() {
            ui.renderer.draw_text(
                &self.placeholder,
                ui.rect(text_rect),
                ui.px(font),
                400,
                theme.text_secondary,
                Align::Left,
                true,
            );
        } else {
            ui.renderer.draw_text(
                &self.text,
                ui.rect(text_rect),
                ui.px(font),
                400,
                theme.text_primary,
                Align::Left,
                !self.focused,
            );
        }

        // 光标：1.06s 周期闪烁，保持可点击区域内的最大可见位置。
        if self.focused {
            let on = (ui.time % 1.06) < 0.53;
            if on {
                let cursor_x = text_x + estimate_text_width(&self.prefix(), font);
                let caret_h = 16.0;
                let caret = Rect::new(
                    cursor_x.min(rect.right() - TEXTBOX_PAD),
                    rect.y + (rect.h - caret_h) * 0.5,
                    1.0,
                    caret_h,
                );
                let p = ui.rect(caret);
                ui.renderer
                    .draw_rect(Rect::new(p.x, p.y, ui.px(1.0), p.h), 0.0, theme.accent);
            }
        }

        response.changed = self.edited;
        self.edited = false;
        response
    }
}

/// 悬浮提示：hover 400ms 后出现。
///
/// 视觉遵循 WinUI 浅色规范：`#F2F9F9F9` 底 + 1px `#0F000000` 描边 + 8dip 圆角，
/// 文字 `#E4000000` 12px，内边距 8dip；贴在触发控件正下方居中，
/// 靠近窗口右 / 下边缘时自动收进或翻转到控件上方。
pub struct Tooltip {
    shown: Option<(String, f32)>,
}

/// 悬浮提示几何与配色（DIP）。
const TOOLTIP_PAD: f32 = 8.0;
const TOOLTIP_HEIGHT: f32 = 28.0;
const TOOLTIP_GAP: f32 = 4.0;
const TOOLTIP_MARGIN: f32 = 4.0;
const TOOLTIP_BG: u32 = 0xF2F9_F9F9;
const TOOLTIP_BORDER: u32 = 0x0F00_0000;
const TOOLTIP_TEXT: u32 = 0xE400_0000;

impl Tooltip {
    pub fn new() -> Self {
        Self { shown: None }
    }

    /// `anchor` 为触发控件矩形，`bounds` 为可用范围（DIP，一般为整窗）。
    pub fn show(
        &mut self,
        ui: &mut UiContext,
        anchor: Rect,
        bounds: Rect,
        hovered: bool,
        text: &str,
    ) {
        if !hovered || text.is_empty() {
            self.shown = None;
            return;
        }
        let same = matches!(&self.shown, Some((content, _)) if content == text);
        if !same {
            self.shown = Some((text.to_owned(), ui.time));
            return;
        }
        let started = self.shown.as_ref().map(|(_, t)| *t).unwrap_or(ui.time);
        if ui.time - started < TOOLTIP_DELAY {
            ui.animating = true;
            return;
        }

        let theme = ui.theme;
        let font = theme.fonts.caption;
        // 宽度随内容，但不超出窗口（超长文案按可用宽度裁切）。
        let available = (bounds.w - TOOLTIP_MARGIN * 2.0).max(40.0);
        let width = (estimate_text_width(text, font) + TOOLTIP_PAD * 2.0).min(available);
        let height = TOOLTIP_HEIGHT;

        // 水平：与控件居中对齐，贴右边缘时整体左移，仍放不下则贴边裁剪。
        let min_x = bounds.x + TOOLTIP_MARGIN;
        let max_x = (bounds.right() - TOOLTIP_MARGIN - width).max(min_x);
        let x = (anchor.x + (anchor.w - width) * 0.5).clamp(min_x, max_x);

        // 垂直：默认正下方；下方放不下翻转到上方；都不行则贴住窗口边缘。
        let below = anchor.bottom() + TOOLTIP_GAP;
        let above = anchor.y - TOOLTIP_GAP - height;
        let min_y = bounds.y + TOOLTIP_MARGIN;
        let max_y = (bounds.bottom() - TOOLTIP_MARGIN - height).max(min_y);
        let y = if below <= max_y {
            below
        } else if above >= min_y {
            above
        } else {
            max_y
        };

        let tip = Rect::new(x, y, width, height);
        let px = ui.rect(tip);
        // 阴影与卡片都走叠加层，保证落在内容区（页面位图）之上。
        ui.renderer.draw_overlay_shadow(
            px,
            ui.px(theme.radii.medium),
            ui.px(6.0),
            0.0,
            (0.0, ui.px(2.0)),
            theme.shadow.with_alpha(0x20),
        );
        ui.renderer.draw_overlay_rect_with_border(
            px,
            ui.px(theme.radii.medium),
            Color::from_argb(TOOLTIP_BG),
            ui.px(1.0),
            Color::from_argb(TOOLTIP_BORDER),
        );
        ui.renderer.draw_text(
            text,
            ui.rect(Rect::new(
                tip.x + TOOLTIP_PAD,
                tip.y,
                (tip.w - TOOLTIP_PAD * 2.0).max(0.0),
                tip.h,
            )),
            ui.px(font),
            400,
            Color::from_argb(TOOLTIP_TEXT),
            Align::Center,
            true,
        );
    }
}

/// 提示条语气。
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Error,
}

/// 简化版 InfoBar：左侧彩色条 + 文字，不带关闭按钮。
pub fn info_bar(ui: &mut UiContext, rect: Rect, text: &str, severity: Severity) {
    let theme = ui.theme;
    let px = ui.rect(rect);
    let radius = ui.px(theme.radii.small);
    let bar_color = match severity {
        Severity::Info => theme.accent,
        Severity::Error => Color::from_argb(0xFFC4_2B1C),
    };
    ui.renderer
        .draw_rect(px, radius, theme.layer_alt.with_alpha(0xF2));
    // 左侧 4dip 彩色条（只占左侧，不铺满整条）。
    let stripe = Rect::new(px.x, px.y, ui.px(4.0), px.h);
    ui.renderer
        .draw_rect_radii(stripe, [radius, 0.0, 0.0, radius], bar_color);

    let text_rect = Rect::new(rect.x + 12.0, rect.y, (rect.w - 24.0).max(0.0), rect.h);
    ui.renderer.draw_text(
        text,
        ui.rect(text_rect),
        ui.px(theme.fonts.body),
        400,
        theme.text_primary,
        Align::Left,
        true,
    );
}

/// 降低整体不透明度。
fn fade(color: Color, factor: f32) -> Color {
    color.with_alpha((color.a as f32 * factor.clamp(0.0, 1.0)).round() as u8)
}

impl Default for Tooltip {
    fn default() -> Self {
        Self::new()
    }
}
