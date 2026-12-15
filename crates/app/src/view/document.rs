//! 连续滚动文档视图：页面布局、滚动 / 缩放状态机与页面纹理分级调度。
//!
//! 设计要点：
//! * 所有几何都在 DIP 中计算：页面按「显示尺寸(pt) × zoom」排列，水平居中、纵向连续；
//! * 请求分辨率用 `scale_bucket(zoom × dpi)` 分级（1.25 幂次），缩放抖动不会引发连续重渲染；
//! * 只给预取范围内的页面请求纹理，可视区中心页优先；
//! * 纹理未就绪时优先放大已有的低等级纹理，其次画白纸 + 骨架色，保证不闪白。

use std::cmp::Ordering;
use std::time::{Duration, Instant};

use pdfcore::{scale_bucket, PageSize, RectPt, ScrollLayout};

use crate::gpu::{Rect, TextureHandle};
use crate::ui::theme::Color;
use crate::ui::widgets::{intersect, ScrollBar, ScrollState, UiContext};

/// 100% 缩放对应的 DIP / pt（96 DPI / 72 pt）。
pub const DIP_PER_PT: f32 = 96.0 / 72.0;
/// 缩放下限 10%。
const MIN_ZOOM: f32 = DIP_PER_PT * 0.10;
/// 缩放上限 800%。
const MAX_ZOOM: f32 = DIP_PER_PT * 8.0;
/// 单页纹理像素上限（约 96 MiB BGRA）。
const MAX_TARGET_PIXELS: f32 = 24.0 * 1024.0 * 1024.0;
/// 默认预取范围（屏）：当前屏上下各 1.5 屏（设置里关闭「预渲染」时收窄到 1 屏）。
const PREFETCH_SCREENS: f32 = 1.5;
/// 关闭预渲染时的预取范围（屏）。
const PREFETCH_SCREENS_MIN: f32 = 1.0;
/// 滚轮一格对应的滚动距离（DIP）。
const WHEEL_STEP: f32 = 100.0;
/// 平滑滚动时间常数（秒）：约 250ms 到位。
const SCROLL_TAU: f32 = 0.075;
/// 缩放手势停止多久后补齐清晰纹理。
const ZOOM_SETTLE: Duration = Duration::from_millis(120);
/// 同时最多在飞的页面请求数（与 worker 线程数匹配）。
const MAX_OUTSTANDING: usize = 6;
/// 请求超时（毫秒）：超时后允许重发，避免某次请求丢失后长期空页。
const REQUEST_TIMEOUT: Duration = Duration::from_millis(3000);
/// 缩放步进。
const ZOOM_STEP: f32 = 1.25;
/// 页间距与四周留白（DIP）。
const GAP: f32 = 12.0;
const MARGIN: f32 = 24.0;
/// 滚动条占位宽度（DIP）：内容区右侧预留，避免页面盖住滚动条。
pub const SCROLLBAR_INSET: f32 = 16.0;
/// 滚动条轨道（DIP）。
const SCROLLBAR_W: f32 = 12.0;
const SCROLLBAR_PAD: f32 = 4.0;
/// 页面圆角（DIP）。
const PAGE_RADIUS: f32 = 2.0;

/// 缩放模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoomMode {
    /// 适应内容区宽度。
    FitWidth,
    /// 整页可见。
    FitPage,
    /// 用户指定倍率。
    Custom,
}

/// 跳页时的对齐方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageAlign {
    /// 页面顶部贴内容区顶部。
    Top,
    /// 页面在内容区居中。
    Center,
}

/// 一次页面纹理请求（目标为设备像素尺寸）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRequest {
    pub page: usize,
    pub width: u32,
    pub height: u32,
}

/// 已就绪的页面纹理。
struct PageTex {
    handle: TextureHandle,
    width: u32,
    /// 渲染时的分辨率等级（设备像素 / pt）。
    bucket: f32,
}

/// 单页的纹理与请求状态。
#[derive(Default)]
struct PageSlot {
    tex: Option<PageTex>,
    /// 正在飞行的请求宽度（设备像素）。
    req: Option<u32>,
    req_at: Option<Instant>,
}

