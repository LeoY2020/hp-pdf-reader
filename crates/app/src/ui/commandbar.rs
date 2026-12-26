//! 顶部命令栏（48dip）。标题栏由 `win` 负责命中测试，这里只负责命令栏本身。

use crate::gpu::{Align, Rect};
use crate::ui::widgets::{IconButton, TextBox, Tooltip, UiContext};

/// 命令栏高度（DIP）。
pub const HEIGHT: f32 = 48.0;
/// 水平内边距（DIP）。
const PAD: f32 = 8.0;
/// 相邻按钮间距（DIP）。
const GAP: f32 = 4.0;
/// 图标按钮边长（DIP）。
const BUTTON: f32 = 32.0;
/// 分隔线占位宽度（4 + 1 + 4，DIP）。
const SEPARATOR: f32 = 9.0;
/// 搜索框宽度（DIP）。
const SEARCH_WIDTH: f32 = 220.0;
/// 搜索命中计数文本区宽度（DIP）。
const COUNT_WIDTH: f32 = 64.0;
/// 页码文本区宽度（DIP）。
const PAGE_WIDTH: f32 = 64.0;
/// 缩放百分比文本区宽度（DIP）。
const ZOOM_WIDTH: f32 = 52.0;

/// 命令栏需要显示的文档状态。
#[derive(Clone, Copy, Debug)]
pub struct CommandBarState {
    /// 当前页（0 起）。
    pub page: usize,
    /// 总页数。
    pub page_count: usize,
    /// 缩放百分比（100 = 1 DIP / pt）。
    pub zoom_percent: f32,
    /// 侧栏是否展开。
    pub sidebar_open: bool,
    /// 是否已打开文档。
    pub has_doc: bool,
    /// 搜索命中计数：(当前序号 1 起，0 表示无命中；总数)；`None` 表示未在搜索。
    pub search_hits: Option<(usize, usize)>,
    /// 设置面板是否展开（齿轮按钮常驻选中底）。
    pub settings_open: bool,
    /// 是否处于全屏（命令栏在全屏下仍可见，退出按钮必须有）。
    pub fullscreen: bool,
    /// 整窗矩形（DIP）：悬浮提示的可用范围。
    pub window: Rect,
}

/// 命令栏产生的动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandBarAction {
    ToggleSidebar,
    Open,
    PrevPage,
    NextPage,
    ZoomOut,
    ZoomIn,
    FitWidth,
    FitPage,
    /// 打开设置面板。
    OpenSettings,
    /// 切换全屏（无键盘 / 无标题栏时也能进出全屏）。
    ToggleFullscreen,
}

/// 一帧的交互结果。
#[derive(Clone, Copy, Debug, Default)]
pub struct BarEvents {
    pub action: Option<CommandBarAction>,
    pub search_changed: bool,
    /// 搜索命中切换：正为下一个，负为上一个。
    pub search_nav: Option<i32>,
}

/// 命令栏控件集合。
pub struct CommandBar {
    sidebar: IconButton,
    open: IconButton,
    prev: IconButton,
    next: IconButton,
    zoom_out: IconButton,
    zoom_in: IconButton,
    fit_width: IconButton,
    fit_page: IconButton,
    hit_prev: IconButton,
    hit_next: IconButton,
    settings: IconButton,
    fullscreen: IconButton,
    search: TextBox,
    tooltip: Tooltip,
    /// 搜索框在本帧的位置（DIP），用于点击外部失焦。
    search_rect: Rect,
}

impl CommandBar {
    pub fn new() -> Self {
        Self {
            sidebar: IconButton::new('\u{E700}'),
            open: IconButton::new('\u{E8E5}'),
            prev: IconButton::new('\u{E70E}'),
            next: IconButton::new('\u{E70D}'),
            zoom_out: IconButton::new('\u{E71F}'),
            zoom_in: IconButton::new('\u{E8A3}'),
            fit_width: IconButton::new('\u{E9A6}'),
            fit_page: IconButton::new('\u{E7C4}'),
            hit_prev: IconButton::new('\u{E70E}'),
            hit_next: IconButton::new('\u{E70D}'),
            settings: IconButton::new('\u{E713}'),
            fullscreen: IconButton::new('\u{E740}'),
            search: TextBox::new("搜索 Ctrl+F").icon('\u{E721}'),
            tooltip: Tooltip::new(),
            search_rect: Rect::default(),
        }
    }

    pub fn search_text(&self) -> &str {
        self.search.text()
    }

    pub fn search_focused(&self) -> bool {
        self.search.is_focused()
    }

    pub fn search_rect(&self) -> Rect {
        self.search_rect
    }

