//! 应用外壳：命令行 → 文档 → 标题栏 / 命令栏 / 内容区 / 状态栏。
//!
//! 本任务只渲染**当前单页**（默认第 1 页）。连续滚动、文本层与搜索接入留给后续任务；
//! 这里保证布局、DPI、缩放切换与事件循环是最终形态。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use pdfcore::{DocInfo, Engine, Event, PageSize};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};

use crate::cli::{self, Cli};
use crate::gpu::{Align, GpuContext, Rect, Renderer, TextureHandle};
use crate::ui::commandbar::{self, CommandBar, CommandBarAction, CommandBarState};
use crate::ui::statusbar::{self, StatusBarState};
use crate::ui::theme::{Color, Theme};
use crate::ui::widgets::{info_bar, intersect, Button, InputState, Severity, UiContext};
use crate::win::{self, TitlebarCommand, TitlebarHit, WindowShell};

/// worker 线程数。
const WORKER_THREADS: usize = 4;
/// 内容区四周留白（DIP）。
const CONTENT_MARGIN: f32 = 24.0;
/// 页面纹理的像素上限（极端缩放下按比例缩小，避免纹理过大）。
const MAX_TARGET_PIXELS: f32 = 24.0 * 1024.0 * 1024.0;
/// 100% 缩放对应的 DIP / pt（96 DPI / 72 pt）。
const DIP_PER_PT: f32 = 96.0 / 72.0;
/// 缩放倍率上下限（DIP / pt）。
const MIN_FACTOR: f32 = 0.35;
const MAX_FACTOR: f32 = 12.0;
/// 页面纹理缓存预算。
const TEXTURE_BUDGET: usize = 256 * 1024 * 1024;

/// 启动事件循环。
pub fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = cli::parse_args(&args);
    if cli.help {
        cli::attach_console();
        print!("{}", cli::USAGE);
        return Ok(());
    }

    let event_loop = EventLoop::new().map_err(|e| anyhow!("创建事件循环失败：{e}"))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App::new(cli);
    event_loop
        .run_app(&mut app)
        .map_err(|e| anyhow!("事件循环异常退出：{e}"))?;
    Ok(())
}

/// 缩放方式。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Zoom {
    /// 适应内容区宽度。
    FitWidth,
    /// 固定倍率（DIP / pt）。
    Factor(f32),
}

impl Zoom {
    /// 当前缩放倍率（DIP / pt）。
    fn factor(self, page: PageSize, view_w_dip: f32) -> f32 {
        match self {
            Zoom::FitWidth => {
                let avail = (view_w_dip - CONTENT_MARGIN * 2.0).max(80.0);
                (avail / page.width.max(1.0)).clamp(MIN_FACTOR, MAX_FACTOR)
            }
            Zoom::Factor(f) => f.clamp(MIN_FACTOR, MAX_FACTOR),
        }
    }
}

/// 已渲染的页面位图。
struct PageTexture {
    handle: TextureHandle,
    page: usize,
}

/// 打开的文档及其渲染状态。
struct DocState {
    engine: Engine,
    info: DocInfo,
    path: PathBuf,
    page: usize,
    texture: Option<PageTexture>,
    /// 正在渲染的目标像素尺寸。
    pending: Option<(u32, u32)>,
    /// 渲染请求发出时间（用于统计耗时）。
    requested_at: Option<Instant>,
    render_ms: Option<f32>,
}

impl DocState {
    fn title(&self) -> &str {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("未命名.pdf")
    }

    fn page_size(&self, page: usize) -> Option<PageSize> {
        self.info.pages.get(page).copied()
    }
}

/// 各栏的 DIP 布局。
#[derive(Clone, Copy, Debug)]
struct Layout {
    titlebar: Rect,
    commandbar: Rect,
    content: Rect,
    statusbar: Rect,
}