/// 连续滚动文档视图。
pub struct DocumentView {
    /// 各页显示尺寸（pt）。
    pages: Vec<PageSize>,
    /// 各页在内容坐标系中的顶部（pt，含 margin，未乘 zoom）。
    origins: Vec<f32>,
    /// 最大页宽（pt）。
    max_width: f32,
    layout: ScrollLayout,
    zoom_mode: ZoomMode,
    /// 缩放倍率（DIP / pt）。
    zoom: f32,
    /// 当前滚动位置（DIP，内容左上角为 0）。
    scroll_y: f32,
    /// 滚动动画目标。
    target_y: f32,
    /// 横向平移（DIP，仅当页面宽于视口时生效）。
    pan_x: f32,
    /// 页面可视区（DIP，已扣除右侧滚动条占位）。
    viewport: Rect,
    /// 设备像素比。
    dpi: f32,
    /// 可视区中心页。
    current_page: usize,
    slots: Vec<PageSlot>,
    requests: Vec<PageRequest>,
    candidates: Vec<(usize, f32)>,
    scrollbar: ScrollBar,
    /// 缩放手势结束时刻（之后补齐清晰纹理）。
    zoom_settle_at: Instant,
    /// 上次同步给引擎的分辨率等级。
    reported_bucket: f32,
    /// 需要调用方递增 epoch。
    epoch_dirty: bool,
    /// 预取范围（屏）。
    prefetch: f32,
    /// 平滑滚动：关闭后滚动立即落位（无缓动）。
    smooth: bool,
}

impl DocumentView {
    pub fn new() -> Self {
        Self {
            pages: Vec::new(),
            origins: Vec::new(),
            max_width: 612.0,
            layout: ScrollLayout {
                gap: GAP,
                margin: MARGIN,
            },
            zoom_mode: ZoomMode::FitWidth,
            zoom: DIP_PER_PT,
            scroll_y: 0.0,
            target_y: 0.0,
            pan_x: 0.0,
            viewport: Rect::new(0.0, 0.0, 1024.0, 640.0),
            dpi: 1.0,
            current_page: 0,
            slots: Vec::new(),
            requests: Vec::new(),
            candidates: Vec::new(),
            scrollbar: ScrollBar::new(),
            zoom_settle_at: Instant::now(),
            reported_bucket: 0.0,
            epoch_dirty: false,
            prefetch: PREFETCH_SCREENS,
            smooth: true,
        }
    }

    /// 设置文档页面，返回需要释放的旧纹理句柄。
    pub fn set_pages(&mut self, pages: &[PageSize]) -> Vec<TextureHandle> {
        let mut stale = Vec::new();
        for slot in &mut self.slots {
            if let Some(tex) = slot.tex.take() {
                stale.push(tex.handle);
            }
        }
        self.pages = pages.to_vec();
        let layout = self.layout;
        self.origins = (0..self.pages.len())
            .map(|index| layout.page_origin_y(&self.pages, index))
            .collect();
        self.max_width = self
            .pages
            .iter()
            .map(|page| page.width)
            .fold(0.0_f32, f32::max)
            .max(1.0);
        self.slots = (0..self.pages.len()).map(|_| PageSlot::default()).collect();
        self.current_page = 0;
        self.scroll_y = 0.0;
        self.target_y = 0.0;
        self.pan_x = 0.0;
        self.reported_bucket = 0.0;
        self.epoch_dirty = true;
        self.apply_fit_mode();
        stale
    }

    /// 更新内容区（DIP，已扣除滚动条占位）与设备像素比。
    pub fn set_viewport(&mut self, viewport: Rect, dpi: f32) {
        let same = self.viewport == viewport && (self.dpi - dpi).abs() < 1e-3;
        if same {
            return;
        }
        // 保持视口中心的内容点不动，避免窗口拉伸时页面跳动。
        let center_pt = if self.zoom > 0.0 {
            (self.scroll_y + self.viewport.h * 0.5) / self.zoom
        } else {
            0.0
        };
        if (self.dpi - dpi).abs() >= 1e-3 {
            // 设备像素比变化：纹理等级需要重算。
            self.epoch_dirty = true;
        }
        self.viewport = viewport;
        self.dpi = dpi.max(0.5);
        self.apply_fit_mode();
        self.scroll_y = (center_pt * self.zoom - viewport.h * 0.5).max(0.0);
        self.target_y = self.scroll_y;
        self.clamp_scroll();
        self.clamp_pan();
    }

    /// 推进动画与状态推断，返回本帧是否仍在动。
    pub fn update(&mut self, dt: f32, now: Instant) -> bool {
        let dt = dt.clamp(1.0 / 240.0, 0.1);
        self.apply_fit_mode();

        let mut animating = false;
        let delta = self.target_y - self.scroll_y;
        if !self.smooth {
            // 关闭平滑滚动：直接落位，不做缓动。
            self.scroll_y = self.target_y;
        } else if delta.abs() > 0.35 {
            let k = 1.0 - (-dt / SCROLL_TAU).exp();
            self.scroll_y += delta * k;
            animating = true;
        } else if delta != 0.0 {
            self.scroll_y = self.target_y;
        }
        self.clamp_scroll();

        // 分辨率等级变化（缩放 / DPI 变化）→ 让 worker 丢弃旧一代请求。
        let bucket = self.desired_bucket(now);
        if (bucket - self.reported_bucket).abs() > 1e-4 {
            self.reported_bucket = bucket;
            self.epoch_dirty = true;
        }

        self.update_current_page();
        animating
    }