    pub fn focus_search(&mut self) {
        self.search.focus();
    }

    pub fn blur_search(&mut self) {
        self.search.blur();
    }

    /// 清空搜索框内容（Esc 关闭搜索时使用）。
    pub fn search_clear(&mut self) {
        self.search.clear();
    }

    pub fn search_insert(&mut self, text: &str) -> bool {
        self.search.insert(text)
    }

    pub fn search_backspace(&mut self) -> bool {
        self.search.backspace()
    }

    pub fn search_move(&mut self, delta: i32) -> bool {
        self.search.move_cursor(delta)
    }

    /// 绘制并处理交互。`rect` 为 DIP。
    pub fn show(&mut self, ui: &mut UiContext, rect: Rect, state: &CommandBarState) -> BarEvents {
        let mut events = BarEvents::default();
        let theme = ui.theme;
        let px = ui.rect(rect);

        // 背景：半透明卡片 + 底部 1px 分隔线。
        ui.renderer.draw_rect(px, 0.0, theme.layer);
        ui.renderer.draw_rect(
            Rect::new(px.x, px.bottom() - 1.0, px.w, 1.0),
            0.0,
            theme.stroke,
        );

        let button_y = rect.y + (rect.h - BUTTON) * 0.5;
        let mut x = rect.x + PAD;
        let mut tip: Option<(Rect, &'static str)> = None;

        // 侧栏切换
        self.sidebar.set_selected(state.sidebar_open);
        let mut slot = Rect::new(x, button_y, BUTTON, BUTTON);
        let response = self.sidebar.show(ui, slot);
        if response.hovered {
            tip = Some((slot, "侧栏"));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::ToggleSidebar);
        }
        x += BUTTON + GAP;

        // 打开
        slot = Rect::new(x, button_y, BUTTON, BUTTON);
        let response = self.open.show(ui, slot);
        if response.hovered {
            tip = Some((slot, "打开 PDF"));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::Open);
        }
        x += BUTTON + GAP;

        x = separator(ui, x, rect);

