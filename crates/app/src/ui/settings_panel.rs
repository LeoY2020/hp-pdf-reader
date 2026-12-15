//! 设置面板：命令栏齿轮按钮弹出的浮层，按 WinUI 3「设置卡片」风格排版。
//!
//! 视觉规范（Fluent 2 / WinUI 3）：
//! * 浮层：`CardBackground` 圆角 8、1px 描边、投影；
//! * 每个设置项是一张独立卡片（圆角 4、1px 描边、48dip 行高），
//!   左侧标题、右侧控件（分段控件 / 开关）；
//! * 分组标题 12px 半粗、次要色；卡片之间 2dip 间隔。

use crate::gpu::{Align, Rect};
use crate::settings::{ColorMode, RenderMode, Settings};
use crate::ui::widgets::{IconButton, Segmented, Toggle, UiContext};

/// 面板宽度（DIP）。
const PANEL_W: f32 = 400.0;
/// 内边距（DIP）。
const PAD: f32 = 16.0;
/// 标题行高度（DIP）。
const HEADER_H: f32 = 44.0;
/// 分组标题高度（DIP）。
const SECTION_H: f32 = 34.0;
/// 设置卡片高度（DIP）。
const CARD_H: f32 = 48.0;
/// 卡片间距（DIP）。
const CARD_GAP: f32 = 2.0;
/// 说明文字高度（DIP）。
const HINT_H: f32 = 20.0;
/// 卡片水平内边距（DIP）。
const CARD_PAD: f32 = 12.0;
/// 分段控件尺寸（DIP）。
const SEGMENT_W: f32 = 216.0;
const CONTROL_H: f32 = 32.0;
/// 开关尺寸（DIP）。
const TOGGLE_W: f32 = 40.0;
const TOGGLE_H: f32 = 20.0;
/// 面板与窗口边缘的距离（DIP）。
const MARGIN: f32 = 8.0;

/// 设置项变化类型：调用方按类型决定是否重建 GPU 或主题。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsChange {
    ColorMode,
    RenderMode,
    /// 滚动相关（自然滚动 / 平滑滚动）。
    Scroll,
    /// 性能相关（预渲染）。
    Performance,
}

/// 一帧的交互结果。
#[derive(Clone, Copy, Debug, Default)]
pub struct PanelEvents {
    /// 请求关闭面板。
    pub close: bool,
    /// 本帧发生的设置变化。
    pub change: Option<SettingsChange>,
}

/// 设置浮层。
pub struct SettingsPanel {
    open: bool,
    /// 最近一次绘制时的面板矩形（DIP），用于外部判断点击是否在面板内。
    rect: Rect,
    close_button: IconButton,
    color: Segmented,
    render: Segmented,
    natural: Toggle,
    smooth: Toggle,
    prerender: Toggle,
}