    /// 取走「需要递增 epoch」的标记。
    pub fn take_epoch_bump(&mut self) -> bool {
        let dirty = self.epoch_dirty;
        self.epoch_dirty = false;
        dirty
    }

    /// 设置平滑滚动（关 = 滚动立即落位）。
    pub fn set_smooth_scroll(&mut self, smooth: bool) {
        self.smooth = smooth;
        if !smooth {
            self.scroll_y = self.target_y;
        }
    }

    /// 设置预取范围（屏）：开启预渲染时更宽，滚动时更少空页。
    pub fn set_prefetch_screens(&mut self, screens: f32) {
        self.prefetch = if screens > 0.0 {
            screens
        } else {
            PREFETCH_SCREENS_MIN
        };
    }

    /// 纹理仓库被重建（切换渲染方式）后调用：丢弃全部句柄与在飞请求，
    /// 下一帧会按当前视口重新请求。
    pub fn invalidate_textures(&mut self) {
        for slot in &mut self.slots {
            slot.tex = None;
            slot.req = None;
            slot.req_at = None;
        }
    }

    // ---------------------------------------------------------------- 查询

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn current_page(&self) -> usize {
        self.current_page
    }

    /// 页面可视区（DIP，已扣除右侧滚动条占位）。
    pub fn viewport(&self) -> Rect {
        self.viewport
    }

    /// 缩放百分比（100% = 96 DPI 下的 1 pt）。
    pub fn zoom_percent(&self) -> f32 {
        self.zoom / DIP_PER_PT * 100.0
    }

    /// 适应宽度可用的页面宽度（DIP）：内容区宽度扣除左右各 24dip 留白。
    ///
    /// 侧栏与 16dip 滚动条带由调用方从内容区宽度里扣掉后再传进 [`Self::set_viewport`]，
    /// 所以这里只需要再让出页面两侧的留白，保证 FitWidth 时页面严格不超出内容区。
    pub fn available_width(&self) -> f32 {
        (self.viewport.w - MARGIN * 2.0).max(1.0)
    }

    /// 内容总高度（DIP）。
    fn content_height(&self) -> f32 {
        self.layout.total_height(&self.pages) * self.zoom
    }

    fn max_scroll(&self) -> f32 {
        (self.content_height() - self.viewport.h).max(0.0)
    }

    /// 是否有在飞的请求（用于决定是否继续轮询）。
    pub fn has_pending(&self) -> bool {
        self.slots.iter().any(|slot| slot.req.is_some())
    }

    /// 视口内可见页的区间（含端点）。
    pub fn visible_range(&self) -> (usize, usize) {
        let mut first = None;
        let mut last = 0;
        for (index, page) in self.pages.iter().enumerate() {
            let top = self.origins[index] * self.zoom - self.scroll_y;
            let bottom = top + page.height * self.zoom;
            if bottom <= 0.0 || top >= self.viewport.h {
                continue;
            }
            first.get_or_insert(index);
            last = index;
        }
        match first {
            Some(first) => (first, last),
            None => (0, 0),
        }
    }

    // ---------------------------------------------------------------- 输入

    /// 滚轮（行）：正数表示向下滚动（内容上移）。
    pub fn scroll_wheel(&mut self, lines: f32) {
        self.target_y += lines * WHEEL_STEP;
        self.clamp_scroll();
    }

    /// 滚轮（像素，物理像素）。
    pub fn scroll_wheel_pixels(&mut self, dy_px: f32) {
        self.target_y += dy_px / self.dpi.max(0.5);
        self.clamp_scroll();
    }

    /// 拖动滚动（DIP 增量，用于中键拖动：内容跟随光标移动）。
    pub fn drag_scroll(&mut self, dy_dip: f32) {
        self.scroll_y -= dy_dip;
        self.target_y = self.scroll_y;
        self.clamp_scroll();
    }

    /// 按屏翻页：`dir` 为正向下。
    pub fn page_step(&mut self, dir: i32) {
        let step = self.viewport.h * 0.9;
        self.target_y += f32::from(dir as i16) * step;
        self.clamp_scroll();
    }

    /// 逐行滚动（方向键）。
    pub fn line_step(&mut self, dir: i32) {
        self.target_y += f32::from(dir as i16) * 60.0;
        self.clamp_scroll();
    }

    pub fn scroll_home(&mut self) {
        self.target_y = 0.0;
    }

    pub fn scroll_end(&mut self) {
        self.target_y = self.max_scroll();
    }

    /// 以 `anchor`（DIP）为锚点缩放：缩放前后该点下的内容位置不变。
    pub fn zoom_at(&mut self, factor: f32, anchor: (f32, f32), now: Instant) {
        let target = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.set_zoom_anchored(target, anchor, now);
    }