        // 上一页 / 下一页
        self.prev.set_enabled(state.has_doc && state.page > 0);
        slot = Rect::new(x, button_y, BUTTON, BUTTON);
        let response = self.prev.show(ui, slot);
        if response.hovered {
            tip = Some((slot, "上一页"));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::PrevPage);
        }
        x += BUTTON + GAP;

        self.next
            .set_enabled(state.has_doc && state.page + 1 < state.page_count);
        slot = Rect::new(x, button_y, BUTTON, BUTTON);
        let response = self.next.show(ui, slot);
        if response.hovered {
            tip = Some((slot, "下一页"));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::NextPage);
        }
        x += BUTTON + GAP;

        // 页码
        let page_text = if state.has_doc {
            format!("{} / {}", state.page + 1, state.page_count.max(1))
        } else {
            "- / -".to_owned()
        };
        let page_rect = Rect::new(x, rect.y, PAGE_WIDTH, rect.h);
        ui.renderer.draw_text(
            &page_text,
            ui.rect(page_rect),
            ui.px(theme.fonts.body),
            400,
            if state.has_doc {
                theme.text_primary
            } else {
                theme.text_secondary
            },
            Align::Center,
            true,
        );
        x += PAGE_WIDTH + GAP;

        x = separator(ui, x, rect);

        // 缩小 / 放大
        self.zoom_out.set_enabled(state.has_doc);
        slot = Rect::new(x, button_y, BUTTON, BUTTON);
        let response = self.zoom_out.show(ui, slot);
        if response.hovered {
            tip = Some((slot, "缩小"));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::ZoomOut);
        }
        x += BUTTON + GAP;

        self.zoom_in.set_enabled(state.has_doc);
        slot = Rect::new(x, button_y, BUTTON, BUTTON);
        let response = self.zoom_in.show(ui, slot);
        if response.hovered {
            tip = Some((slot, "放大"));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::ZoomIn);
        }
        x += BUTTON + GAP;

        // 缩放百分比
        let zoom_rect = Rect::new(x, rect.y, ZOOM_WIDTH, rect.h);
        ui.renderer.draw_text(
            &format!("{:.0}%", state.zoom_percent),
            ui.rect(zoom_rect),
            ui.px(theme.fonts.caption),
            400,
            theme.text_secondary,
            Align::Center,
            true,
        );
        x += ZOOM_WIDTH + GAP;

        // 适应宽度
        self.fit_width.set_enabled(state.has_doc);
        slot = Rect::new(x, button_y, BUTTON, BUTTON);
        let response = self.fit_width.show(ui, slot);
        if response.hovered {
            tip = Some((slot, "适应宽度"));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::FitWidth);
        }
        x += BUTTON + GAP;

        // 适应页面
        self.fit_page.set_enabled(state.has_doc);
        slot = Rect::new(x, button_y, BUTTON, BUTTON);
        let response = self.fit_page.show(ui, slot);
        if response.hovered {
            tip = Some((slot, "适应页面"));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::FitPage);
        }
        x += BUTTON;

        // 右侧：设置 → 搜索框 → 命中导航（从右往左排布）。
        let mut right = rect.right() - PAD;
        let settings_slot = Rect::new(right - BUTTON, button_y, BUTTON, BUTTON);
        right = settings_slot.x - GAP;
        self.settings.set_selected(state.settings_open);
        let response = self.settings.show(ui, settings_slot);
        if response.hovered {
            tip = Some((settings_slot, "设置"));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::OpenSettings);
        }

        // 全屏 / 退出全屏：全屏时标题栏被隐藏，这是触屏与鼠标唯一的退出入口。
        let fullscreen_slot = Rect::new(right - BUTTON, button_y, BUTTON, BUTTON);
        right = fullscreen_slot.x - GAP;
        if state.fullscreen {
            self.fullscreen.set_glyph('\u{E73F}');
        } else {
            self.fullscreen.set_glyph('\u{E740}');
        }
        let response = self.fullscreen.show(ui, fullscreen_slot);
        if response.hovered {
            tip = Some((
                fullscreen_slot,
                if state.fullscreen {
                    "退出全屏 (F11 / Esc)"
                } else {
                    "全屏 (F11)"
                },
            ));
        }
        if response.clicked {
            events.action = Some(CommandBarAction::ToggleFullscreen);
        }

        let search_rect = Rect::new(
            right - SEARCH_WIDTH,
            rect.y + (rect.h - BUTTON) * 0.5,
            SEARCH_WIDTH,
            BUTTON,
        );
        right = search_rect.x - GAP;

        // 命中导航只在搜索激活时出现（命中为 0 时按钮禁用）。
        if let Some((current, total)) = state.search_hits {
            let next_slot = Rect::new(right - BUTTON, button_y, BUTTON, BUTTON);
            right = next_slot.x - GAP;
            let prev_slot = Rect::new(right - BUTTON, button_y, BUTTON, BUTTON);
            right = prev_slot.x - GAP;
            let count_rect = Rect::new(right - COUNT_WIDTH, rect.y, COUNT_WIDTH, rect.h);
            right = count_rect.x - GAP;

            self.hit_next.set_enabled(total > 0);
            let response = self.hit_next.show(ui, next_slot);
            if response.hovered {
                tip = Some((next_slot, "下一个命中 (Enter)"));
            }
            if response.clicked {
                events.search_nav = Some(1);
            }
            self.hit_prev.set_enabled(total > 0);
            let response = self.hit_prev.show(ui, prev_slot);
            if response.hovered {
                tip = Some((prev_slot, "上一个命中 (Shift+Enter)"));
            }
            if response.clicked {
                events.search_nav = Some(-1);
            }
            let color = if total > 0 {
                theme.text_secondary
            } else {
                theme.text_secondary.with_alpha(0x66)
            };
            ui.renderer.draw_text(
                &format!("{current} / {total}"),
                ui.rect(count_rect),
                ui.px(theme.fonts.caption),
                400,
                color,
                Align::Center,
                true,
            );
        }

        // 搜索框：空间不足时隐藏，避免与左侧控件重叠。
        self.search_rect = search_rect;
        if search_rect.x > x + GAP && right > x {
            let response = self.search.show(ui, search_rect);
            events.search_changed = response.changed;
        }

        // 悬浮提示（同一帧只显示最后一个 hover 的控件）。
        match tip {
            Some((anchor, text)) => self.tooltip.show(ui, anchor, state.window, true, text),
            None => self
                .tooltip
                .show(ui, Rect::default(), state.window, false, ""),
        }

        events
    }
}

impl Default for CommandBar {
    fn default() -> Self {
        Self::new()
    }
}

/// 绘制一条竖直分隔线，返回下一个控件的 x。
fn separator(ui: &mut UiContext, x: f32, bar: Rect) -> f32 {
    let line_h = 20.0;
    let px = ui.rect(Rect::new(
        x + 4.0,
        bar.y + (bar.h - line_h) * 0.5,
        1.0,
        line_h,
    ));
    // 1 物理像素宽，避免高 DPI 下发虚。
    ui.renderer.draw_rect(
        Rect::new(px.x, px.y, 1.0, px.h),
        0.0,
        ui.theme.text_secondary.with_alpha(0x3C),
    );
    x + SEPARATOR + GAP
}