impl SettingsPanel {
    pub fn new(settings: &Settings) -> Self {
        let mut panel = Self {
            open: false,
            rect: Rect::default(),
            close_button: IconButton::new('\u{E711}'),
            color: Segmented::new(3, settings.color_mode.index()),
            render: Segmented::new(3, settings.render_mode.index()),
            natural: Toggle::new(settings.natural_scroll),
            smooth: Toggle::new(settings.smooth_scroll),
            prerender: Toggle::new(settings.prerender),
        };
        panel.sync(settings);
        panel
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// 打开面板（几何按 `bounds` 推导；真实矩形在首次绘制后写入）。
    pub fn open(&mut self, bounds: Rect, top: f32) {
        self.open = true;
        self.rect = panel_rect(bounds, top);
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// 点击（DIP）是否落在面板内。
    pub fn contains(&self, point: (f32, f32)) -> bool {
        self.rect.w > 0.0
            && point.0 >= self.rect.x
            && point.0 < self.rect.right()
            && point.1 >= self.rect.y
            && point.1 < self.rect.bottom()
    }

    /// 与外部设置同步（面板打开 / 设置被其它入口修改时调用）。
    pub fn sync(&mut self, settings: &Settings) {
        self.color.set_selected(settings.color_mode.index());
        self.render.set_selected(settings.render_mode.index());
        self.natural.set(settings.natural_scroll);
        self.smooth.set(settings.smooth_scroll);
        self.prerender.set(settings.prerender);
    }

    /// 绘制并处理交互。`bounds` 为整窗矩形（DIP），`top` 为命令栏下沿。
    pub fn show(
        &mut self,
        ui: &mut UiContext,
        bounds: Rect,
        top: f32,
        settings: &mut Settings,
        adapter: &str,
    ) -> PanelEvents {
        let mut events = PanelEvents::default();
        let theme = ui.theme;
        // 浮层内部控件必须画到叠加层，否则会被卡片底色盖住。
        ui.overlay = true;
        let rect = panel_rect(bounds, top);
        self.rect = rect;

        let px = ui.rect(rect);
        let radius = ui.px(theme.radii.medium);
        ui.renderer.draw_overlay_shadow(
            px,
            radius,
            ui.px(20.0),
            0.0,
            (0.0, ui.px(8.0)),
            theme.shadow.with_alpha(0x40),
        );
        ui.renderer.draw_overlay_rect_with_border(
            px,
            radius,
            theme.layer,
            ui.px(1.0),
            theme.stroke,
        );

        // 标题行 + 关闭按钮。
        let title_rect = Rect::new(
            rect.x + PAD,
            rect.y + PAD - 2.0,
            rect.w - PAD * 2.0 - 36.0,
            HEADER_H - PAD,
        );
        ui.renderer.draw_text(
            "设置",
            ui.rect(title_rect),
            ui.px(theme.fonts.title),
            600,
            theme.text_primary,
            Align::Left,
            false,
        );
        let close_rect = Rect::new(rect.right() - PAD - 32.0, rect.y + PAD - 4.0, 32.0, 32.0);
        if self.close_button.show(ui, close_rect).clicked {
            events.close = true;
        }

        let inner_x = rect.x + PAD;
        let inner_w = rect.w - PAD * 2.0;
        let mut y = rect.y + PAD + HEADER_H;

        // 分组标题。
        let section = |ui: &mut UiContext, y: &mut f32, text: &str| {
            let section_rect = Rect::new(inner_x, *y, inner_w, SECTION_H);
            ui.renderer.draw_text(
                text,
                ui.rect(section_rect),
                ui.px(theme.fonts.caption),
                600,
                theme.text_secondary,
                Align::Left,
                true,
            );
            *y += SECTION_H;
        };
        // 一张设置卡片：背景 + 描边，返回卡片内的可用矩形。
        let card = |ui: &mut UiContext, y: &mut f32, height: f32| -> Rect {
            let rect = Rect::new(inner_x, *y, inner_w, height);
            ui.fill_rect_with_border(
                ui.rect(rect),
                ui.px(theme.radii.small),
                theme.card,
                ui.px(1.0),
                theme.stroke,
            );
            *y += height;
            rect
        };
        // 卡片内标题。
        let card_label = |ui: &mut UiContext, card: Rect, width: f32, text: &str| {
            let label_rect = Rect::new(
                card.x + CARD_PAD,
                card.y,
                (card.w - CARD_PAD * 2.0 - width).max(40.0),
                card.h,
            );
            ui.renderer.draw_text(
                text,
                ui.rect(label_rect),
                ui.px(theme.fonts.body),
                400,
                theme.text_primary,
                Align::Left,
                true,
            );
        };

        // 外观：颜色模式。
        section(ui, &mut y, "外观");
        let row = card(ui, &mut y, CARD_H);
        card_label(ui, row, SEGMENT_W + CARD_PAD, "颜色模式");
        let segment_rect = Rect::new(
            row.right() - CARD_PAD - SEGMENT_W,
            row.y + (CARD_H - CONTROL_H) * 0.5,
            SEGMENT_W,
            CONTROL_H,
        );
        let labels: Vec<&str> = ColorMode::ALL.iter().map(|mode| mode.label()).collect();
        if self.color.show(ui, segment_rect, &labels).changed {
            settings.color_mode = ColorMode::from_index(self.color.selected());
            events.change = Some(SettingsChange::ColorMode);
        }

        // 渲染：渲染方式 + 当前适配器说明。
        section(ui, &mut y, "渲染");
        let row = card(ui, &mut y, CARD_H);
        card_label(ui, row, SEGMENT_W + CARD_PAD, "渲染方式");
        let segment_rect = Rect::new(
            row.right() - CARD_PAD - SEGMENT_W,
            row.y + (CARD_H - CONTROL_H) * 0.5,
            SEGMENT_W,
            CONTROL_H,
        );
        let labels: Vec<&str> = RenderMode::ALL.iter().map(|mode| mode.label()).collect();
        if self.render.show(ui, segment_rect, &labels).changed {
            settings.render_mode = RenderMode::from_index(self.render.selected());
            events.change = Some(SettingsChange::RenderMode);
        }
        draw_hint(
            ui,
            Rect::new(inner_x + CARD_PAD, y, inner_w - CARD_PAD, HINT_H),
            &format!("当前：{adapter}"),
        );
        y += HINT_H;

        // 阅读：滚动方向与平滑滚动。
        section(ui, &mut y, "阅读");
        let row = card(ui, &mut y, CARD_H);
        card_label(ui, row, TOGGLE_W + CARD_PAD, "自然滚动（内容跟随手指）");
        let toggle_rect = toggle_slot(row);
        if self.natural.show(ui, toggle_rect).changed {
            settings.natural_scroll = self.natural.is_on();
            events.change = Some(SettingsChange::Scroll);
        }
        y += CARD_GAP;
        let row = card(ui, &mut y, CARD_H);
        card_label(ui, row, TOGGLE_W + CARD_PAD, "平滑滚动");
        let toggle_rect = toggle_slot(row);
        if self.smooth.show(ui, toggle_rect).changed {
            settings.smooth_scroll = self.smooth.is_on();
            events.change = Some(SettingsChange::Scroll);
        }

        // 性能：预渲染。
        section(ui, &mut y, "性能");
        let row = card(ui, &mut y, CARD_H);
        card_label(ui, row, TOGGLE_W + CARD_PAD, "预渲染首屏与相邻页");
        let toggle_rect = toggle_slot(row);
        if self.prerender.show(ui, toggle_rect).changed {
            settings.prerender = self.prerender.is_on();
            events.change = Some(SettingsChange::Performance);
        }
        draw_hint(
            ui,
            Rect::new(inner_x + CARD_PAD, y, inner_w - CARD_PAD, HINT_H),
            "设置会自动保存，下次启动继续生效。",
        );

        // 恢复图层标志：后续（如果有）控件仍走基础图层。
        ui.overlay = false;
        events
    }
}

/// 面板高度（DIP）：由固定行高累加得出，绘制与命中测试共用。
fn panel_height() -> f32 {
    PAD + HEADER_H
        + (SECTION_H + CARD_H)
        + (SECTION_H + CARD_H + HINT_H)
        + (SECTION_H + CARD_H + CARD_GAP + CARD_H)
        + (SECTION_H + CARD_H + HINT_H)
        + PAD
}

/// 面板矩形：贴窗口右边缘、命令栏下方，超出窗口时向内收。
fn panel_rect(bounds: Rect, top: f32) -> Rect {
    let height = panel_height();
    let width = PANEL_W.min((bounds.w - MARGIN * 2.0).max(240.0));
    let x = (bounds.right() - width - MARGIN).max(bounds.x + MARGIN);
    let y = (top + MARGIN).min((bounds.bottom() - height - MARGIN).max(bounds.y + MARGIN));
    Rect::new(x, y, width, height)
}

/// 开关在卡片内的位置（靠右、垂直居中）。
fn toggle_slot(card: Rect) -> Rect {
    Rect::new(
        card.right() - CARD_PAD - TOGGLE_W,
        card.y + (CARD_H - TOGGLE_H) * 0.5,
        TOGGLE_W,
        TOGGLE_H,
    )
}

/// 说明文字（12px、次要色、单行裁切）。
fn draw_hint(ui: &mut UiContext, rect: Rect, text: &str) {
    let theme = ui.theme;
    ui.renderer.draw_text(
        text,
        ui.rect(rect),
        ui.px(theme.fonts.caption),
        400,
        theme.text_secondary,
        Align::Left,
        true,
    );
}