    /// 工具栏缩放：`dir` 正为放大，以视口中心为锚点。
    pub fn zoom_step(&mut self, dir: i32, now: Instant) {
        let factor = if dir > 0 { ZOOM_STEP } else { 1.0 / ZOOM_STEP };
        let anchor = (
            self.viewport.x + self.viewport.w * 0.5,
            self.viewport.y + self.viewport.h * 0.5,
        );
        self.zoom_at(factor, anchor, now);
    }

    /// 切换适应模式（自定义倍率被丢弃）。
    pub fn set_zoom_mode(&mut self, mode: ZoomMode) {
        if self.zoom_mode == mode {
            return;
        }
        self.zoom_mode = mode;
        self.apply_fit_mode();
        self.clamp_scroll();
        self.clamp_pan();
        self.epoch_dirty = true;
    }

    /// 带动画跳页。
    pub fn scroll_to_page(&mut self, page: usize, align: PageAlign) {
        if self.pages.is_empty() {
            return;
        }
        let page = page.min(self.pages.len() - 1);
        self.target_y = self.page_target(page, align);
        if (self.target_y - self.scroll_y).abs() < 1.0 {
            self.scroll_y = self.target_y;
        }
    }

    /// 跳页并立即落位（打开文档、侧栏点击时使用）。
    pub fn jump_to_page(&mut self, page: usize, align: PageAlign) {
        if self.pages.is_empty() {
            return;
        }
        let page = page.min(self.pages.len() - 1);
        self.target_y = self.page_target(page, align);
        self.scroll_y = self.target_y;
    }

    fn page_target(&self, page: usize, align: PageAlign) -> f32 {
        let top = self.origins.get(page).copied().unwrap_or(0.0) * self.zoom;
        let height = self.pages.get(page).map(|p| p.height).unwrap_or(0.0) * self.zoom;
        let y = match align {
            PageAlign::Top => top - MARGIN * self.zoom * 0.5,
            PageAlign::Center => top - (self.viewport.h - height) * 0.5,
        };
        y.clamp(0.0, self.max_scroll())
    }

    /// 把某页页内纵坐标（pt）滚动到可视区中部（搜索结果跳转用）。
    pub fn scroll_page_point_to_center(&mut self, page: usize, y_pt: f32) {
        if self.pages.is_empty() {
            return;
        }
        let page = page.min(self.pages.len() - 1);
        let content_y = (self.origins[page] + y_pt) * self.zoom;
        self.target_y = (content_y - self.viewport.h * 0.5).clamp(0.0, self.max_scroll());
        if (self.target_y - self.scroll_y).abs() < 1.0 {
            self.scroll_y = self.target_y;
        }
    }

    // ---------------------------------------------------------------- 几何映射

    /// 把窗口坐标 (DIP) 映射到页内坐标 (pt)；超出页面时按页面边界裁剪。
    pub fn window_to_page_pt(&self, page: usize, x: f32, y: f32) -> (f32, f32) {
        let Some(size) = self.pages.get(page).copied() else {
            return (0.0, 0.0);
        };
        let rect = self.page_rect(page);
        let zoom = self.zoom.max(1e-4);
        (
            ((x - rect.x) / zoom).clamp(0.0, size.width),
            ((y - rect.y) / zoom).clamp(0.0, size.height),
        )
    }

    /// 页内矩形（pt）→ 窗口矩形（DIP）。
    pub fn page_point_rect(&self, page: usize, rect: RectPt) -> Rect {
        if page >= self.pages.len() {
            return Rect::default();
        }
        let page_rect = self.page_rect(page);
        Rect::new(
            page_rect.x + rect.x * self.zoom,
            page_rect.y + rect.y * self.zoom,
            rect.w * self.zoom,
            rect.h * self.zoom,
        )
    }

    /// 窗口坐标 (DIP) 命中的页面（只认页面矩形内部）。
    pub fn page_at_window(&self, x: f32, y: f32) -> Option<usize> {
        for index in 0..self.pages.len() {
            let rect = self.page_rect(index);
            if x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom() {
                return Some(index);
            }
        }
        None
    }

    // ---------------------------------------------------------------- 请求调度

