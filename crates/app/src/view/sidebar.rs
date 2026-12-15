//! 缩略图侧栏：宽 180dip、可折叠（宽度插值）、缩略图虚拟化与点击跳页。

use std::time::{Duration, Instant};

use pdfcore::PageSize;

use crate::gpu::{Align, Rect, TextureHandle};
use crate::ui::theme::Color;
use crate::ui::widgets::{intersect, ScrollBar, ScrollState, UiContext};

/// 侧栏展开宽度（DIP）。
pub const WIDTH: f32 = 180.0;
/// 内边距（DIP）。
const PAD: f32 = 8.0;
/// 缩略图宽度（DIP）。
const THUMB_W: f32 = 148.0;
/// 页码文字高度（DIP）。
const LABEL_H: f32 = 18.0;
/// 相邻项间距（DIP）。
const ITEM_GAP: f32 = 12.0;
/// 可视区上下预取的页数。
const PREFETCH: usize = 3;
/// 折叠 / 展开动画时间常数（秒）：约 200ms。
const ANIM_TAU: f32 = 0.055;
/// 滚动动画时间常数（秒）。
const SCROLL_TAU: f32 = 0.07;
/// 缩略图请求超时。
const REQUEST_TIMEOUT: Duration = Duration::from_millis(3000);
/// 缩略图请求宽度上下限（设备像素）。
const MIN_THUMB_PX: u32 = 96;
const MAX_THUMB_PX: u32 = 320;
/// 滚动条（DIP）。
const SCROLLBAR_W: f32 = 12.0;
const SCROLLBAR_PAD: f32 = 4.0;

/// 一次缩略图请求（宽度为设备像素，高度由引擎按页面比例计算）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThumbRequest {
    pub page: usize,
    pub width: u32,
}

/// 已就绪的缩略图纹理。
struct ThumbTex {
    handle: TextureHandle,
    width: u32,
}

/// 单页缩略图项。
#[derive(Default)]
struct ThumbItem {
    /// 项顶部（内容坐标，DIP）。
    y: f32,
    /// 缩略图高度（DIP）。
    thumb_h: f32,
    tex: Option<ThumbTex>,
    req: Option<u32>,
    req_at: Option<Instant>,
}

/// 缩略图侧栏。
pub struct Sidebar {
    open: bool,
    /// 当前宽度（DIP，动画值）。
    width: f32,
    /// 占位区域（DIP，命令栏下沿到状态栏上沿）。
    area: Rect,
    dpi: f32,
    items: Vec<ThumbItem>,
    /// 内容总高度（DIP）。
    extent: f32,
    scroll_y: f32,
    target_y: f32,
    scrollbar: ScrollBar,
    requests: Vec<ThumbRequest>,
    current: usize,
    /// 按下时命中的页（用于区分点击与拖动）。
    press_page: Option<usize>,
}