impl Layout {
    fn new(width_dip: f32, height_dip: f32) -> Self {
        let titlebar = Rect::new(0.0, 0.0, width_dip, win::TITLEBAR_HEIGHT);
        let commandbar = Rect::new(0.0, titlebar.bottom(), width_dip, commandbar::HEIGHT);
        let status_h = statusbar::HEIGHT;
        let statusbar = Rect::new(
            0.0,
            (height_dip - status_h).max(commandbar.bottom()),
            width_dip,
            status_h,
        );
        let content = Rect::new(
            0.0,
            commandbar.bottom(),
            width_dip,
            (statusbar.y - commandbar.bottom()).max(0.0),
        );
        Self {
            titlebar,
            commandbar,
            content,
            statusbar,
        }
    }
}

/// 计算页面渲染的目标像素尺寸（保持页面宽高比）。
fn target_pixels(view_w_dip: f32, page: PageSize, zoom: Zoom, dpi: f32) -> (u32, u32) {
    let factor = zoom.factor(page, view_w_dip);
    let mut w = page.width.max(1.0) * factor * dpi;
    let mut h = page.height.max(1.0) * factor * dpi;
    if w * h > MAX_TARGET_PIXELS {
        let k = (MAX_TARGET_PIXELS / (w * h)).sqrt();
        w *= k;
        h *= k;
    }
    (w.round().max(1.0) as u32, h.round().max(1.0) as u32)
}

struct App {
    cli: Cli,
    shell: Option<WindowShell>,
    gpu: Option<GpuContext>,
    renderer: Option<Renderer>,
    theme: Theme,
    doc: Option<DocState>,
    zoom: Zoom,
    sidebar_open: bool,
    /// 内容区错误提示。
    error: Option<String>,
    commandbar: CommandBar,
    open_button: Button,
    input: InputState,
    modifiers: ModifiersState,
    start: Instant,
    last_frame: Instant,
    /// 下一次需要主动重绘的时刻（轮询渲染结果 / 光标闪烁）。
    next_tick: Option<Instant>,
    frame_samples: u32,
    frame_sum_ms: f32,
    last_avg_ms: Option<f32>,
}

impl App {
    fn new(cli: Cli) -> Self {
        let now = Instant::now();
        Self {
            cli,
            shell: None,
            gpu: None,
            renderer: None,
            theme: Theme::light(),
            doc: None,
            zoom: Zoom::FitWidth,
            sidebar_open: false,
            error: None,
            commandbar: CommandBar::new(),
            open_button: Button::new("打开 PDF"),
            input: InputState::default(),
            modifiers: ModifiersState::default(),
            start: now,
            last_frame: now,
            next_tick: None,
            frame_samples: 0,
            frame_sum_ms: 0.0,
            last_avg_ms: None,
        }
    }

    fn init(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let shell = WindowShell::create(event_loop)?;
        let gpu = GpuContext::new(shell.window.clone(), event_loop.owned_display_handle())?;
        let mut renderer = Renderer::new(&gpu)?;
        renderer.textures_mut().set_budget_bytes(TEXTURE_BUDGET);

        self.theme = Theme::light().with_accent(shell.dwm.accent);
        log::info!(
            "窗口 {}×{} @ {:.2}x，GPU = {} ({:?})",
            shell.size.width,
            shell.size.height,
            shell.scale,
            gpu.adapter_info.name,
            gpu.adapter_info.backend
        );

        self.shell = Some(shell);
        self.gpu = Some(gpu);
        self.renderer = Some(renderer);

        // 命令行给出的文件：失败只显示提示条，不阻止启动。
        if let Some(path) = self.cli.path.clone() {
            if let Err(err) = self.open_document(path) {
                let message = format!("{err:#}");
                log::error!("打开文档失败：{message}");
                self.error = Some(message);
            }
        }
        Ok(())
    }

    /// 读取并打开文档。
    fn open_document(&mut self, path: PathBuf) -> Result<()> {
        let bytes =
            std::fs::read(&path).with_context(|| format!("无法读取文件：{}", path.display()))?;
        let (engine, info) = Engine::open(Arc::new(bytes), WORKER_THREADS)?;
        if info.pages.is_empty() {
            return Err(anyhow!("文档没有任何页面：{}", path.display()));
        }
        let page = self.cli.page.saturating_sub(1).min(info.pages.len() - 1);
        log::info!(
            "已打开 {}（{} 页，定位第 {} 页）",
            path.display(),
            info.pages.len(),
            page + 1
        );
        self.doc = Some(DocState {
            engine,
            info,
            path,
            page,
            texture: None,
            pending: None,
            requested_at: None,
            render_ms: None,
        });
        self.error = None;
        self.request_redraw();
        Ok(())
    }