    /// 生成本帧的页面纹理请求（仅预取范围内，中心页优先）。
    pub fn plan_requests(&mut self, now: Instant) -> &[PageRequest] {
        self.requests.clear();
        if self.pages.is_empty() {
            return &self.requests;
        }
        let bucket = self.desired_bucket(now);
        let zoom = self.zoom;
        let prefetch = self.prefetch.max(PREFETCH_SCREENS_MIN);
        let top = self.scroll_y - self.viewport.h * prefetch;
        let bottom = self.scroll_y + self.viewport.h * (1.0 + prefetch);
        let center = self.scroll_y + self.viewport.h * 0.5;

        // 超时请求放行，避免偶发丢帧后该页长期空白。
        for slot in &mut self.slots {
            if let Some(at) = slot.req_at {
                if now.saturating_duration_since(at) > REQUEST_TIMEOUT {
                    slot.req = None;
                    slot.req_at = None;
                }
            }
        }
        let mut outstanding = self.slots.iter().filter(|slot| slot.req.is_some()).count();

        self.candidates.clear();
        for (index, page) in self.pages.iter().enumerate() {
            let y0 = self.origins[index] * zoom;
            let y1 = y0 + page.height * zoom;
            if y1 < top || y0 > bottom {
                continue;
            }
            let slot = &self.slots[index];
            if slot.req.is_some() {
                continue;
            }
            // 已有足够清晰的纹理（>= 目标等级）就跳过。
            if slot
                .tex
                .as_ref()
                .is_some_and(|tex| tex.bucket + 1e-3 >= bucket)
            {
                continue;
            }
            self.candidates
                .push((index, ((y0 + y1) * 0.5 - center).abs()));
        }
        self.candidates
            .sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal));

        for position in 0..self.candidates.len() {
            if outstanding >= MAX_OUTSTANDING {
                break;
            }
            let page = self.candidates[position].0;
            let (width, height) = self.target_size(page, bucket);
            self.slots[page].req = Some(width);
            self.slots[page].req_at = Some(now);
            self.requests.push(PageRequest {
                page,
                width,
                height,
            });
            outstanding += 1;
        }
        &self.requests
    }

    /// 收到页面位图：返回需要释放的纹理句柄（旧纹理，或不被采用的新纹理）。
    pub fn on_page_texture(
        &mut self,
        page: usize,
        handle: TextureHandle,
        width: u32,
    ) -> Option<TextureHandle> {
        let Some(size) = self.pages.get(page).copied() else {
            return Some(handle);
        };
        let bucket = width as f32 / size.width.max(1.0);
        let slot = &mut self.slots[page];
        if slot.req == Some(width) {
            slot.req = None;
            slot.req_at = None;
        }
        if let Some(existing) = &slot.tex {
            // 更模糊的旧一代结果（例如缩放前发出的请求）直接丢弃。
            if bucket + 1e-3 < existing.bucket {
                return Some(handle);
            }
            if (bucket - existing.bucket).abs() <= 1e-3 && existing.width == width {
                return Some(handle);
            }
        }
        let old = slot.tex.replace(PageTex {
            handle,
            width,
            bucket,
        });
        old.map(|tex| tex.handle)
    }

    /// 丢弃已被纹理仓库淘汰的句柄，避免继续引用悬空纹理。
    pub fn prune(&mut self, alive: &dyn Fn(TextureHandle) -> bool) {
        for slot in &mut self.slots {
            if let Some(tex) = &slot.tex {
                if !alive(tex.handle) {
                    slot.tex = None;
                }
            }
        }
    }

    // ---------------------------------------------------------------- 绘制

    /// 绘制页面与滚动条。
    pub fn draw(&mut self, ui: &mut UiContext) {
        for index in 0..self.pages.len() {
            let full = self.page_rect(index);
            let visible = intersect(full, self.viewport);
            if visible.w < 1.0 || visible.h < 1.0 {
                continue;
            }
            let whole = (visible.w - full.w).abs() < 0.5 && (visible.h - full.h).abs() < 0.5;
            let px = ui.rect(full);
            let vpx = ui.rect(visible);
            let radius = ui.px(PAGE_RADIUS);
            let theme = ui.theme;

            if whole {
                // 完整可见：两层柔和阴影 + 圆角白纸。
                ui.renderer.draw_shadow(
                    px,
                    radius,
                    ui.px(10.0),
                    0.0,
                    (0.0, ui.px(2.0)),
                    theme.shadow.with_alpha(0x14),
                );
                ui.renderer.draw_shadow(
                    px,
                    radius,
                    ui.px(28.0),
                    0.0,
                    (0.0, ui.px(10.0)),
                    theme.shadow.with_alpha(0x1A),
                );
            }
            ui.renderer
                .draw_rect(vpx, if whole { radius } else { 0.0 }, Color::WHITE);

            match &self.slots[index].tex {
                Some(tex) => {
                    let uv = if whole {
                        [0.0, 0.0, 1.0, 1.0]
                    } else {
                        [
                            (visible.x - full.x) / full.w.max(1.0),
                            (visible.y - full.y) / full.h.max(1.0),
                            (visible.right() - full.x) / full.w.max(1.0),
                            (visible.bottom() - full.y) / full.h.max(1.0),
                        ]
                    };
                    // 纹理分辨率可能低于当前显示尺寸（缩放中）：拉伸绘制也不闪白。
                    ui.renderer.draw_image(
                        tex.handle,
                        vpx,
                        uv,
                        1.0,
                        if whole { radius } else { 0.0 },
                    );
                }
                None => {
                    // 骨架占位：白纸上盖一层极淡的灰色块。
                    let inner = vpx.inset(ui.px(1.0));
                    ui.renderer
                        .draw_rect(inner, ui.px(2.0), Color::from_argb(0x0A00_0000));
                }
            }
        }
        self.draw_scrollbar(ui);
    }

    /// 绘制滚动条：没有文档或内容不足一屏时整体隐藏。
    fn draw_scrollbar(&mut self, ui: &mut UiContext) {
        if self.pages.is_empty() {
            return;
        }
        let content = self.content_height();
        if content <= self.viewport.h + 0.5 {
            return;
        }
        let max = self.max_scroll();
        let rect = Rect::new(
            self.viewport.right() + SCROLLBAR_PAD,
            self.viewport.y + 4.0,
            SCROLLBAR_W,
            (self.viewport.h - 8.0).max(32.0),
        );
        let state = ScrollState {
            pos: if max > 0.0 { self.scroll_y / max } else { 0.0 },
            visible: (self.viewport.h / content).clamp(0.0, 1.0),
        };
        let (response, pos) = self.scrollbar.show(ui, rect, state);
        if response.changed {
            self.scroll_y = pos * max;
            self.target_y = self.scroll_y;
        }
    }

    // ---------------------------------------------------------------- 内部工具

    /// 第 `index` 页在窗口坐标系中的矩形（DIP）。
    pub fn page_rect(&self, index: usize) -> Rect {
        let page = self.pages[index];
        let width = page.width * self.zoom;
        let height = page.height * self.zoom;
        let x = self.viewport.x + (self.viewport.w - width) * 0.5 + self.pan_x;
        let y = self.viewport.y + self.origins[index] * self.zoom - self.scroll_y;
        Rect::new(x, y, width, height)
    }

    /// 当前应请求的分辨率等级；缩放手势进行中使用低一级，停止后补清晰纹理。
    fn desired_bucket(&self, now: Instant) -> f32 {
        let base = self.zoom * self.dpi;
        if now < self.zoom_settle_at {
            scale_bucket(base / ZOOM_STEP)
        } else {
            scale_bucket(base)
        }
    }

    fn target_size(&self, page: usize, bucket: f32) -> (u32, u32) {
        let size = self.pages[page];
        let mut width = size.width.max(1.0) * bucket;
        let mut height = size.height.max(1.0) * bucket;
        if width * height > MAX_TARGET_PIXELS {
            let k = (MAX_TARGET_PIXELS / (width * height)).sqrt();
            width *= k;
            height *= k;
        }
        (
            width.round().max(1.0) as u32,
            height.round().max(1.0) as u32,
        )
    }

    fn apply_fit_mode(&mut self) {
        let avail_w = self.available_width();
        let avail_h = (self.viewport.h - MARGIN * 2.0).max(80.0);
        let zoom = match self.zoom_mode {
            ZoomMode::FitWidth => avail_w / self.max_width.max(1.0),
            ZoomMode::FitPage => {
                let index = self.current_page.min(self.pages.len().saturating_sub(1));
                let (w, h) = self
                    .pages
                    .get(index)
                    .map(|page| (page.width.max(1.0), page.height.max(1.0)))
                    .unwrap_or((612.0, 792.0));
                (avail_w / w).min(avail_h / h)
            }
            ZoomMode::Custom => return,
        };
        self.set_zoom(zoom);
    }

    fn set_zoom(&mut self, zoom: f32) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if (zoom - self.zoom).abs() <= 1e-4 {
            return;
        }
        self.zoom = zoom;
        self.epoch_dirty = true;
    }

    fn set_zoom_anchored(&mut self, zoom: f32, anchor: (f32, f32), now: Instant) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let old = self.zoom;
        if (old - zoom).abs() < 1e-4 {
            return;
        }
        let ax = anchor.0 - self.viewport.x;
        let ay = anchor.1 - self.viewport.y;

        // 纵向：光标处的内容点（pt，含 margin）保持不变。
        let content_y = (self.scroll_y + ay) / old;
        // 横向：按光标下页面的居中位置换算平移量。
        let page_width = self.page_width_at(anchor.1);
        let center_old = (self.viewport.w - page_width * old) * 0.5;
        let center_new = (self.viewport.w - page_width * zoom) * 0.5;
        let offset = ax - center_old - self.pan_x;

        self.zoom = zoom;
        self.zoom_mode = ZoomMode::Custom;
        self.zoom_settle_at = now + ZOOM_SETTLE;
        self.scroll_y = (content_y * zoom - ay).max(0.0);
        self.target_y = self.scroll_y;
        self.pan_x = ax - center_new - offset * (zoom / old);
        self.clamp_scroll();
        self.clamp_pan();
        self.epoch_dirty = true;
    }

    /// 光标所在页的宽度（pt）；没有页面时回退到最大页宽。
    fn page_width_at(&self, window_y: f32) -> f32 {
        let y_pt = (self.scroll_y + window_y - self.viewport.y) / self.zoom.max(1e-4);
        match self.page_at(y_pt) {
            Some(index) => self.pages[index].width.max(1.0),
            None => self.max_width,
        }
    }

    fn page_at(&self, y_pt: f32) -> Option<usize> {
        if self.pages.is_empty() {
            return None;
        }
        let half = self.layout.gap * 0.5;
        for (index, page) in self.pages.iter().enumerate() {
            let top = self.origins[index] - half;
            let bottom = self.origins[index] + page.height + half;
            if y_pt >= top && y_pt <= bottom {
                return Some(index);
            }
            if y_pt < top {
                return Some(index);
            }
        }
        Some(self.pages.len() - 1)
    }

    fn update_current_page(&mut self) {
        if self.pages.is_empty() {
            return;
        }
        let y_pt = (self.scroll_y + self.viewport.h * 0.5) / self.zoom.max(1e-4);
        if let Some(page) = self.page_at(y_pt) {
            self.current_page = page.min(self.pages.len() - 1);
        }
    }

    fn clamp_scroll(&mut self) {
        let max = self.max_scroll();
        self.target_y = self.target_y.clamp(0.0, max);
        self.scroll_y = self.scroll_y.clamp(0.0, max);
    }

    fn clamp_pan(&mut self) {
        let over = (self.max_width * self.zoom - self.viewport.w).max(0.0) * 0.5;
        self.pan_x = if over <= 0.0 {
            0.0
        } else {
            self.pan_x.clamp(-over, over)
        };
    }
}