impl Sidebar {
    pub fn new() -> Self {
        Self {
            open: false,
            width: 0.0,
            area: Rect::new(0.0, 80.0, WIDTH, 640.0),
            dpi: 1.0,
            items: Vec::new(),
            extent: 0.0,
            scroll_y: 0.0,
            target_y: 0.0,
            scrollbar: ScrollBar::new(),
            requests: Vec::new(),
            current: 0,
            press_page: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// 当前动画宽度（DIP）。
    pub fn width(&self) -> f32 {
        self.width
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
    }

    /// 设置各页尺寸，返回需要释放的旧纹理句柄。
    pub fn set_pages(&mut self, pages: &[PageSize]) -> Vec<TextureHandle> {
        let mut stale = Vec::new();
        for item in &mut self.items {
            if let Some(tex) = item.tex.take() {
                stale.push(tex.handle);
            }
        }
        self.items = pages
            .iter()
            .map(|page| {
                let ratio = page.height / page.width.max(1.0);
                ThumbItem {
                    y: 0.0,
                    thumb_h: (THUMB_W * ratio).max(24.0),
                    ..ThumbItem::default()
                }
            })
            .collect();
        self.relayout();
        self.scroll_y = 0.0;
        self.target_y = 0.0;
        self.current = 0;
        stale
    }

    /// 更新占位区域与设备像素比。
    pub fn set_area(&mut self, area: Rect, dpi: f32) {
        self.area = area;
        self.dpi = dpi.max(0.5);
        self.clamp_scroll();
    }

    pub fn set_current(&mut self, page: usize) {
        self.current = page;
    }

    /// 推进折叠 / 滚动动画，返回是否仍在动。
    pub fn update(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(1.0 / 240.0, 0.1);
        let mut animating = false;

        let target = if self.open { WIDTH } else { 0.0 };
        let delta = target - self.width;
        if delta.abs() > 0.5 {
            let k = 1.0 - (-dt / ANIM_TAU).exp();
            self.width += delta * k;
            animating = true;
        } else if delta != 0.0 {
            self.width = target;
        }

        let delta = self.target_y - self.scroll_y;
        if delta.abs() > 0.35 {
            let k = 1.0 - (-dt / SCROLL_TAU).exp();
            self.scroll_y += delta * k;
            animating = true;
        } else if delta != 0.0 {
            self.scroll_y = self.target_y;
        }
        self.clamp_scroll();
        animating
    }

    /// 滚轮：`lines` 为正表示向下。
    pub fn scroll_wheel(&mut self, lines: f32) {
        self.target_y += lines * 60.0;
        self.clamp_scroll();
    }

    pub fn has_pending(&self) -> bool {
        self.items.iter().any(|item| item.req.is_some())
    }

    /// 丢弃已被纹理仓库淘汰的句柄，避免继续引用悬空纹理。
    pub fn prune(&mut self, alive: &dyn Fn(TextureHandle) -> bool) {
        for item in &mut self.items {
            if let Some(tex) = &item.tex {
                if !alive(tex.handle) {
                    item.tex = None;
                }
            }
        }
    }

    /// 纹理仓库被重建（切换渲染方式）后调用：丢弃全部句柄与在飞请求。
    pub fn invalidate_textures(&mut self) {
        for item in &mut self.items {
            item.tex = None;
            item.req = None;
            item.req_at = None;
        }
    }

    /// 生成本帧的缩略图请求（可视区 ± 预取页）。
    pub fn plan_requests(&mut self, now: Instant) -> &[ThumbRequest] {
        self.requests.clear();
        if self.items.is_empty() || self.width < WIDTH - 0.5 {
            return &self.requests;
        }
        let width = self.thumb_pixels();
        let top = self.scroll_y;
        let bottom = self.scroll_y + self.viewport().h;

        for item in &mut self.items {
            if let Some(at) = item.req_at {
                if now.saturating_duration_since(at) > REQUEST_TIMEOUT {
                    item.req = None;
                    item.req_at = None;
                }
            }
        }

        let mut range: Option<(usize, usize)> = None;
        for index in 0..self.items.len() {
            let item = &self.items[index];
            let item_bottom = item.y + item.thumb_h + LABEL_H;
            if item_bottom < top - ITEM_GAP * 3.0 || item.y > bottom + ITEM_GAP * 3.0 {
                continue;
            }
            let start = index.saturating_sub(PREFETCH);
            let end = (index + PREFETCH).min(self.items.len() - 1);
            range = match range {
                Some((lo, hi)) => Some((lo.min(start), hi.max(end))),
                None => Some((start, end)),
            };
        }
        let Some((start, end)) = range else {
            return &self.requests;
        };

        for index in start..=end {
            let item = &mut self.items[index];
            if item.req.is_some() {
                continue;
            }
            if item.tex.as_ref().is_some_and(|tex| tex.width >= width) {
                continue;
            }
            item.req = Some(width);
            item.req_at = Some(now);
            self.requests.push(ThumbRequest { page: index, width });
        }
        &self.requests
    }

    /// 收到缩略图位图：返回需要释放的纹理句柄。
    pub fn on_thumb(
        &mut self,
        page: usize,
        handle: TextureHandle,
        width: u32,
    ) -> Option<TextureHandle> {
        let Some(item) = self.items.get_mut(page) else {
            return Some(handle);
        };
        if item.req == Some(width) {
            item.req = None;
            item.req_at = None;
        }
        if let Some(existing) = &item.tex {
            if width <= existing.width {
                return Some(handle);
            }
        }
        let old = item.tex.replace(ThumbTex { handle, width });
        old.map(|tex| tex.handle)
    }

    /// 绘制侧栏，返回本帧被点击的页码。
    pub fn draw(&mut self, ui: &mut UiContext) -> Option<usize> {
        if self.width < 0.5 {
            return None;
        }
        let theme = ui.theme;
        let rect = self.rect();
        let px = ui.rect(rect);
        // 半透明卡片（比内容区亮一档）+ 右侧 1px 分隔线。
        ui.renderer.draw_rect(px, 0.0, theme.layer.with_alpha(0xE6));
        ui.renderer.draw_rect(
            Rect::new(px.right() - 1.0, px.y, 1.0, px.h),
            0.0,
            theme.stroke.with_alpha(0x26),
        );

        // 折叠动画尚未完成时只画底板，避免内容被裁得零碎。
        if self.width < WIDTH - 0.5 {
            return None;
        }

        let viewport = self.viewport();
        let dpi = ui.scale;
        let cursor = (ui.input.cursor.0 / dpi, ui.input.cursor.1 / dpi);
        let mut clicked = None;

        for index in 0..self.items.len() {
            let item_y = viewport.y + self.items[index].y - self.scroll_y;
            let thumb_h = self.items[index].thumb_h;
            let thumb = Rect::new(viewport.x, item_y, THUMB_W, thumb_h);
            let item_rect = Rect::new(viewport.x, item_y, THUMB_W, thumb_h + LABEL_H);
            if item_rect.bottom() < viewport.y || item_rect.y > viewport.bottom() {
                continue;
            }
            let hovered = hit(cursor, item_rect);
            let current = index == self.current;

            // 当前页：强调色背景条 + 2dip 描边。
            if current {
                ui.renderer.draw_rect(
                    ui.rect(Rect::new(item_rect.x - 6.0, item_rect.y, 2.0, item_rect.h)),
                    1.0,
                    theme.accent,
                );
            }
            let visible = intersect(thumb, viewport);
            let radius = ui.px(theme.radii.small);
            if visible.w >= 2.0 && visible.h >= 2.0 {
                let px = ui.rect(visible);
                let border = if current {
                    theme.accent
                } else if hovered {
                    theme.text_secondary.with_alpha(0x40)
                } else {
                    theme.text_secondary.with_alpha(0x1E)
                };
                ui.renderer.draw_rect_with_border(
                    px,
                    radius,
                    Color::WHITE,
                    ui.px(if current { 2.0 } else { 1.0 }),
                    border,
                );
                if let Some(tex) = &self.items[index].tex {
                    let uv =
                        if (visible.w - thumb.w).abs() < 0.5 && (visible.h - thumb.h).abs() < 0.5 {
                            [0.0, 0.0, 1.0, 1.0]
                        } else {
                            [
                                (visible.x - thumb.x) / thumb.w.max(1.0),
                                (visible.y - thumb.y) / thumb.h.max(1.0),
                                (visible.right() - thumb.x) / thumb.w.max(1.0),
                                (visible.bottom() - thumb.y) / thumb.h.max(1.0),
                            ]
                        };
                    ui.renderer
                        .draw_image(tex.handle, px, uv, 1.0, ui.px(theme.radii.small));
                }
            }

            // 页码标签。
            let label = Rect::new(viewport.x, item_y + thumb_h, THUMB_W, LABEL_H);
            let label_visible = intersect(label, viewport);
            if label_visible.h >= LABEL_H * 0.6 {
                ui.renderer.draw_text(
                    &format!("{}", index + 1),
                    ui.rect(label),
                    ui.px(theme.fonts.caption),
                    if current { 600 } else { 400 },
                    if current {
                        theme.accent
                    } else {
                        theme.text_secondary
                    },
                    Align::Center,
                    true,
                );
            }

            // 点击：按下与抬起都在同一项才算（抬起状态在整轮循环结束后清空）。
            if hovered && ui.input.pressed {
                self.press_page = Some(index);
            }
            if ui.input.released && self.press_page == Some(index) && hovered {
                clicked = Some(index);
            }
        }
        if ui.input.released {
            self.press_page = None;
        }

        self.draw_scrollbar(ui, viewport);
        clicked
    }

    fn draw_scrollbar(&mut self, ui: &mut UiContext, viewport: Rect) {
        let max = (self.extent - viewport.h).max(0.0);
        if max <= 0.5 {
            return;
        }
        let rect = Rect::new(
            self.area.right() - PAD - SCROLLBAR_W + SCROLLBAR_PAD,
            viewport.y,
            SCROLLBAR_W,
            viewport.h,
        );
        let state = ScrollState {
            pos: self.scroll_y / max,
            visible: (viewport.h / self.extent).clamp(0.0, 1.0),
        };
        let (response, pos) = self.scrollbar.show(ui, rect, state);
        if response.changed {
            self.scroll_y = pos * max;
            self.target_y = self.scroll_y;
        }
    }

    // ---------------------------------------------------------------- 内部

    /// 侧栏当前矩形（DIP）。
    pub fn rect(&self) -> Rect {
        Rect::new(self.area.x, self.area.y, self.width, self.area.h)
    }

    /// 缩略图可视区（DIP，已扣除内边距）。
    fn viewport(&self) -> Rect {
        Rect::new(
            self.area.x + PAD,
            self.area.y + PAD,
            THUMB_W,
            (self.area.h - PAD * 2.0).max(32.0),
        )
    }

    fn thumb_pixels(&self) -> u32 {
        ((THUMB_W * self.dpi).round() as u32).clamp(MIN_THUMB_PX, MAX_THUMB_PX)
    }

    fn relayout(&mut self) {
        let mut y = PAD;
        for item in &mut self.items {
            item.y = y;
            y += item.thumb_h + LABEL_H + ITEM_GAP;
        }
        self.extent = y;
        self.clamp_scroll();
    }

    fn clamp_scroll(&mut self) {
        let max = (self.extent - self.viewport().h).max(0.0);
        self.target_y = self.target_y.clamp(0.0, max);
        self.scroll_y = self.scroll_y.clamp(0.0, max);
    }
}

impl Default for Sidebar {
    fn default() -> Self {
        Self::new()
    }
}

/// 光标是否落在矩形内（均为 DIP）。
fn hit(cursor: (f32, f32), rect: Rect) -> bool {
    cursor.0 >= rect.x && cursor.0 < rect.right() && cursor.1 >= rect.y && cursor.1 < rect.bottom()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sidebar() -> Sidebar {
        let mut sidebar = Sidebar::new();
        let pages: Vec<PageSize> = (0..20)
            .map(|_| PageSize {
                width: 600.0,
                height: 800.0,
            })
            .collect();
        let mut stale = sidebar.set_pages(&pages);
        stale.clear();
        sidebar.set_area(Rect::new(0.0, 80.0, WIDTH, 640.0), 1.0);
        sidebar.toggle();
        // 让折叠动画完成
        for _ in 0..200 {
            sidebar.update(1.0 / 60.0);
        }
        sidebar
    }

    #[test]
    fn open_animation_reaches_full_width() {
        let sidebar = sidebar();
        assert!((sidebar.width() - WIDTH).abs() < 0.5);
    }

    #[test]
    fn requests_are_limited_to_visible_range() {
        let mut sidebar = sidebar();
        let requests = sidebar.plan_requests(Instant::now()).to_vec();
        assert!(!requests.is_empty());
        // 视口 640 高、每项约 148*800/600+18+12 = 227 → 可见约 3 项，加上 ±3 预取
        assert!(requests.len() <= 9, "请求过多：{}", requests.len());
        assert_eq!(requests[0].page, 0);
    }

    #[test]
    fn thumb_replaces_only_with_higher_resolution() {
        let mut sidebar = sidebar();
        let handle = TextureHandle::test(1);
        assert!(sidebar.on_thumb(0, handle, 300).is_none());
        let lower = sidebar.on_thumb(0, TextureHandle::test(2), 150);
        assert_eq!(lower, Some(TextureHandle::test(2)));
        let higher = sidebar.on_thumb(0, TextureHandle::test(3), 600);
        assert_eq!(higher, Some(TextureHandle::test(1)));
    }
}