    /// 弹出系统文件对话框选择 PDF。
    fn pick_file(&mut self) {
        let picked = rfd::FileDialog::new()
            .add_filter("PDF 文档", &["pdf"])
            .set_title("打开 PDF")
            .pick_file();
        let Some(path) = picked else { return };
        if let Err(err) = self.open_document(path) {
            let message = format!("{err:#}");
            log::error!("打开文档失败：{message}");
            self.error = Some(message);
        }
    }

    fn request_redraw(&self) {
        if let Some(shell) = &self.shell {
            shell.window.request_redraw();
        }
    }

    fn page_count(&self) -> usize {
        self.doc
            .as_ref()
            .map(|doc| doc.info.pages.len())
            .unwrap_or(0)
    }

    fn current_page(&self) -> usize {
        self.doc.as_ref().map(|doc| doc.page).unwrap_or(0)
    }

    /// 当前缩放倍率（DIP / pt）。
    fn zoom_factor(&self) -> f32 {
        let scale = self.shell.as_ref().map(|shell| shell.scale).unwrap_or(1.0);
        let view_w = self
            .shell
            .as_ref()
            .map(|shell| shell.size.width as f32 / scale)
            .unwrap_or(1024.0);
        let page = self
            .doc
            .as_ref()
            .and_then(|doc| doc.page_size(doc.page))
            .unwrap_or(PageSize {
                width: 612.0,
                height: 792.0,
            });
        self.zoom.factor(page, view_w)
    }

    /// 缩放百分比（100% = 96 DPI 下的 1 pt）。
    fn zoom_percent(&self) -> f32 {
        self.zoom_factor() / DIP_PER_PT * 100.0
    }

    fn set_zoom_factor(&mut self, factor: f32) {
        self.zoom = Zoom::Factor(factor.clamp(MIN_FACTOR, MAX_FACTOR));
    }

    fn goto_page(&mut self, page: usize) {
        let Some(doc) = self.doc.as_mut() else {
            return;
        };
        let last = doc.info.pages.len().saturating_sub(1);
        let page = page.min(last);
        if doc.page != page {
            doc.page = page;
            doc.texture = None;
            doc.pending = None;
            self.request_redraw();
        }
    }

    /// 按当前布局请求页面位图（同一时间只保留一个在飞的请求）。
    fn sync_request(&mut self) {
        let Some(shell) = &self.shell else {
            return;
        };
        let view_w_dip = shell.size.width as f32 / shell.scale;
        let dpi = shell.scale;
        let zoom = self.zoom;
        // 已渲染位图的（页码, 宽, 高）；从纹理仓库读取，避免重复保存尺寸。
        let mut current: Option<(usize, u32, u32)> = None;
        if let Some(doc) = &self.doc {
            if let Some(tex) = &doc.texture {
                if let Some(renderer) = &self.renderer {
                    if let Some(entry) = renderer.textures().get(tex.handle) {
                        current = Some((tex.page, entry.width, entry.height));
                    }
                }
            }
        }
        let Some(doc) = self.doc.as_mut() else {
            return;
        };
        let Some(page) = doc.page_size(doc.page) else {
            return;
        };

        let target = target_pixels(view_w_dip, page, zoom, dpi);
        if doc.pending == Some(target) {
            return;
        }
        if let Some((index, width, height)) = current {
            if index == doc.page && (width, height) == target {
                doc.pending = None;
                return;
            }
        }
        // 尺寸 / 页码变化：递增 epoch，worker 会丢弃过期请求。
        let epoch = doc.engine.bump_epoch();
        doc.engine.request_page(doc.page, target.0, target.1, epoch);
        log::debug!(
            "请求渲染第 {} 页：{}×{}（epoch={epoch}）",
            doc.page + 1,
            target.0,
            target.1
        );
        doc.pending = Some(target);
        doc.requested_at = Some(Instant::now());
    }