impl Default for DocumentView {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages() -> Vec<PageSize> {
        (0..5)
            .map(|_| PageSize {
                width: 600.0,
                height: 800.0,
            })
            .collect()
    }

    fn view() -> DocumentView {
        let mut view = DocumentView::new();
        let mut stale = view.set_pages(&pages());
        stale.clear();
        view.set_viewport(Rect::new(0.0, 80.0, 1000.0, 700.0), 1.0);
        view
    }

    #[test]
    fn fit_width_uses_viewport_and_margins() {
        let view = view();
        // (1000 - 48) / 600 = 1.5867 DIP / pt
        assert!((view.zoom - (952.0 / 600.0)).abs() < 1e-3, "{}", view.zoom);
        assert_eq!(view.current_page(), 0);
    }

    #[test]
    fn scroll_clamps_to_content() {
        let mut view = view();
        view.scroll_wheel(100.0);
        assert_eq!(view.target_y, view.max_scroll());
        view.scroll_wheel(-100.0);
        assert_eq!(view.target_y, 0.0);
    }

    #[test]
    fn zoom_at_keeps_anchor_content_point() {
        let mut view = view();
        let now = Instant::now();
        view.scroll_y = 300.0;
        view.target_y = 300.0;
        let anchor = (500.0, 400.0);
        let before = (view.scroll_y + anchor.1 - view.viewport.y) / view.zoom;
        view.zoom_at(1.5, anchor, now);
        let after = (view.scroll_y + anchor.1 - view.viewport.y) / view.zoom;
        assert!((before - after).abs() < 0.5, "{before} vs {after}");
        assert_eq!(view.zoom_mode, ZoomMode::Custom);
    }

