//! 底部状态栏（28dip）：左侧文件名，右侧页码 / 缩放 / 渲染耗时。

use crate::gpu::{Align, Rect};
use crate::ui::theme::Color;
use crate::ui::widgets::{estimate_text_width, UiContext};

/// 状态栏高度（DIP）。
pub const HEIGHT: f32 = 28.0;
/// 左右内边距（DIP）。
const PAD: f32 = 12.0;
/// 右侧信息之间的间距（DIP）。
const GAP: f32 = 16.0;
/// 窗口变窄时需要为左侧文件名保留的最小宽度（DIP）。
const MIN_TITLE: f32 = 140.0;

/// 状态栏需要显示的状态。
#[derive(Clone, Copy, Debug)]
pub struct StatusBarState<'a> {
    /// 文件名。
    pub title: &'a str,
    /// 当前页（0 起）。
    pub page: usize,
    /// 总页数。
    pub page_count: usize,
    /// 缩放百分比。
    pub zoom_percent: f32,
    /// 最近一次渲染耗时（毫秒，仅 --stats 时显示）。
    pub render_ms: Option<f32>,
    /// 搜索命中计数：(当前序号 1 起（0 表示无命中），总数)。
    pub search: Option<(usize, usize)>,
    /// 短暂提示（例如「已复制」）。
    pub notice: Option<&'a str>,
}

/// 绘制状态栏。`rect` 为 DIP。
///
/// 右侧从右往左依次是：页码、缩放、命中数、短暂提示、渲染耗时。
/// 窗口变窄时最先省掉靠左的次要信息（提示 → 命中数 → 耗时），
/// 保证「页码 / 缩放」始终可见。
pub fn show(ui: &mut UiContext, rect: Rect, state: &StatusBarState<'_>) {
    let theme = ui.theme;
    let px = ui.rect(rect);
    ui.renderer.draw_rect(px, 0.0, theme.layer);
    ui.renderer
        .draw_rect(Rect::new(px.x, px.y, px.w, 1.0), 0.0, theme.stroke);

    let font = theme.fonts.caption;
    let dpi = ui.px(font);

    let mut right = rect.right() - PAD;
    // `essential` 为真表示「无论多窄都要画」，其余为可在窄窗口下省略的次要信息。
    let mut draw_right = |ui: &mut UiContext, text: &str, color: Color, essential: bool| {
        let width = estimate_text_width(text, font) + 2.0;
        if !essential && right - width < rect.x + PAD + MIN_TITLE {
            return;
        }
        ui.renderer.draw_text(
            text,
            ui.rect(Rect::new(right - width, rect.y, width, rect.h)),
            dpi,
            400,
            color,
            Align::Right,
            false,
        );
        right -= width + GAP;
    };

    // 必需信息：页码与缩放。
    if state.page_count > 0 {
        draw_right(
            ui,
            &format!("第 {} 页 / 共 {} 页", state.page + 1, state.page_count),
            theme.text_secondary,
            true,
        );
        draw_right(
            ui,
            &format!("缩放 {:.0}%", state.zoom_percent),
            theme.text_secondary,
            true,
        );
    }
    // 次要信息：命中数、短暂提示、渲染耗时（越靠左越先被省略）。
    if let Some((current, total)) = state.search {
        draw_right(
            ui,
            &format!("第 {current} 个命中 / 共 {total} 个"),
            theme.accent,
            false,
        );
    }
    if let Some(notice) = state.notice {
        draw_right(ui, notice, theme.accent, false);
    }
    if let Some(ms) = state.render_ms {
        draw_right(ui, &format!("{ms:.0} ms"), theme.text_secondary, false);
    }

    // 左侧文件名（过长省略）。
    let left_w = (right - PAD - (rect.x + PAD)).max(16.0);
    ui.renderer.draw_text(
        state.title,
        ui.rect(Rect::new(rect.x + PAD, rect.y, left_w, rect.h)),
        dpi,
        400,
        theme.text_secondary,
        Align::Left,
        true,
    );
}