    /// 取空 worker 事件队列，返回是否接收到了新的页面位图。
    fn poll_engine(&mut self) -> bool {
        let mut events = Vec::new();
        if let Some(doc) = &self.doc {
            while let Some(event) = doc.engine.try_recv() {
                events.push(event);
            }
        }
        let mut received = false;
        for event in events {
            received |= self.handle_event(event);
        }
        received
    }

    fn handle_event(&mut self, event: Event) -> bool {
        match event {
            Event::PageRendered {
                page,
                width,
                height,
                bgra,
            } => {
                let Some(doc) = self.doc.as_mut() else {
                    return false;
                };
                if page != doc.page {
                    return false;
                }
                let render_ms = doc
                    .requested_at
                    .take()
                    .map(|at| at.elapsed().as_secs_f32() * 1000.0);
                let Some(gpu) = self.gpu.as_ref() else {
                    return false;
                };
                let Some(renderer) = self.renderer.as_mut() else {
                    return false;
                };
                let Some(handle) = renderer.upload_bgra(gpu, width, height, &bgra) else {
                    doc.pending = None;
                    return false;
                };
                let old = doc.texture.replace(PageTexture { handle, page });
                if let Some(old) = old {
                    renderer.textures_mut().remove(old.handle);
                }
                doc.render_ms = render_ms;
                doc.pending = None;
                log::debug!("第 {} 页渲染完成：{width}×{height}", page + 1);
                true
            }
            Event::Failed { page, message } => {
                if let Some(doc) = self.doc.as_mut() {
                    doc.pending = None;
                }
                log::error!("渲染失败（page={page:?}）：{message}");
                self.error = Some(message);
                true
            }
            Event::ThumbRendered { .. } | Event::TextExtracted { .. } => false,
        }
    }

    /// 光标是否落在窗口装饰区域（标题栏 / 命令栏 / 状态栏）。
    fn in_chrome(&self, pos: (f32, f32)) -> bool {
        let Some(shell) = &self.shell else {
            return false;
        };
        let scale = shell.scale;
        let height = shell.size.height as f32;
        let chrome_bottom = (win::TITLEBAR_HEIGHT + commandbar::HEIGHT) * scale;
        let status_top = height - statusbar::HEIGHT * scale;
        pos.1 < chrome_bottom || pos.1 >= status_top
    }

    fn redraw(&mut self) {
        let started = Instant::now();
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_frame)
            .as_secs_f32()
            .clamp(0.0, 0.1);
        self.last_frame = now;
        let time = now.duration_since(self.start).as_secs_f32();

        // 1) 吸收渲染结果，2) 按需要请求新的位图。
        self.poll_engine();
        self.sync_request();

        // 绘制前先把不依赖 &mut Renderer 的状态取出来，避免借用冲突。
        let (scale, window) = match &self.shell {
            Some(shell) => (shell.scale, shell.window.clone()),
            None => return,
        };
        let layout = Layout::new(
            window.inner_size().width as f32 / scale,
            window.inner_size().height as f32 / scale,
        );
        let (titlebar_layout, titlebar_hover, maximized) = match &self.shell {
            Some(shell) => (shell.layout(), shell.titlebar.hover, shell.maximized),
            None => return,
        };
        let title = self.title_text().to_owned();
        let page = self.current_page();
        let page_count = self.page_count();
        let zoom_percent = self.zoom_percent();
        let render_ms = self.doc.as_ref().and_then(|doc| doc.render_ms);
        let show_stats = self.cli.stats;
        let theme = self.theme;