    #[test]
    fn zoom_range_is_limited() {
        let mut view = view();
        let now = Instant::now();
        view.zoom_at(1000.0, (500.0, 400.0), now);
        assert!(view.zoom <= MAX_ZOOM + 1e-3);
        view.zoom_at(0.0001, (500.0, 400.0), now);
        assert!(view.zoom >= MIN_ZOOM - 1e-3);
    }

    #[test]
    fn jump_to_page_moves_scroll() {
        let mut view = view();
        view.jump_to_page(3, PageAlign::Top);
        assert!(view.scroll_y > 0.0);
        // 中心页推断应与跳转目标一致
        view.update(1.0 / 60.0, Instant::now());
        assert_eq!(view.current_page(), 3);
    }

    #[test]
    fn plan_requests_only_prefetch_range_and_center_first() {
        let mut view = view();
        let now = Instant::now();
        let requests = view.plan_requests(now).to_vec();
        assert!(!requests.is_empty());
        assert_eq!(requests[0].page, 0, "中心页应最优先");
        // 预取范围之外不应被请求
        assert!(requests.iter().all(|req| req.page < 5));
        assert!(requests.len() <= MAX_OUTSTANDING);
    }

    #[test]
    fn sharper_texture_replaces_older_and_frees_handle() {
        let mut view = view();
        let old = view.on_page_texture(0, TextureHandle::test(1), 300);
        assert!(old.is_none());
        let freed = view.on_page_texture(0, TextureHandle::test(2), 600);
        assert_eq!(freed, Some(TextureHandle::test(1)));
        // 更模糊的结果不被采用，直接释放
        let freed = view.on_page_texture(0, TextureHandle::test(3), 300);
        assert_eq!(freed, Some(TextureHandle::test(3)));
    }

    /// 页面矩形必须完整落在「内容区 − 2×24dip 留白」内（FitWidth 不允许右侧被裁切）。
    #[test]
    fn fit_width_keeps_page_inside_content_area() {
        // 各种内容区宽度：侧栏展开 / 收起、窗口缩放都只是改变这个宽度。
        for width in [240.0_f32, 480.0, 804.0, 1000.0, 1280.0, 2000.0] {
            let mut view = DocumentView::new();
            let mut stale = view.set_pages(&pages());
            stale.clear();
            let viewport = Rect::new(180.0, 80.0, width, 700.0);
            view.set_viewport(viewport, 1.0);
            view.update(1.0 / 60.0, Instant::now());

            let rect = view.page_rect(0);
            assert!(
                rect.right() <= viewport.right() - MARGIN + 0.5,
                "内容区 {width}：页面右边缘 {} 超出 {}",
                rect.right(),
                viewport.right() - MARGIN
            );
            assert!(
                rect.x >= viewport.x + MARGIN - 0.5,
                "内容区 {width}：页面左边缘 {} 小于 {}",
                rect.x,
                viewport.x + MARGIN
            );
        }
    }

    /// 侧栏展开（内容区变窄）→ 立即重算缩放，且视口中心的阅读位置不跳。
    #[test]
    fn viewport_shrink_refits_and_keeps_vertical_anchor() {
        let mut view = view();
        view.jump_to_page(2, PageAlign::Top);
        view.update(1.0 / 60.0, Instant::now());
        let before_zoom = view.zoom;
        let center_before = (view.scroll_y + view.viewport.h * 0.5) / view.zoom;

        // 侧栏展开：内容区变窄、起点右移
        let narrow = Rect::new(180.0, 80.0, 1000.0 - 196.0, 700.0);
        view.set_viewport(narrow, 1.0);
        view.update(1.0 / 60.0, Instant::now());

        assert!(view.zoom < before_zoom, "适应宽度后缩放应变小");
        let rect = view.page_rect(0);
        assert!(rect.right() <= narrow.right() - MARGIN + 0.5);
        let center_after = (view.scroll_y + view.viewport.h * 0.5) / view.zoom;
        assert!(
            (center_before - center_after).abs() < 1.0,
            "滚动锚点跳动：{center_before} vs {center_after}"
        );
    }

    /// 窗口坐标 ↔ 页内坐标的映射必须与页面矩形一致。
    #[test]
    fn window_and_page_coordinates_round_trip() {
        let view = view();
        let rect = view.page_rect(1);
        // 页面左上角 + 10pt / 20pt 处
        let x = rect.x + 10.0 * view.zoom;
        let y = rect.y + 20.0 * view.zoom;
        assert_eq!(view.page_at_window(x, y), Some(1));
        let (px, py) = view.window_to_page_pt(1, x, y);
        assert!((px - 10.0).abs() < 0.01, "{px}");
        assert!((py - 20.0).abs() < 0.01, "{py}");
        // 页内矩形反向映射
        let back = view.page_point_rect(1, RectPt::new(10.0, 20.0, 100.0, 12.0));
        assert!((back.x - x).abs() < 0.01);
        assert!((back.w - 100.0 * view.zoom).abs() < 0.01);
        // 页面之间的间隙不属于任何页
        assert_eq!(view.page_at_window(rect.x + 5.0, rect.bottom() + 2.0), None);
    }

    /// 搜索结果跳转：命中点应落在可视区中部附近。
    #[test]
    fn scroll_page_point_to_center_puts_hit_mid_viewport() {
        let mut view = view();
        view.scroll_page_point_to_center(3, 400.0);
        let now = Instant::now();
        // 动画推进到目标位置
        for _ in 0..100 {
            view.update(1.0 / 60.0, now);
        }
        let content_y = (view.origins[3] + 400.0) * view.zoom;
        let window_y = content_y - view.scroll_y;
        assert!(
            (window_y - view.viewport.h * 0.5).abs() < 1.0,
            "命中点 {window_y} 不在中部 {}",
            view.viewport.h * 0.5
        );
    }
}