        let (Some(gpu), Some(renderer)) = (self.gpu.as_mut(), self.renderer.as_mut()) else {
            return;
        };
        let sidebar_open = self.sidebar_open;
        let has_doc = self.doc.is_some();
        // 输入边沿只消费一次：先取快照，再清掉 pressed / released。
        let input = self.input;
        self.input.pressed = false;
        self.input.released = false;
        let (events, open_clicked, animating) = {
            let mut ui = UiContext {
                renderer,
                theme: &theme,
                scale,
                dt,
                time,
                input,
                animating: false,
            };

            ui.renderer.begin_frame(gpu, scale, theme.background);

            // 标题栏（背景透出 Mica / 窗口底色）。
            draw_titlebar(
                &mut ui,
                &layout,
                &titlebar_layout,
                titlebar_hover,
                maximized,
                &title,
            );

            // 命令栏。
            let bar_state = CommandBarState {
                page,
                page_count,
                zoom_percent,
                sidebar_open,
                has_doc,
            };
            let events = self.commandbar.show(&mut ui, layout.commandbar, &bar_state);

            // 内容区。
            let open_clicked = draw_content(
                &mut ui,
                layout.content,
                self.doc.as_ref(),
                &self.error,
                &mut self.open_button,
            );

            // 状态栏。
            let status = StatusBarState {
                title: &title,
                page,
                page_count,
                zoom_percent,
                render_ms: if show_stats { render_ms } else { None },
            };
            statusbar::show(&mut ui, layout.statusbar, &status);

            let animating = ui.animating;
            ui.renderer.prepare(gpu);
            if let Err(err) = ui.renderer.present(gpu, &window) {
                log::error!("提交帧失败：{err:#}");
            }
            (events, open_clicked, animating)
        };

        // 交互动作在绘制结束后统一处理，避免借用冲突。
        if events.search_changed {
            log::debug!("搜索框内容：{:?}", self.commandbar.search_text());
        }
        if let Some(action) = events.action {
            self.apply_action(action);
            window.request_redraw();
        }
        if open_clicked {
            self.pick_file();
            window.request_redraw();
        }

        // 决定下一次主动重绘的时刻。
        let pending = self
            .doc
            .as_ref()
            .map(|doc| doc.pending.is_some())
            .unwrap_or(false);
        self.next_tick = if pending {
            Some(Instant::now() + Duration::from_millis(16))
        } else if self.commandbar.search_focused() {
            // 光标闪烁：500ms 一次足够。
            Some(Instant::now() + Duration::from_millis(500))
        } else {
            None
        };
        if animating {
            window.request_redraw();
        }

        self.record_stats(started);
    }

    fn title_text(&self) -> &str {
        self.doc
            .as_ref()
            .map(|doc| doc.title())
            .unwrap_or(win::TITLE)
    }

    fn apply_action(&mut self, action: CommandBarAction) {
        match action {
            CommandBarAction::ToggleSidebar => self.sidebar_open = !self.sidebar_open,
            CommandBarAction::Open => self.pick_file(),
            CommandBarAction::PrevPage => {
                let page = self.current_page().saturating_sub(1);
                self.goto_page(page);
            }
            CommandBarAction::NextPage => {
                let page = self.current_page() + 1;
                self.goto_page(page);
            }
            CommandBarAction::ZoomOut => {
                let factor = self.zoom_factor() / 1.25;
                self.set_zoom_factor(factor);
            }
            CommandBarAction::ZoomIn => {
                let factor = self.zoom_factor() * 1.25;
                self.set_zoom_factor(factor);
            }
            CommandBarAction::FitWidth => self.zoom = Zoom::FitWidth,
        }
    }

    /// `--stats`：每 60 帧打印一次帧耗时滚动平均。
    fn record_stats(&mut self, started: Instant) {
        if !self.cli.stats {
            return;
        }
        let ms = started.elapsed().as_secs_f32() * 1000.0;
        self.frame_samples += 1;
        self.frame_sum_ms += ms;
        if self.frame_samples < 60 {
            return;
        }
        let avg = self.frame_sum_ms / self.frame_samples as f32;
        self.frame_samples = 0;
        self.frame_sum_ms = 0.0;
        self.last_avg_ms = Some(avg);
        let cache = self
            .renderer
            .as_ref()
            .map(|renderer| {
                let store = renderer.textures();
                if store.is_empty() {
                    "纹理缓存：空".to_owned()
                } else {
                    format!(
                        "纹理缓存 {} 张 / {} KiB（预算 {} MiB）",
                        store.len(),
                        store.used_bytes() / 1024,
                        store.budget_bytes() / (1024 * 1024)
                    )
                }
            })
            .unwrap_or_default();
        println!(
            "frame: {avg:.2} ms（约 {:.0} fps） | {cache}",
            1000.0 / avg.max(0.01)
        );
    }

    /// 键盘输入；返回是否需要退出。
    fn on_key(&mut self, event: &KeyEvent) -> bool {
        if event.state != ElementState::Pressed {
            return false;
        }
        let ctrl = self.modifiers.control_key();
        let focused = self.commandbar.search_focused();

        if ctrl {
            match &event.logical_key {
                Key::Character(text) if text.eq_ignore_ascii_case("f") => {
                    self.commandbar.focus_search();
                    self.request_redraw();
                    return false;
                }
                Key::Character(text) if text.eq_ignore_ascii_case("o") => {
                    self.pick_file();
                    return false;
                }
                _ => {}
            }
        }

        if focused {
            match &event.logical_key {
                Key::Named(NamedKey::Backspace) => {
                    self.commandbar.search_backspace();
                }
                Key::Named(NamedKey::ArrowLeft) => {
                    self.commandbar.search_move(-1);
                }
                Key::Named(NamedKey::ArrowRight) => {
                    self.commandbar.search_move(1);
                }
                Key::Named(NamedKey::Escape) => self.commandbar.blur_search(),
                _ => {
                    if let Some(text) = &event.text {
                        self.commandbar.search_insert(text);
                    }
                }
            }
            return false;
        }

        match &event.logical_key {
            Key::Named(NamedKey::Escape) => return true,
            Key::Named(NamedKey::PageDown) | Key::Named(NamedKey::ArrowRight) => {
                let page = self.current_page() + 1;
                self.goto_page(page);
            }
            Key::Named(NamedKey::PageUp) | Key::Named(NamedKey::ArrowLeft) => {
                let page = self.current_page().saturating_sub(1);
                self.goto_page(page);
            }
            _ => {}
        }
        false
    }

    /// 鼠标左键：更新输入状态，并把标题栏交互交给 `WindowShell`。
    fn on_mouse(&mut self, state: ElementState, button: MouseButton, event_loop: &ActiveEventLoop) {
        if button != MouseButton::Left {
            return;
        }
        match state {
            ElementState::Pressed => {
                self.input.down = true;
                self.input.pressed = true;
                // 点击搜索框以外的区域时让它失焦。
                let cursor = self.input.cursor;
                let search = self.commandbar.search_rect();
                let scale = self.shell.as_ref().map(|shell| shell.scale).unwrap_or(1.0);
                let inside = cursor.0 >= search.x * scale
                    && cursor.0 < search.right() * scale
                    && cursor.1 >= search.y * scale
                    && cursor.1 < search.bottom() * scale;
                if !inside {
                    self.commandbar.blur_search();
                }
            }
            ElementState::Released => {
                self.input.down = false;
                self.input.released = true;
            }
        }

        let command = self
            .shell
            .as_mut()
            .and_then(|shell| shell.mouse_input(state, button));
        match command {
            Some(TitlebarCommand::Drag) => {
                if let Some(shell) = &self.shell {
                    if let Err(err) = shell.window.drag_window() {
                        log::warn!("拖动窗口失败：{err}");
                    }
                }
            }
            Some(TitlebarCommand::Minimize) => {
                if let Some(shell) = &self.shell {
                    shell.window.set_minimized(true);
                }
            }
            Some(TitlebarCommand::Maximize) => {
                if let Some(shell) = &self.shell {
                    let target = !shell.window.is_maximized();
                    shell.window.set_maximized(target);
                }
            }
            Some(TitlebarCommand::Close) => {
                event_loop.exit();
                return;
            }
            None => {}
        }
        self.request_redraw();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.shell.is_some() {
            return;
        }
        if let Err(err) = self.init(event_loop) {
            log::error!("初始化失败：{err:#}");
            event_loop.exit();
            return;
        }
        self.request_redraw();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(size) => {
                if let Some(shell) = self.shell.as_mut() {
                    shell.resize(size);
                }
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                }
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let mut size = None;
                if let Some(shell) = self.shell.as_mut() {
                    shell.scale_changed(scale_factor);
                    size = Some(shell.window.inner_size());
                }
                if let (Some(gpu), Some(size)) = (self.gpu.as_mut(), size) {
                    gpu.resize(size.width, size.height);
                }
                self.request_redraw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let pos = (position.x as f32, position.y as f32);
                let previous = self.input.cursor;
                self.input.cursor = pos;
                let titlebar_changed = self
                    .shell
                    .as_mut()
                    .map(|shell| shell.cursor_moved(pos))
                    .unwrap_or(false);
                // 只有落在装饰区域（或刚从装饰区域移出）时才需要重绘。
                if titlebar_changed || self.in_chrome(previous) || self.in_chrome(pos) {
                    self.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                let changed = self
                    .shell
                    .as_mut()
                    .map(|shell| shell.cursor_left())
                    .unwrap_or(false);
                if changed {
                    self.request_redraw();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.on_mouse(state, button, event_loop);
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput { ref event, .. } => {
                if self.on_key(event) {
                    event_loop.exit();
                    return;
                }
                self.request_redraw();
            }
            // 最大化 / 还原后按钮图标需要切换。
            WindowEvent::Occluded(false) => self.request_redraw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // --stats 测量模式连续重绘（Fifo 呈现被垂直同步限速，不是忙等）。
        if self.cli.stats {
            self.request_redraw();
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        // 有渲染任务在飞或搜索框聚焦（光标闪烁）时按需轮询，其余时间完全休眠。
        let Some(tick) = self.next_tick else {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        };
        if tick > Instant::now() {
            event_loop.set_control_flow(ControlFlow::WaitUntil(tick));
            return;
        }
        self.next_tick = None;
        if self.poll_engine() {
            self.request_redraw();
        }
        event_loop.set_control_flow(ControlFlow::Wait);
    }
}

/// 绘制标题栏与系统按钮。`titlebar_layout` 为物理像素。
fn draw_titlebar(
    ui: &mut UiContext,
    layout: &Layout,
    titlebar_layout: &win::TitlebarLayout,
    hover: TitlebarHit,
    maximized: bool,
    title: &str,
) {
    let theme = ui.theme;
    let rect = layout.titlebar;

    // 标题文字：避开右侧三个系统按钮。
    let buttons_left = titlebar_layout
        .rect_of(TitlebarHit::Minimize)
        .map(|(x, _, _, _)| x / ui.scale)
        .unwrap_or(rect.right());
    let title_rect = Rect::new(
        rect.x + 12.0,
        rect.y,
        (buttons_left - rect.x - 24.0).max(40.0),
        rect.h,
    );
    ui.renderer.draw_text(
        title,
        ui.rect(title_rect),
        ui.px(theme.fonts.caption),
        400,
        theme.text_secondary,
        Align::Left,
        true,
    );

    for hit in [
        TitlebarHit::Minimize,
        TitlebarHit::Maximize,
        TitlebarHit::Close,
    ] {
        let Some((x, y, w, h)) = titlebar_layout.rect_of(hit) else {
            continue;
        };
        let button = Rect::new(x, y, w, h);
        let hovered = hover == hit;
        if hovered {
            let background = if ui.input.down {
                theme.control_pressed
            } else if hit == TitlebarHit::Close {
                Color::from_argb(0xFFC4_2B1C)
            } else {
                theme.control_hover
            };
            ui.renderer.draw_rect(button, 0.0, background);
        }
        let glyph = match hit {
            TitlebarHit::Minimize => '\u{E921}',
            TitlebarHit::Maximize if maximized => '\u{E923}',
            TitlebarHit::Maximize => '\u{E922}',
            TitlebarHit::Close => '\u{E8BB}',
            TitlebarHit::None | TitlebarHit::Drag => continue,
        };
        let color = if hovered && hit == TitlebarHit::Close {
            Color::WHITE
        } else {
            theme.text_primary
        };
        ui.renderer.draw_icon(glyph, button, ui.px(10.0), color);
    }
}

/// 内容区：空状态 / 错误提示 / 页面位图。返回「打开 PDF」是否被点击。
fn draw_content(
    ui: &mut UiContext,
    rect: Rect,
    doc: Option<&DocState>,
    error: &Option<String>,
    open_button: &mut Button,
) -> bool {
    let theme = ui.theme;

    // 错误提示条（浮动在内容区顶部）。
    if let Some(message) = error {
        let width = (rect.w - CONTENT_MARGIN * 2.0).clamp(200.0, 640.0);
        let bar = Rect::new(
            rect.x + CONTENT_MARGIN,
            rect.y + CONTENT_MARGIN,
            width,
            44.0,
        );
        info_bar(ui, bar, message, Severity::Error);
    }

    let Some(doc) = doc else {
        // 空状态：图标 + 说明 + 打开按钮。
        let icon_size = 48.0;
        let center_y = rect.y + rect.h * 0.42;
        let icon_rect = Rect::new(
            rect.x + (rect.w - icon_size) * 0.5,
            center_y - icon_size,
            icon_size,
            icon_size,
        );
        ui.renderer.draw_icon(
            '\u{E8E5}',
            ui.rect(icon_rect),
            ui.px(icon_size),
            theme.text_secondary,
        );
        let text_rect = Rect::new(
            rect.x + 24.0,
            center_y + 8.0,
            (rect.w - 48.0).max(80.0),
            28.0,
        );
        ui.renderer.draw_text(
            "打开一个 PDF 文件开始阅读",
            ui.rect(text_rect),
            ui.px(theme.fonts.subtitle),
            400,
            theme.text_secondary,
            Align::Center,
            true,
        );
        let button = Rect::new(
            rect.x + (rect.w - 120.0) * 0.5,
            text_rect.bottom() + 16.0,
            120.0,
            32.0,
        );
        return open_button.show(ui, button).clicked;
    };

    let Some(texture) = &doc.texture else {
        let hint = Rect::new(rect.x, rect.y + rect.h * 0.45, rect.w, 24.0);
        ui.renderer.draw_text(
            "正在渲染页面…",
            ui.rect(hint),
            ui.px(theme.fonts.body),
            400,
            theme.text_secondary,
            Align::Center,
            false,
        );
        return false;
    };
    let Some((tex_w, tex_h)) = ui
        .renderer
        .textures()
        .get(texture.handle)
        .map(|entry| (entry.width, entry.height))
    else {
        return false;
    };

    // 按物理像素 1:1 绘制（纹理已是目标分辨率），超出内容区时用 UV 裁剪。
    let page_w = tex_w as f32 / ui.scale;
    let page_h = tex_h as f32 / ui.scale;
    let padded = rect.inset(CONTENT_MARGIN);
    let avail_h = padded.h.max(0.0);
    let x = rect.x + (rect.w - page_w) * 0.5;
    let y = if page_h <= avail_h {
        rect.y + CONTENT_MARGIN + (avail_h - page_h) * 0.5
    } else {
        rect.y + CONTENT_MARGIN
    };
    let full = Rect::new(x, y, page_w, page_h);
    let visible = intersect(full, rect);
    if visible.w < 1.0 || visible.h < 1.0 {
        return false;
    }

    let whole = (visible.w - full.w).abs() < 0.5 && (visible.h - full.h).abs() < 0.5;
    let radius = ui.px(theme.radii.medium);
    if whole {
        // 完整可见：白色纸张 + 两层柔和阴影 + 圆角。
        ui.renderer.draw_shadow(
            ui.rect(full),
            radius,
            ui.px(10.0),
            0.0,
            (0.0, ui.px(2.0)),
            theme.shadow.with_alpha(0x14),
        );
        ui.renderer.draw_shadow(
            ui.rect(full),
            radius,
            ui.px(28.0),
            0.0,
            (0.0, ui.px(10.0)),
            theme.shadow.with_alpha(0x1A),
        );
        ui.renderer.draw_rect(ui.rect(full), radius, Color::WHITE);
        ui.renderer.draw_image(
            texture.handle,
            ui.rect(full),
            [0.0, 0.0, 1.0, 1.0],
            1.0,
            radius,
        );
    } else {
        let uv = [
            (visible.x - full.x) / full.w.max(1.0),
            (visible.y - full.y) / full.h.max(1.0),
            (visible.right() - full.x) / full.w.max(1.0),
            (visible.bottom() - full.y) / full.h.max(1.0),
        ];
        ui.renderer.draw_rect(ui.rect(visible), 0.0, Color::WHITE);
        ui.renderer
            .draw_image(texture.handle, ui.rect(visible), uv, 1.0, 0.0);
    }
    false
}
