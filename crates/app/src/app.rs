//! 应用外壳：命令行 → 文档 → 标题栏 / 命令栏 / 侧栏 / 内容区 / 状态栏。
//!
//! 布局、DPI 与事件循环是最终形态：内容区承载连续滚动的 [`DocumentView`]，
//! 左侧是可折叠的缩略图 [`Sidebar`]，两者都按 `scale_factor` 缩放。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use pdfcore::{Engine, Event};
use winit::application::ApplicationHandler;
use winit::event::{
    ElementState, KeyEvent, MouseButton, MouseScrollDelta, Touch, TouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::Theme as SystemTheme;

use crate::cli::{self, Cli};
use crate::gpu::{Align, GpuContext, Rect, Renderer, TextureHandle, UploadTarget};
use crate::settings::{self, ColorMode, RenderMode, Settings};
use crate::single_instance::{self, ForwardRequest, Role};
use crate::ui::commandbar::{self, CommandBar, CommandBarAction, CommandBarState};
use crate::ui::settings_panel::{PanelEvents, SettingsChange, SettingsPanel};
use crate::ui::statusbar::{self, StatusBarState};
use crate::ui::theme::{Color, Theme};
use crate::ui::widgets::{
    estimate_text_width, info_bar, intersect, Button, InputState, Severity, UiContext,
};
use crate::view::document::{DocumentView, PageAlign, ZoomMode, SCROLLBAR_INSET};
use crate::view::search::Search;
use crate::view::selection::Selection;
use crate::view::sidebar::Sidebar;
use crate::view::text::TextLayer;
use crate::win::{self, TitlebarCommand, TitlebarHit, WindowShell};

/// worker 线程数。
const WORKER_THREADS: usize = 4;
/// 页面纹理缓存预算。
const TEXTURE_BUDGET: usize = 256 * 1024 * 1024;
/// 单帧最多提交的纹理上传字节数：按字节限流，避免大页面挤占主线程与显存带宽
/// （每帧至少放行一张，防止队列被单张大页面长期堵死）。
const UPLOAD_BYTES_PER_FRAME: usize = 16 * 1024 * 1024;
/// 事件队列上限。
const MAX_QUEUED_EVENTS: usize = 64;
/// 内容区四周留白（DIP），用于空状态与提示条。
const CONTENT_MARGIN: f32 = 24.0;
/// 每帧最多发出的文本层请求数（避免挤占可见页的渲染任务）。
const MAX_TEXT_REQUESTS_PER_FRAME: usize = 4;
/// 状态栏短暂提示的显示时长。
const NOTICE_DURATION: Duration = Duration::from_millis(1600);
/// 搜索命中高亮色（全部命中，半透明黄）。
const HIT_COLOR: u32 = 0x40FF_D24A;
/// 当前搜索命中填充色（更强的黄）。
const HIT_CURRENT_COLOR: u32 = 0x80FF_B900;
/// 文本选区不透明度（强调色 30%）。
const SELECTION_ALPHA: u8 = 0x4D;
/// 开启「预渲染」时的页面预取范围（屏）。
const PREFETCH_SCREENS_ON: f32 = 2.5;
/// 关闭「预渲染」时的页面预取范围（屏）。
const PREFETCH_SCREENS_OFF: f32 = 1.0;

/// 拖入非 PDF 文件时的提示。
const DROP_NOTICE: &str = "仅支持 PDF 文件";

/// 事件循环的用户事件：第一实例收到第二实例的转发请求。
pub enum UserEvent {
    /// 第二实例要求打开某个文件（或只把窗口前置）。
    Open(ForwardRequest),
}

/// 启动事件循环。
pub fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = cli::parse_args(&args);
    if cli.help {
        cli::attach_console();
        print!("{}", cli::USAGE);
        return Ok(());
    }

    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| anyhow!("创建事件循环失败：{e}"))?;
    event_loop.set_control_flow(ControlFlow::Wait);

    // 单实例：已有实例在运行则转发请求后立即退出（退出码 0）。
    let proxy = event_loop.create_proxy();
    let request = ForwardRequest {
        path: cli.path.clone(),
        page: cli.page_explicit.then_some(cli.page),
    };
    let primary = match single_instance::claim(&request, move |request| {
        if proxy.send_event(UserEvent::Open(request)).is_err() {
            log::warn!("唤醒主线程失败：事件循环已退出");
        }
    }) {
        Role::Primary(primary) => primary,
        Role::Forwarded => {
            log::info!("已有实例在运行，请求已转发，本进程退出");
            return Ok(());
        }
    };

    let mut app = App::new(cli);
    event_loop
        .run_app(&mut app)
        .map_err(|e| anyhow!("事件循环异常退出：{e}"))?;
    // 互斥量保持到事件循环结束，之后释放。
    drop(primary);
    Ok(())
}

/// 文件后缀是否为 PDF（大小写不敏感）。
fn is_pdf(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

/// 通知资源管理器「文件关联已变化」（失败忽略）。
///
/// 安装包写注册表后资源管理器可能仍缓存旧的默认程序 / 图标；启动时刷一次即可。
fn notify_association_changed() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        log::debug!("已发送 SHCNE_ASSOCCHANGED");
    }
}

/// 打开的文档及其渲染状态。
struct DocState {
    engine: Engine,
    path: PathBuf,
    /// 最近一次页面渲染耗时（毫秒）。
    render_ms: Option<f32>,
    /// 本批请求的发起时刻（用于统计渲染耗时）。
    requested_at: Option<Instant>,
}

impl DocState {
    fn title(&self) -> &str {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("未命名.pdf")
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
    /// `titlebar_h` 为 0 时表示全屏（标题栏隐藏，命令栏上移）。
    fn new(width_dip: f32, height_dip: f32, titlebar_h: f32) -> Self {
        let titlebar = Rect::new(0.0, 0.0, width_dip, titlebar_h);
        let commandbar = Rect::new(0.0, titlebar.bottom(), width_dip, commandbar::HEIGHT);
        // 状态栏固定在窗口底部，内容区不得覆盖它。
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

struct App {
    cli: Cli,
    shell: Option<WindowShell>,
    gpu: Option<GpuContext>,
    renderer: Option<Renderer>,
    theme: Theme,
    doc: Option<DocState>,
    view: DocumentView,
    sidebar: Sidebar,
    /// worker 回传但尚未处理的事件（受每帧上传预算限制）。
    events: VecDeque<Event>,
    /// 内容区错误提示。
    error: Option<String>,
    commandbar: CommandBar,
    open_button: Button,
    input: InputState,
    modifiers: ModifiersState,
    /// 各页文本层缓存（选择 / 搜索共用）。
    texts: TextLayer,
    /// 文本选择状态。
    selection: Selection,
    /// 全文搜索状态。
    search: Search,
    /// 剪贴板（懒初始化，避免启动时就占用系统剪贴板）。
    clipboard: Option<arboard::Clipboard>,
    /// 状态栏短暂提示（文本、开始时刻）。
    notice: Option<(String, Instant)>,
    /// 当前被拖入窗口的文件（用于绘制拖放覆盖层）。
    drag_hover: Option<PathBuf>,
    /// 窗口状态是否已保存（避免退出流程里重复写盘）。
    state_saved: bool,
    /// 中键拖动时上一次光标 y（DIP）。
    drag_y: Option<f32>,
    /// 当前活动触摸点 id（多点触控只跟第一根手指，其余忽略）。
    touch_id: Option<u64>,
    /// 触摸拖动滚动时上一次光标 y（DIP）；`None` 表示本次触摸不滚动内容。
    touch_pan: Option<f32>,
    /// 用户设置（持久化到 `%APPDATA%\HpPdfReader\settings.json`）。
    settings: Settings,
    /// 设置浮层。
    panel: SettingsPanel,
    /// 窗口所在显示服务的句柄（重建 GPU 时复用）。
    display: Option<OwnedDisplayHandle>,
    /// 系统当前是否为深色模式。
    system_dark: bool,
    start: Instant,
    last_frame: Instant,
    /// 下一次需要主动重绘的时刻（轮询渲染结果 / 光标闪烁）。
    next_tick: Option<Instant>,
    frame_samples: u32,
    frame_sum_ms: f32,
    /// 最近一帧的可见页区间与请求数（--stats 输出）。
    stats_visible: (usize, usize),
    stats_requests: usize,
}

impl App {
    fn new(cli: Cli) -> Self {
        let now = Instant::now();
        let settings = settings::load();
        let panel = SettingsPanel::new(&settings);
        Self {
            cli,
            shell: None,
            gpu: None,
            renderer: None,
            theme: Theme::light(),
            doc: None,
            view: DocumentView::new(),
            sidebar: Sidebar::new(),
            events: VecDeque::new(),
            error: None,
            commandbar: CommandBar::new(),
            open_button: Button::new("打开 PDF"),
            input: InputState::default(),
            modifiers: ModifiersState::default(),
            texts: TextLayer::new(),
            selection: Selection::new(),
            search: Search::new(),
            clipboard: None,
            notice: None,
            drag_hover: None,
            state_saved: false,
            drag_y: None,
            touch_id: None,
            touch_pan: None,
            settings,
            panel,
            display: None,
            system_dark: false,
            start: now,
            last_frame: now,
            next_tick: None,
            frame_samples: 0,
            frame_sum_ms: 0.0,
            stats_visible: (0, 0),
            stats_requests: 0,
        }
    }

    fn init(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let mut shell = WindowShell::create(event_loop)?;
        self.system_dark = win::system_is_dark(&shell.window);
        let dark = self.settings.color_mode.is_dark(self.system_dark);
        shell.set_dark(dark);
        let display = event_loop.owned_display_handle();
        let gpu = GpuContext::new(
            shell.window.clone(),
            display.clone(),
            self.settings.render_mode.prefers_software(),
        )?;
        let mut renderer = Renderer::new(&gpu)?;
        renderer.textures_mut().set_budget_bytes(TEXTURE_BUDGET);
        renderer.warm_up_text(shell.scale);

        self.theme = Theme::by_dark(dark).with_accent(shell.dwm.accent);
        log::info!(
            "窗口 {}×{} @ {:.2}x，深色模式 = {}，GPU = {} ({:?})",
            shell.size.width,
            shell.size.height,
            shell.scale,
            dark,
            gpu.adapter_info.name,
            gpu.adapter_info.backend
        );

        self.shell = Some(shell);
        self.gpu = Some(gpu);
        self.renderer = Some(renderer);
        self.display = Some(display);
        self.apply_view_settings();

        // 安装包写入文件关联后让资源管理器立即刷新图标 / 默认程序。
        // 只在启动时调用一次，成本极低；没有注册表变化时也无副作用。
        notify_association_changed();

        // 命令行给出的文件：失败只显示提示条，不阻止启动。
        if let Some(path) = self.cli.path.clone() {
            if let Err(err) = self.open_document(path, self.cli.page) {
                let message = format!("{err:#}");
                log::error!("打开文档失败：{message}");
                self.error = Some(message);
            }
        }
        Ok(())
    }

    /// 把设置同步到文档视图（平滑滚动 / 预取范围）。
    fn apply_view_settings(&mut self) {
        self.view.set_smooth_scroll(self.settings.smooth_scroll);
        self.view.set_prefetch_screens(if self.settings.prerender {
            PREFETCH_SCREENS_ON
        } else {
            PREFETCH_SCREENS_OFF
        });
    }

    /// 应用一项设置变化：主题 / 渲染方式 / 滚动 / 预渲染，并立即落盘。
    fn apply_settings(&mut self, change: SettingsChange) {
        match change {
            SettingsChange::ColorMode => {
                let dark = self.settings.color_mode.is_dark(self.system_dark);
                let accent = self
                    .shell
                    .as_ref()
                    .map(|shell| shell.dwm.accent)
                    .unwrap_or_else(|| Theme::light().accent);
                self.theme = Theme::by_dark(dark).with_accent(accent);
                if let Some(shell) = self.shell.as_mut() {
                    shell.set_dark(dark);
                }
                log::info!(
                    "颜色模式已切换：{}（深色 = {dark}）",
                    self.settings.color_mode.label()
                );
            }
            SettingsChange::RenderMode => self.rebuild_gpu(),
            SettingsChange::Scroll | SettingsChange::Performance => self.apply_view_settings(),
        }
        if let Err(err) = settings::save(&self.settings) {
            log::warn!("保存设置失败：{err:#}");
            self.notice = Some(("设置保存失败".to_owned(), Instant::now()));
        }
        self.panel.sync(&self.settings);
        self.request_redraw();
    }

    /// 重建 GPU 上下文与渲染器（在 GPU / CPU 渲染之间切换）。
    ///
    /// 纹理仓库随渲染器一起重建，因此视图里的旧句柄全部作废，
    /// 下一帧会按当前视口重新请求页面纹理。
    fn rebuild_gpu(&mut self) {
        let (Some(shell), Some(display)) = (self.shell.as_ref(), self.display.clone()) else {
            return;
        };
        let window = shell.window.clone();
        let scale = shell.scale;
        let software = self.settings.render_mode.prefers_software();
        // 部分机器的软件适配器（DX12 WARP）无法为本窗口创建交换链，wgpu 会
        // 以校验错误 panic；这里兜住 panic，失败时保留原上下文并回退设置。
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let gpu = GpuContext::new(window, display, software)?;
            let mut renderer = Renderer::new(&gpu)?;
            renderer.textures_mut().set_budget_bytes(TEXTURE_BUDGET);
            renderer.warm_up_text(scale);
            Ok::<_, anyhow::Error>((gpu, renderer))
        }));
        match built {
            Ok(Ok((gpu, renderer))) => {
                log::info!("渲染方式已切换：{}", gpu.adapter_label());
                self.gpu = Some(gpu);
                self.renderer = Some(renderer);
                self.view.invalidate_textures();
                self.sidebar.invalidate_textures();
                self.events.clear();
            }
            Ok(Err(err)) => {
                log::error!("重建渲染器失败：{err:#}");
                self.notice = Some(("切换渲染方式失败".to_owned(), Instant::now()));
            }
            Err(_) => {
                log::error!("软件渲染不可用（交换链创建失败），已回退到原渲染方式");
                self.notice = Some(("该设备不支持 CPU 渲染，已回退".to_owned(), Instant::now()));
                // 回退设置，避免下次启动再次失败。
                self.settings.render_mode = RenderMode::Auto;
                self.panel.sync(&self.settings);
                if let Err(err) = settings::save(&self.settings) {
                    log::warn!("保存设置失败：{err:#}");
                }
            }
        }
    }

    /// 打开 / 关闭设置面板。
    fn toggle_settings_panel(&mut self) {
        if self.panel.is_open() {
            self.panel.close();
            log::info!("设置面板已关闭");
        } else {
            let bounds = self.window_rect_dip();
            let top = self.commandbar_bottom();
            self.panel.sync(&self.settings);
            self.panel.open(bounds, top);
            log::info!("设置面板已打开（{bounds:?}，命令栏下沿 {top}）");
        }
        self.request_redraw();
    }

    /// 整窗矩形（DIP）。
    fn window_rect_dip(&self) -> Rect {
        let Some(shell) = self.shell.as_ref() else {
            return Rect::default();
        };
        let scale = shell.scale.max(0.5);
        Rect::new(
            0.0,
            0.0,
            shell.size.width as f32 / scale,
            shell.size.height as f32 / scale,
        )
    }

    /// 命令栏下沿（DIP）：标题栏（全屏时为 0）+ 命令栏高度。
    fn commandbar_bottom(&self) -> f32 {
        let titlebar = self
            .shell
            .as_ref()
            .map(|shell| shell.titlebar_height())
            .unwrap_or(win::TITLEBAR_HEIGHT);
        titlebar + commandbar::HEIGHT
    }

    /// 读取并打开文档，`page` 为 1 起的初始页。
    fn open_document(&mut self, path: PathBuf, page: usize) -> Result<()> {
        let bytes =
            std::fs::read(&path).with_context(|| format!("无法读取文件：{}", path.display()))?;
        let (engine, info) = Engine::open(Arc::new(bytes), WORKER_THREADS)
            .map_err(|err| anyhow!("{}", friendly_pdf_error(&err)))?;
        if info.pages.is_empty() {
            return Err(anyhow!("文档没有任何页面：{}", path.display()));
        }
        let page = page.saturating_sub(1).min(info.pages.len() - 1);
        log::info!(
            "已打开 {}（{} 页，定位第 {} 页）",
            path.display(),
            info.pages.len(),
            page + 1
        );

        // 换文档：释放旧纹理，重置两个视图的页面数据。
        let stale = self.view.set_pages(&info.pages);
        self.release(stale);
        let stale = self.sidebar.set_pages(&info.pages);
        self.release(stale);
        self.events.clear();
        // 换文档：丢弃旧文档尚未完成的纹理上传，避免旧位图落到新文档页面上。
        if let (Some(gpu), Some(renderer)) = (self.gpu.as_ref(), self.renderer.as_mut()) {
            renderer.discard_uploads(gpu);
        }
        // 换文档：文本层、选区与搜索结果全部失效。
        self.texts.clear();
        self.selection.clear();
        self.search.clear();
        self.notice = None;
        self.doc = Some(DocState {
            engine,
            path,
            render_ms: None,
            requested_at: None,
        });
        self.view.jump_to_page(page, PageAlign::Top);
        self.error = None;
        // 预渲染：不等首帧就发出首屏与相邻页的请求，减少打开时的空白时间。
        if self.settings.prerender {
            self.request_textures(Instant::now());
        }
        self.request_redraw();
        Ok(())
    }

    /// 释放纹理句柄。
    fn release(&mut self, handles: Vec<TextureHandle>) {
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        for handle in handles {
            renderer.textures_mut().remove(handle);
        }
    }

    /// 弹出系统文件对话框选择 PDF。
    fn pick_file(&mut self) {
        let picked = rfd::FileDialog::new()
            .add_filter("PDF 文档", &["pdf"])
            .set_title("打开 PDF")
            .pick_file();
        let Some(path) = picked else { return };
        if let Err(err) = self.open_document(path, 1) {
            let message = format!("{err:#}");
            log::error!("打开文档失败：{message}");
            self.error = Some(message);
        }
    }

    /// 拖放 / 对话框打开：只接受 PDF，其它类型给一条短暂提示。
    fn open_dropped(&mut self, path: PathBuf) {
        if !is_pdf(&path) {
            log::info!("忽略非 PDF 拖放：{}", path.display());
            self.notice = Some((DROP_NOTICE.to_owned(), Instant::now()));
            self.request_redraw();
            return;
        }
        if let Err(err) = self.open_document(path, 1) {
            let message = format!("{err:#}");
            log::error!("打开拖放文件失败：{message}");
            self.error = Some(message);
        }
    }

    /// 第二实例的转发请求：前置窗口并按请求打开文档。
    fn on_forward_request(&mut self, request: ForwardRequest) {
        if let Some(shell) = &self.shell {
            win::restore_and_foreground(&shell.window);
        }
        if let Some(path) = request.path {
            let page = request.page.unwrap_or(1);
            if let Err(err) = self.open_document(path, page) {
                let message = format!("{err:#}");
                log::error!("转发打开失败：{message}");
                self.error = Some(message);
            }
        } else if let Some(page) = request.page {
            // 只带页码：沿用当前文档跳页。
            self.view
                .jump_to_page(page.saturating_sub(1), PageAlign::Top);
        }
        self.request_redraw();
    }

    /// 保存窗口尺寸 / 最大化状态（退出时调用；只写一次）。
    fn save_window_state(&mut self) {
        if self.state_saved {
            return;
        }
        // 窗口可能已经销毁（尺寸为 0）：此时不覆盖上次的良好状态。
        let Some(shell) = &self.shell else {
            return;
        };
        let size = shell.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let state = win::state_of(&shell.window);
        self.state_saved = true;
        match win::save_state(&state) {
            Ok(()) => log::info!(
                "已保存窗口状态：{:.0}×{:.0}，最大化 {}",
                state.width,
                state.height,
                state.maximized
            ),
            Err(err) => log::warn!("保存窗口状态失败：{err:#}"),
        }
    }

    /// 切换全屏（F11）：隐藏标题栏，命令栏保留。
    fn toggle_fullscreen(&mut self) {
        let Some(shell) = self.shell.as_mut() else {
            return;
        };
        shell.toggle_fullscreen();
        // 进入 / 退出全屏后客户区尺寸变化：Surface 跟着重配一次，
        // 即使系统的 Resized 事件晚到或丢失，也不会出现画面拉伸 / 卡在旧尺寸。
        let size = shell.window.inner_size();
        shell.size = size;
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.resize(size.width, size.height);
        }
        self.request_redraw();
    }

    fn request_redraw(&self) {
        if let Some(shell) = &self.shell {
            shell.window.request_redraw();
        }
    }

    /// 把 worker 事件搬到本地队列（不在此处上传纹理）。
    fn drain_events(&mut self) {
        let Some(doc) = &self.doc else {
            return;
        };
        while self.events.len() < MAX_QUEUED_EVENTS {
            let Some(event) = doc.engine.try_recv() else {
                break;
            };
            self.events.push_back(event);
        }
    }

    /// 处理队列中的事件；页面纹理上传受每帧字节预算限制。返回本帧提交的上传数。
    fn process_events(&mut self, now: Instant) -> usize {
        let mut submitted = 0usize;
        let mut bytes = 0usize;
        while let Some(event) = self.events.front() {
            let cost = match event {
                Event::PageRendered { width, height, .. }
                | Event::ThumbRendered { width, height, .. } => {
                    *width as usize * 4 * *height as usize
                }
                _ => 0,
            };
            // 每帧至少放行一张，避免大页面把队列永久堵住。
            if submitted > 0 && bytes + cost > UPLOAD_BYTES_PER_FRAME {
                break;
            }
            let Some(event) = self.events.pop_front() else {
                break;
            };
            match event {
                Event::PageRendered {
                    page,
                    width,
                    height,
                    rgba,
                } => {
                    let (Some(gpu), Some(renderer)) = (self.gpu.as_ref(), self.renderer.as_mut())
                    else {
                        continue;
                    };
                    if !renderer.upload_rgba(gpu, UploadTarget::Page(page), width, height, rgba) {
                        continue;
                    }
                    submitted += 1;
                    bytes += cost;
                    let elapsed = self
                        .doc
                        .as_mut()
                        .and_then(|doc| doc.requested_at.take())
                        .map(|at| now.saturating_duration_since(at).as_secs_f32() * 1000.0);
                    if let Some(doc) = self.doc.as_mut() {
                        doc.render_ms = elapsed;
                    }
                    log::debug!("第 {} 页渲染完成：{width}×{height}", page + 1);
                }
                Event::ThumbRendered {
                    page,
                    width,
                    height,
                    rgba,
                } => {
                    let (Some(gpu), Some(renderer)) = (self.gpu.as_ref(), self.renderer.as_mut())
                    else {
                        continue;
                    };
                    if !renderer.upload_rgba(gpu, UploadTarget::Thumb(page), width, height, rgba) {
                        continue;
                    }
                    submitted += 1;
                    bytes += cost;
                }
                Event::TextExtracted { page, text } => {
                    // 文本到达：缓存后让搜索按需重算（幂等）。
                    self.texts.on_ready(page, text);
                    self.search.invalidate();
                }
                Event::Failed { page, message } => {
                    log::error!("渲染失败（page={page:?}）：{message}");
                    // 若该页正好有在飞的文本请求，说明是文本提取失败：标记后不再重试。
                    if let Some(page) = page {
                        self.texts.on_failed(page, now);
                    }
                    self.error = Some(message);
                }
            }
        }
        submitted
    }

    /// 收取上传线程完成的纹理，更新页面 / 缩略图句柄。返回应用的数量。
    fn apply_uploads(&mut self) -> usize {
        let Some(renderer) = self.renderer.as_mut() else {
            return 0;
        };
        let done = renderer.poll_uploads();
        let mut applied = 0;
        for upload in done {
            let stale = match upload.target {
                UploadTarget::Page(page) => {
                    self.view.on_page_texture(page, upload.handle, upload.width)
                }
                UploadTarget::Thumb(page) => {
                    self.sidebar.on_thumb(page, upload.handle, upload.width)
                }
            };
            if let Some(handle) = stale {
                renderer.textures_mut().remove(handle);
            }
            applied += 1;
        }
        applied
    }

    /// 按当前布局与缩放向引擎发出页面 / 缩略图请求。
    fn request_textures(&mut self, now: Instant) {
        if self.doc.is_none() {
            return;
        }
        // 纹理可能被 LRU 淘汰：先清掉落空的句柄，再重新请求。
        {
            let renderer = self.renderer.as_ref();
            let alive = |handle: TextureHandle| {
                renderer.is_some_and(|renderer| renderer.textures().get(handle).is_some())
            };
            self.view.prune(&alive);
            self.sidebar.prune(&alive);
        }

        self.stats_visible = self.view.visible_range();

        let requests = self.view.plan_requests(now);
        let thumbs = self.sidebar.plan_requests(now);
        let count = requests.len();
        if count > 0 {
            log::debug!("请求页面纹理 {count} 张");
        }
        self.stats_requests = count;

        let Some(doc) = &self.doc else {
            return;
        };
        let epoch = doc.engine.current_epoch();
        for request in requests {
            doc.engine
                .request_page(request.page, request.width, request.height, epoch);
        }
        for thumb in thumbs {
            doc.engine.request_thumb(thumb.page, thumb.width, epoch);
        }
        if count > 0 || !thumbs.is_empty() {
            if let Some(doc) = self.doc.as_mut() {
                if doc.requested_at.is_none() {
                    doc.requested_at = Some(now);
                }
            }
        }
    }

    // ---------------------------------------------------------------- 文本：选择 / 搜索

    /// 请求某页文本层（已经请求过或已就绪时什么也不做）。
    fn request_page_text(&mut self, page: usize) {
        let planned = self.texts.plan(std::iter::once(page), Instant::now(), 1);
        if planned.is_empty() {
            return;
        }
        if let Some(doc) = &self.doc {
            for page in planned {
                doc.engine.request_text(page);
            }
        }
    }

    /// 搜索时遍历全文档请求文本（每帧限量，避免挤占可见页渲染）。
    fn request_search_texts(&mut self, now: Instant) {
        if !self.search.wants_texts() {
            return;
        }
        let Some(doc) = &self.doc else {
            return;
        };
        let pages: Vec<usize> = (0..doc.engine.page_count()).collect();
        let planned = self
            .texts
            .plan(pages.into_iter(), now, MAX_TEXT_REQUESTS_PER_FRAME);
        for page in planned {
            doc.engine.request_text(page);
        }
    }

    /// 同步搜索框文本 → 防抖 → 重算命中；命中变化时滚动到当前命中。
    fn update_search(&mut self, now: Instant) {
        let query = self.commandbar.search_text().to_owned();
        self.search.set_query(&query, now);
        self.request_search_texts(now);
        let Some(doc) = &self.doc else {
            return;
        };
        let page_count = doc.engine.page_count();
        if self.search.poll(now, page_count, &self.texts) && self.search.current_hit().is_some() {
            self.jump_to_current_hit();
        }
    }

    /// 滚动到当前命中（位于可视区中部）。
    fn jump_to_current_hit(&mut self) {
        let Some(hit) = self.search.current_hit() else {
            return;
        };
        let (page, y) = (hit.page, hit.mid_y());
        self.view.scroll_page_point_to_center(page, y);
        self.request_redraw();
    }

    /// 切换搜索命中（正为下一个）并跳转。
    fn step_search(&mut self, dir: i32) {
        if self.search.step(dir) {
            self.jump_to_current_hit();
        }
        self.request_redraw();
    }

    /// 关闭搜索：清空查询词与高亮。
    fn close_search(&mut self) {
        self.commandbar.search_clear();
        self.commandbar.blur_search();
        self.search.clear();
        self.request_redraw();
    }

    /// 左键按下：命中页面则开始文本选择（文本未就绪时先请求，本次按下忽略）。
    fn press_selection(&mut self) {
        if self.doc.is_none() {
            return;
        }
        let cursor = self.cursor_dip();
        let viewport = self.view.viewport();
        if cursor.0 < viewport.x
            || cursor.0 >= viewport.right()
            || cursor.1 < viewport.y
            || cursor.1 >= viewport.bottom()
        {
            // 内容区之外（命令栏 / 侧栏 / 状态栏）不参与文本选择。
            return;
        }
        let Some(page) = self.view.page_at_window(cursor.0, cursor.1) else {
            // 点在页间留白：清除选区。
            self.selection.clear();
            self.request_redraw();
            return;
        };
        self.request_page_text(page);
        let Some(text) = self.texts.get(page).cloned() else {
            return;
        };
        let (x, y) = self.view.window_to_page_pt(page, cursor.0, cursor.1);
        self.selection.press(page, &text, x, y, Instant::now());
        self.request_redraw();
    }

    /// 左键拖动：更新选区终点。
    fn drag_selection(&mut self) {
        let Some(page) = self.selection.drag_page() else {
            return;
        };
        let Some(text) = self.texts.get(page).cloned() else {
            return;
        };
        let cursor = self.cursor_dip();
        let (x, y) = self.view.window_to_page_pt(page, cursor.0, cursor.1);
        self.selection.drag(&text, x, y);
        self.request_redraw();
    }

    /// Ctrl+A：全选当前页。
    fn select_all_page(&mut self) {
        let page = self.view.current_page();
        self.request_page_text(page);
        let Some(text) = self.texts.get(page).cloned() else {
            return;
        };
        self.selection.select_all(page, &text);
        self.request_redraw();
    }

    /// Ctrl+C：复制选区；没有选区时复制当前页全文。
    fn copy_selection(&mut self) {
        let page = self.view.current_page();
        let mut content = self.selection.text(&self.texts).unwrap_or_default();
        if content.is_empty() {
            if let Some(text) = self.texts.get(page) {
                content = text.text_in(0, text.len());
            }
        }
        if content.is_empty() {
            // 文本层还没到：先请求，就绪后再复制即可。
            self.request_page_text(page);
            return;
        }
        self.set_clipboard(content);
    }

    /// 写入剪贴板，并在状态栏给一个短暂提示。
    fn set_clipboard(&mut self, content: String) {
        if self.clipboard.is_none() {
            match arboard::Clipboard::new() {
                Ok(clipboard) => self.clipboard = Some(clipboard),
                Err(err) => {
                    log::warn!("初始化剪贴板失败：{err}");
                    self.notice = Some(("复制失败".to_owned(), Instant::now()));
                    return;
                }
            }
        }
        let Some(clipboard) = self.clipboard.as_mut() else {
            return;
        };
        match clipboard.set_text(content) {
            Ok(()) => {
                log::info!("已复制选区文本");
                self.notice = Some(("已复制".to_owned(), Instant::now()));
            }
            Err(err) => {
                log::warn!("写入剪贴板失败：{err}");
                self.notice = Some(("复制失败".to_owned(), Instant::now()));
            }
        }
        self.request_redraw();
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

        let Some(shell) = &self.shell else {
            return;
        };
        let scale = shell.scale;
        let window = shell.window.clone();
        let size = window.inner_size();
        let layout = Layout::new(
            size.width as f32 / scale,
            size.height as f32 / scale,
            shell.titlebar_height(),
        );
        // 整窗矩形（DIP）：悬浮提示的可用范围。
        let window_rect = Rect::new(
            0.0,
            0.0,
            size.width as f32 / scale,
            size.height as f32 / scale,
        );

        // 1) 布局：侧栏宽度 → 内容区（右侧给滚动条留 16dip）。
        self.sidebar.set_area(layout.content, scale);
        let sidebar_w = self.sidebar.width();
        let content = Rect::new(
            layout.content.x + sidebar_w,
            layout.content.y,
            (layout.content.w - sidebar_w - SCROLLBAR_INSET).max(80.0),
            layout.content.h,
        );
        self.view.set_viewport(content, scale);

        // 2) 吸收渲染结果（受每帧字节预算限制），再收取上传线程完成的纹理。
        self.drain_events();
        let submitted = self.process_events(now);
        let uploaded = self.apply_uploads();
        let uploads_pending = self
            .renderer
            .as_ref()
            .is_some_and(|renderer| renderer.textures().uploads_in_flight() > 0);
        let backlog = !self.events.is_empty() || uploads_pending || submitted > 0;

        // 3) 推进动画；分辨率等级变化时递增 epoch，让 worker 丢弃过期请求。
        let animating_view = self.view.update(dt, now);
        let animating_sidebar = self.sidebar.update(dt);
        let animating = animating_view || animating_sidebar;
        if self.view.take_epoch_bump() {
            if let Some(doc) = &self.doc {
                doc.engine.bump_epoch();
            }
        }
        self.sidebar.set_current(self.view.current_page());

        // 4) 请求纹理。
        self.request_textures(now);

        // 4.5) 文本层：搜索防抖、命中重算与按需请求。
        self.update_search(now);
        let search_hits = self.search.counter();
        let notice = self
            .notice
            .as_ref()
            .filter(|(_, at)| now.saturating_duration_since(*at) < NOTICE_DURATION)
            .map(|(text, _)| text.clone());

        // 5) 绘制。
        let (titlebar_layout, titlebar_hover, maximized, fullscreen) = match &self.shell {
            Some(shell) => (
                shell.layout(),
                shell.titlebar.hover,
                shell.maximized,
                shell.fullscreen,
            ),
            None => return,
        };
        let title = self
            .doc
            .as_ref()
            .map(|doc| doc.title().to_owned())
            .unwrap_or_else(|| win::TITLE.to_owned());
        let page = self.view.current_page();
        let page_count = self.view.page_count();
        let has_doc = self.doc.is_some();
        // 没有文档时不显示视图内部默认缩放（避免出现无意义的 149%）。
        let zoom_percent = if has_doc {
            self.view.zoom_percent()
        } else {
            100.0
        };
        let sidebar_open = self.sidebar.is_open();
        let render_ms = self.doc.as_ref().and_then(|doc| doc.render_ms);
        let settings_open = self.panel.is_open();
        // 设置面板里展示的当前适配器（取自渲染上下文，重建后自动更新）。
        let adapter_label = self
            .gpu
            .as_ref()
            .map(|gpu| gpu.adapter_label())
            .unwrap_or_default();

        let (Some(gpu), Some(renderer)) = (self.gpu.as_mut(), self.renderer.as_mut()) else {
            return;
        };
        let theme = self.theme;
        // 输入边沿只消费一次：先取快照，再清掉 pressed / released。
        let input = self.input;
        self.input.pressed = false;
        self.input.released = false;

        let (events, open_clicked, sidebar_clicked, panel_events, animating_ui) = {
            let mut ui = UiContext {
                renderer,
                theme: &theme,
                scale,
                dt,
                time,
                input,
                animating: false,
                overlay: false,
            };

            ui.renderer.begin_frame(gpu, scale, theme.background);

            // 标题栏（背景透出 Mica / 窗口底色）；全屏时隐藏。
            if !fullscreen {
                draw_titlebar(
                    &mut ui,
                    &layout,
                    &titlebar_layout,
                    titlebar_hover,
                    maximized,
                    &title,
                );
            }

            // 命令栏。
            let bar_state = CommandBarState {
                page,
                page_count,
                zoom_percent,
                sidebar_open,
                has_doc,
                search_hits,
                settings_open,
                fullscreen,
                window: window_rect,
            };
            let events = self.commandbar.show(&mut ui, layout.commandbar, &bar_state);

            // 侧栏（在内容区左侧）。
            let sidebar_clicked = self.sidebar.draw(&mut ui);

            // 内容区：空状态 / 错误提示 / 连续滚动页面。
            let open_clicked = if has_doc {
                self.view.draw(&mut ui);
                // 页面位图之上：搜索命中 → 当前命中 → 文本选区。
                draw_text_layers(
                    &mut ui,
                    &self.view,
                    &self.search,
                    &self.selection,
                    &self.texts,
                );
                false
            } else if self.drag_hover.is_some() {
                // 拖放中不画空状态文字：文字图层在覆盖层之上，会穿帮。
                false
            } else {
                draw_empty(&mut ui, layout.content, &self.error, &mut self.open_button)
            };
            // 拖放覆盖层：拖入文件时盖在内容区之上。
            if let Some(path) = &self.drag_hover {
                draw_drop_overlay(&mut ui, layout.content, path);
            }
            if has_doc {
                if let Some(message) = &self.error {
                    let width = (layout.content.w - CONTENT_MARGIN * 2.0).clamp(200.0, 640.0);
                    let bar = Rect::new(
                        layout.content.x + sidebar_w + CONTENT_MARGIN,
                        layout.content.y + CONTENT_MARGIN,
                        width,
                        44.0,
                    );
                    info_bar(&mut ui, bar, message, Severity::Error);
                }
            }

            // 状态栏。
            let status = StatusBarState {
                title: &title,
                page,
                page_count,
                zoom_percent,
                render_ms: if self.cli.stats { render_ms } else { None },
                search: search_hits,
                notice: notice.as_deref(),
            };
            statusbar::show(&mut ui, layout.statusbar, &status);

            // 设置浮层：最后绘制，压在页面与工具栏之上。
            let panel_events = if self.panel.is_open() {
                self.panel.show(
                    &mut ui,
                    window_rect,
                    layout.commandbar.bottom(),
                    &mut self.settings,
                    &adapter_label,
                )
            } else {
                PanelEvents::default()
            };

            let animating_ui = ui.animating;
            ui.renderer.prepare(gpu);
            if let Err(err) = ui.renderer.present(gpu, &window) {
                log::error!("提交帧失败：{err:#}");
            }
            (
                events,
                open_clicked,
                sidebar_clicked,
                panel_events,
                animating_ui,
            )
        };

        // 设置浮层：关闭 / 应用变化（放在绘制之后，避免借用冲突）。
        if panel_events.close {
            self.panel.close();
            window.request_redraw();
        }
        if let Some(change) = panel_events.change {
            self.apply_settings(change);
        }

        // 交互动作在绘制结束后统一处理，避免借用冲突。
        if events.search_changed {
            log::debug!("搜索框内容：{:?}", self.commandbar.search_text());
        }
        if let Some(dir) = events.search_nav {
            self.step_search(dir);
        }
        if let Some(action) = events.action {
            self.apply_action(action);
            window.request_redraw();
        }
        if open_clicked {
            self.pick_file();
            window.request_redraw();
        }
        if let Some(page) = sidebar_clicked {
            // 侧栏点选：目标页居中，视觉上更稳。
            self.view.scroll_to_page(page, PageAlign::Center);
            window.request_redraw();
        }

        // 决定下一次主动重绘的时刻：有任务在飞就短轮询，否则完全休眠。
        let busy = backlog
            || uploaded > 0
            || self.view.has_pending()
            || self.sidebar.has_pending()
            || self.texts.pending()
            || self.search.is_pending()
            || animating
            || animating_ui;
        self.next_tick = if busy {
            Some(Instant::now() + Duration::from_millis(16))
        } else if self.commandbar.search_focused() || notice.is_some() {
            Some(Instant::now() + Duration::from_millis(500))
        } else {
            None
        };
        if animating || animating_ui {
            window.request_redraw();
        }

        self.record_stats(started, uploaded);
    }

    fn apply_action(&mut self, action: CommandBarAction) {
        let now = Instant::now();
        match action {
            CommandBarAction::ToggleSidebar => self.sidebar.toggle(),
            CommandBarAction::Open => self.pick_file(),
            CommandBarAction::PrevPage => {
                let page = self.view.current_page().saturating_sub(1);
                self.view.scroll_to_page(page, PageAlign::Top);
            }
            CommandBarAction::NextPage => {
                let page = self.view.current_page() + 1;
                self.view.scroll_to_page(page, PageAlign::Top);
            }
            CommandBarAction::ZoomOut => self.view.zoom_step(-1, now),
            CommandBarAction::ZoomIn => self.view.zoom_step(1, now),
            CommandBarAction::FitWidth => self.view.set_zoom_mode(ZoomMode::FitWidth),
            CommandBarAction::FitPage => self.view.set_zoom_mode(ZoomMode::FitPage),
            CommandBarAction::OpenSettings => self.toggle_settings_panel(),
            CommandBarAction::ToggleFullscreen => self.toggle_fullscreen(),
        }
    }

    /// `--stats`：每 60 帧打印一次帧耗时滚动平均、纹理缓存与可见页信息。
    fn record_stats(&mut self, started: Instant, uploaded: usize) {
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
        let (first, last) = self.stats_visible;
        println!(
            "frame: {avg:.2} ms（约 {:.0} fps） | {cache} | 可见页 {}..{} | 本帧请求 {} 页 / 上传 {uploaded} 张 | 缩放 {:.0}%",
            1000.0 / avg.max(0.01),
            first + 1,
            last + 1,
            self.stats_requests,
            self.view.zoom_percent()
        );
    }

    /// 键盘输入；返回是否需要退出。
    fn on_key(&mut self, event: &KeyEvent) -> bool {
        if event.state != ElementState::Pressed {
            return false;
        }
        // 设置面板打开时 Esc 只关面板，不退出程序。
        if self.panel.is_open() && matches!(event.logical_key, Key::Named(NamedKey::Escape)) {
            self.panel.close();
            self.request_redraw();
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
                // Ctrl+W：关闭窗口（等同于标题栏关闭按钮）。
                Key::Character(text) if text.eq_ignore_ascii_case("w") => return true,
                // 搜索框聚焦时不抢占全选 / 复制（留给文本输入）。
                Key::Character(text) if text.eq_ignore_ascii_case("a") && !focused => {
                    self.select_all_page();
                    return false;
                }
                Key::Character(text) if text.eq_ignore_ascii_case("c") && !focused => {
                    self.copy_selection();
                    return false;
                }
                Key::Character(text) if text == "=" || text == "+" => {
                    self.apply_action(CommandBarAction::ZoomIn);
                    return false;
                }
                Key::Character(text) if text == "-" => {
                    self.apply_action(CommandBarAction::ZoomOut);
                    return false;
                }
                Key::Character(text) if text == "0" => {
                    self.apply_action(CommandBarAction::FitWidth);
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
                // Enter 下一个命中，Shift+Enter 上一个。
                Key::Named(NamedKey::Enter) => {
                    let dir = if self.modifiers.shift_key() { -1 } else { 1 };
                    self.step_search(dir);
                }
                Key::Named(NamedKey::Escape) => self.close_search(),
                _ => {
                    if let Some(text) = &event.text {
                        self.commandbar.search_insert(text);
                    } else if !ctrl {
                        // 注入式键盘事件只带 logical_key，没有 text。
                        if let Key::Character(text) = &event.logical_key {
                            self.commandbar.search_insert(text);
                        }
                    }
                }
            }
            return false;
        }

        // 滚动 / 翻页全部走视图的同一条动画路径。
        match &event.logical_key {
            // Esc：全屏时先退出全屏（全屏下标题栏被隐藏，键盘是最后一道出口）。
            Key::Named(NamedKey::Escape) => {
                if self.shell.as_ref().is_some_and(|shell| shell.fullscreen) {
                    self.toggle_fullscreen();
                    return false;
                }
                return true;
            }
            // F11：切换全屏（隐藏标题栏，命令栏保留）。
            Key::Named(NamedKey::F11) => self.toggle_fullscreen(),
            Key::Named(NamedKey::PageDown) | Key::Named(NamedKey::Space) => {
                self.view.page_step(1);
            }
            Key::Named(NamedKey::PageUp) => self.view.page_step(-1),
            Key::Named(NamedKey::Home) => self.view.scroll_home(),
            Key::Named(NamedKey::End) => self.view.scroll_end(),
            Key::Named(NamedKey::ArrowDown) => self.view.line_step(1),
            Key::Named(NamedKey::ArrowUp) => self.view.line_step(-1),
            Key::Named(NamedKey::ArrowRight) => {
                let page = self.view.current_page() + 1;
                self.view.scroll_to_page(page, PageAlign::Top);
            }
            Key::Named(NamedKey::ArrowLeft) => {
                let page = self.view.current_page().saturating_sub(1);
                self.view.scroll_to_page(page, PageAlign::Top);
            }
            _ => {}
        }
        false
    }

    /// 鼠标按键：更新输入状态，并把标题栏交互交给 `WindowShell`。
    fn on_mouse(&mut self, state: ElementState, button: MouseButton, event_loop: &ActiveEventLoop) {
        match button {
            MouseButton::Middle => {
                // 中键拖动：与滚轮 / 方向键同一条滚动路径。
                let cursor = self.cursor_dip();
                match state {
                    ElementState::Pressed => self.drag_y = Some(cursor.1),
                    ElementState::Released => self.drag_y = None,
                }
                self.request_redraw();
                return;
            }
            MouseButton::Left => {}
            _ => return,
        }

        match state {
            ElementState::Pressed => {
                self.input.down = true;
                self.input.pressed = true;
                if self.panel.is_open() {
                    // 面板打开时点击面板外：先关闭面板，并吞掉这次按下，
                    // 避免同一帧又触发命令栏按钮或开始文本选择。
                    let cursor = self.cursor_dip();
                    if !self.panel.contains(cursor) {
                        self.panel.close();
                        self.commandbar.blur_search();
                        self.input.down = false;
                        self.input.pressed = false;
                    }
                } else {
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
                    // 内容区内按下：开始文本选择（未命中页面则清除选区）。
                    self.press_selection();
                }
            }
            ElementState::Released => {
                self.input.down = false;
                self.input.released = true;
                self.selection.release();
            }
        }

        let command = self
            .shell
            .as_mut()
            .and_then(|shell| shell.mouse_input(state, button));
        if self.apply_titlebar_command(command, true, event_loop) {
            return;
        }
        self.request_redraw();
    }

    /// 执行标题栏命令；返回是否需要退出程序。
    ///
    /// `allow_drag` 为假时（触摸输入）不进入系统拖动循环：手指按下标题栏拖动区
    /// 只记录一次按下，避免把触摸卡在窗口拖动里。
    fn apply_titlebar_command(
        &mut self,
        command: Option<TitlebarCommand>,
        allow_drag: bool,
        event_loop: &ActiveEventLoop,
    ) -> bool {
        match command {
            Some(TitlebarCommand::Drag) => {
                if allow_drag {
                    if let Some(shell) = &self.shell {
                        if let Err(err) = shell.window.drag_window() {
                            log::warn!("拖动窗口失败：{err}");
                        }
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
                self.save_window_state();
                event_loop.exit();
                return true;
            }
            None => {}
        }
        false
    }

    /// 光标位置（DIP）。
    fn cursor_dip(&self) -> (f32, f32) {
        let scale = self.shell.as_ref().map(|shell| shell.scale).unwrap_or(1.0);
        (self.input.cursor.0 / scale, self.input.cursor.1 / scale)
    }

    /// 触屏事件。
    ///
    /// Windows 上触摸只会产生 `WindowEvent::Touch`（winit 处理了 WM_POINTER / WM_TOUCH，
    /// 系统不再补发兼容鼠标消息），所以这里把触摸映射成「左键按下 + 单指拖动滚动」，
    /// 否则纯触屏设备上点哪里都没有反应。
    fn on_touch(&mut self, touch: Touch, event_loop: &ActiveEventLoop) {
        let pos = (touch.location.x as f32, touch.location.y as f32);
        match touch.phase {
            TouchPhase::Started => {
                if self.touch_id.is_some() {
                    // 多点触控只跟第一根手指，其余手指忽略。
                    return;
                }
                self.touch_id = Some(touch.id);
                self.input.cursor = pos;
                if let Some(shell) = self.shell.as_mut() {
                    shell.cursor_moved(pos);
                    // 触摸不像鼠标点击那样把窗口带到前台：补一次焦点，
                    // 否则全屏后窗口拿不到键盘事件，F11 / Esc 都失效。
                    shell.window.focus_window();
                }
                self.touch_pressed(event_loop);
            }
            TouchPhase::Moved => {
                if self.touch_id != Some(touch.id) {
                    return;
                }
                self.input.cursor = pos;
                if let Some(shell) = self.shell.as_mut() {
                    shell.cursor_moved(pos);
                }
                self.touch_moved();
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                if self.touch_id != Some(touch.id) {
                    return;
                }
                self.touch_id = None;
                self.input.cursor = pos;
                self.touch_released();
            }
        }
    }

    /// 触屏按下：等价于左键按下（按钮 / 标题栏可点），内容区改为单指拖动滚动。
    fn touch_pressed(&mut self, event_loop: &ActiveEventLoop) {
        self.input.down = true;
        self.input.pressed = true;
        self.touch_pan = None;

        // 设置面板打开时点面板外：关闭面板并吞掉这次按下（与鼠标一致）。
        if self.panel.is_open() {
            let cursor = self.cursor_dip();
            if !self.panel.contains(cursor) {
                self.panel.close();
                self.commandbar.blur_search();
                self.input.down = false;
                self.input.pressed = false;
            }
            self.request_redraw();
            return;
        }

        // 点到搜索框以外的区域时让搜索框失焦。
        let cursor = self.input.cursor;
        let search = self.commandbar.search_rect();
        let scale = self.shell.as_ref().map(|shell| shell.scale).unwrap_or(1.0);
        let inside_search = cursor.0 >= search.x * scale
            && cursor.0 < search.right() * scale
            && cursor.1 >= search.y * scale
            && cursor.1 < search.bottom() * scale;
        if !inside_search {
            self.commandbar.blur_search();
        }

        // 标题栏：与鼠标同一条命中 / 命令路径（触摸不进入系统拖动循环）。
        let hit = self
            .shell
            .as_ref()
            .map(|shell| shell.hit(cursor))
            .unwrap_or(TitlebarHit::None);
        if hit != TitlebarHit::None {
            let command = self
                .shell
                .as_mut()
                .and_then(|shell| shell.mouse_input(ElementState::Pressed, MouseButton::Left));
            self.apply_titlebar_command(command, false, event_loop);
            self.request_redraw();
            return;
        }

        // 内容区：单指拖动滚动（触摸不启动文本选择，避免滑动时误选中文字）。
        let dip = self.cursor_dip();
        let viewport = self.view.viewport();
        if dip.0 >= viewport.x
            && dip.0 < viewport.right()
            && dip.1 >= viewport.y
            && dip.1 < viewport.bottom()
        {
            self.touch_pan = Some(dip.1);
        }
        self.request_redraw();
    }

    /// 触屏拖动：内容跟随手指移动（与中键拖动同一条滚动路径）。
    fn touch_moved(&mut self) {
        let Some(last) = self.touch_pan else {
            return;
        };
        let cursor = self.cursor_dip();
        let dy = cursor.1 - last;
        self.touch_pan = Some(cursor.1);
        if dy != 0.0 {
            self.view.drag_scroll(dy);
            self.request_redraw();
        }
    }

    /// 触屏抬起：复位左键状态，让命令栏 / 侧栏按钮能在本帧完成点击。
    fn touch_released(&mut self) {
        self.input.down = false;
        self.input.released = true;
        self.touch_pan = None;
        self.selection.release();
        if let Some(shell) = self.shell.as_mut() {
            shell.mouse_input(ElementState::Released, MouseButton::Left);
        }
        self.request_redraw();
    }

    /// 滚轮：普通滚动内容区 / 侧栏，Ctrl+滚轮以光标为锚点缩放。
    fn on_wheel(&mut self, delta: MouseScrollDelta) {
        // 设置面板打开时不滚动文档，避免误操作。
        if self.panel.is_open() {
            return;
        }
        let now = Instant::now();
        let ctrl = self.modifiers.control_key();
        let cursor = self.cursor_dip();
        if ctrl {
            let factor = match delta {
                MouseScrollDelta::LineDelta(_, y) => 1.1_f32.powf(y),
                MouseScrollDelta::PixelDelta(pos) => 1.1_f32.powf(pos.y as f32 / 120.0),
            };
            if factor.is_finite() && (factor - 1.0).abs() > f32::EPSILON {
                self.view.zoom_at(factor, cursor, now);
            }
            self.request_redraw();
            return;
        }
        // 方向：winit 约定「正 = 滚轮向前 / 手指上推」。
        // 默认按 Windows 传统方向（正 → 视口向文档开头翻），
        // 开启「自然滚动」后取反，让内容跟随手指移动。
        let sign = if self.settings.natural_scroll {
            1.0
        } else {
            -1.0
        };
        match delta {
            MouseScrollDelta::LineDelta(_, y) => {
                let dy = sign * y;
                let sidebar = self.sidebar.rect();
                let in_sidebar = self.sidebar.is_open()
                    && cursor.0 >= sidebar.x
                    && cursor.0 < sidebar.right()
                    && cursor.1 >= sidebar.y
                    && cursor.1 < sidebar.bottom();
                if in_sidebar {
                    self.sidebar.scroll_wheel(dy);
                } else {
                    self.view.scroll_wheel(dy);
                }
            }
            MouseScrollDelta::PixelDelta(pos) => {
                self.view.scroll_wheel_pixels(sign * pos.y as f32);
            }
        }
        self.request_redraw();
    }
}

impl ApplicationHandler<UserEvent> for App {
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
            WindowEvent::CloseRequested => {
                // 退出前保存窗口尺寸 / 最大化状态。
                self.save_window_state();
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            // 拖放：进入时显示覆盖层，离开 / 放下后消失。
            WindowEvent::HoveredFile(path) => {
                self.drag_hover = Some(path);
                self.request_redraw();
            }
            WindowEvent::HoveredFileCancelled => {
                if self.drag_hover.take().is_some() {
                    self.request_redraw();
                }
            }
            WindowEvent::DroppedFile(path) => {
                self.drag_hover = None;
                self.open_dropped(path);
                self.request_redraw();
            }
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
                self.input.cursor = pos;
                // 中键拖动中：同步滚动。
                if self.drag_y.is_some() {
                    let cursor = self.cursor_dip();
                    if let Some(last) = self.drag_y {
                        let dy = cursor.1 - last;
                        self.drag_y = Some(cursor.1);
                        if dy != 0.0 {
                            self.view.drag_scroll(dy);
                        }
                    }
                }
                // 左键拖动中：更新文本选区。
                if self.input.down {
                    self.drag_selection();
                }
                if let Some(shell) = self.shell.as_mut() {
                    shell.cursor_moved(pos);
                }
                // 内容区滚动条 / 侧栏都有 hover 反馈，移动即重绘。
                self.request_redraw();
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(shell) = self.shell.as_mut() {
                    shell.cursor_left();
                }
                self.request_redraw();
            }
            WindowEvent::MouseWheel { delta, .. } => self.on_wheel(delta),
            WindowEvent::MouseInput { state, button, .. } => {
                self.on_mouse(state, button, event_loop);
            }
            WindowEvent::Touch(touch) => self.on_touch(touch, event_loop),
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
            // 输入法上屏：搜索框内插入已提交的文本（中文输入依赖这里）。
            WindowEvent::Ime(winit::event::Ime::Commit(text)) => {
                if self.commandbar.search_focused() {
                    self.commandbar.search_insert(&text);
                    self.request_redraw();
                }
            }
            // 系统主题变化：只在「跟随系统」时实时换肤。
            WindowEvent::ThemeChanged(theme) => {
                self.system_dark = theme == SystemTheme::Dark;
                if self.settings.color_mode == ColorMode::System {
                    self.apply_settings(SettingsChange::ColorMode);
                }
            }
            // 最大化 / 还原后按钮图标需要切换。
            WindowEvent::Occluded(false) => self.request_redraw(),
            _ => {}
        }
    }

    /// 第一实例收到第二实例的转发请求（由管道监听线程唤醒）。
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Open(request) => self.on_forward_request(request),
        }
    }

    /// 事件循环退出（Esc / Ctrl+W / Alt+F4 等所有路径都会经过这里）。
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.save_window_state();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // --stats 测量模式连续重绘（Fifo 呈现被垂直同步限速，不是忙等）。
        if self.cli.stats {
            self.request_redraw();
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        // 有任务在飞时按需唤醒，其余时间完全休眠。
        let Some(tick) = self.next_tick else {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        };
        let now = Instant::now();
        if tick > now {
            event_loop.set_control_flow(ControlFlow::WaitUntil(tick));
            return;
        }
        self.next_tick = None;
        self.request_redraw();
        event_loop.set_control_flow(ControlFlow::Wait);
    }
}

/// 绘制文本层叠加：全部命中（半透明黄）→ 当前命中（强调色描边）→ 选区（最上层）。
fn draw_text_layers(
    ui: &mut UiContext,
    view: &DocumentView,
    search: &Search,
    selection: &Selection,
    texts: &TextLayer,
) {
    let viewport = view.viewport();
    let current = search.current_index();
    for (index, hit) in search.hits().iter().enumerate() {
        if Some(index) == current {
            continue;
        }
        draw_hit_rects(
            ui,
            view,
            hit.page,
            &hit.rects,
            viewport,
            Color::from_argb(HIT_COLOR),
            None,
        );
    }
    if let Some(hit) = search.current_hit() {
        draw_hit_rects(
            ui,
            view,
            hit.page,
            &hit.rects,
            viewport,
            Color::from_argb(HIT_CURRENT_COLOR),
            Some(ui.theme.accent),
        );
    }
    let color = ui.theme.accent.with_alpha(SELECTION_ALPHA);
    for (page, rect) in selection.rects(texts) {
        let rect = intersect(view.page_point_rect(page, rect), viewport);
        if rect.w > 0.5 && rect.h > 0.5 {
            ui.renderer.draw_overlay_rect(ui.rect(rect), 0.0, color);
        }
    }
}

/// 绘制一页命中矩形：先与页面矩形、可视区求交，保证不越界（滚动 / 缩放都跟随）。
fn draw_hit_rects(
    ui: &mut UiContext,
    view: &DocumentView,
    page: usize,
    rects: &[pdfcore::RectPt],
    viewport: Rect,
    color: Color,
    border: Option<Color>,
) {
    let page_rect = view.page_rect(page);
    for rect in rects {
        let rect = intersect(view.page_point_rect(page, *rect), page_rect);
        let rect = intersect(rect, viewport);
        if rect.w <= 0.5 || rect.h <= 0.5 {
            continue;
        }
        match border {
            Some(border) => ui.renderer.draw_overlay_rect_with_border(
                ui.rect(rect),
                0.0,
                color,
                ui.px(1.5),
                border,
            ),
            None => ui.renderer.draw_overlay_rect(ui.rect(rect), 0.0, color),
        }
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

/// 把引擎错误转换成面向用户的中文提示（不暴露内部类型名）。
fn friendly_pdf_error(err: &pdfcore::PdfError) -> String {
    use pdfcore::PdfError;
    match err {
        PdfError::PdfiumUnavailable(_) => {
            "缺少 PDF 渲染组件（pdfium.dll），请重新安装应用".to_owned()
        }
        PdfError::OpenFailed(detail) => {
            if detail.contains("FormatError") || detail.contains("FileError") {
                "文件格式无效或已损坏，无法打开".to_owned()
            } else {
                format!("无法打开文档：{detail}")
            }
        }
        PdfError::Encrypted => "该文档已加密，当前版本暂不支持打开".to_owned(),
        PdfError::PageOutOfRange(index) => format!("页面索引越界：{index}"),
        PdfError::RenderFailed(detail) => format!("页面渲染失败：{detail}"),
    }
}

/// 空状态：图标 + 说明 + 「打开 PDF」按钮（含错误提示条）。
fn draw_empty(
    ui: &mut UiContext,
    rect: Rect,
    error: &Option<String>,
    open_button: &mut Button,
) -> bool {
    let theme = ui.theme;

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
    let clicked = open_button.show(ui, button).clicked;
    draw_shortcut_hints(ui, rect, button.bottom() + 28.0);
    clicked
}

/// 空状态页的快捷键提示：两列、12px 次要文字。
fn draw_shortcut_hints(ui: &mut UiContext, rect: Rect, top: f32) {
    /// (按键，说明)
    const HINTS: [(&str, &str); 4] = [
        ("Ctrl+O", "打开文件"),
        ("Ctrl+F", "搜索"),
        ("Ctrl+0", "适应宽度"),
        ("PageUp / PageDown", "翻页"),
    ];
    const ROW_H: f32 = 24.0;
    const COL_GAP: f32 = 40.0;

    let theme = ui.theme;
    let font = theme.fonts.caption;
    // 每列宽度取该列两个条目的最大宽度，两列整体水平居中。
    let cells: Vec<String> = HINTS
        .iter()
        .map(|(key, desc)| format!("{key}    {desc}"))
        .collect();
    let col_w: Vec<f32> = (0..2)
        .map(|col| {
            (0..2)
                .map(|row| estimate_text_width(&cells[col * 2 + row], font))
                .fold(0.0_f32, f32::max)
        })
        .collect();
    let total = col_w[0] + COL_GAP + col_w[1];
    if total > rect.w - CONTENT_MARGIN * 2.0 {
        return;
    }
    let left = rect.x + (rect.w - total) * 0.5;
    for (index, text) in cells.iter().enumerate() {
        let (col, row) = (index / 2, index % 2);
        let x = if col == 0 {
            left
        } else {
            left + col_w[0] + COL_GAP
        };
        ui.renderer.draw_text(
            text,
            ui.rect(Rect::new(x, top + row as f32 * ROW_H, col_w[col], ROW_H)),
            ui.px(font),
            400,
            theme.text_secondary,
            Align::Left,
            true,
        );
    }
}

/// 拖放覆盖层：内容区中央的半透明强调色描边卡片 + 提示文字。
fn draw_drop_overlay(ui: &mut UiContext, rect: Rect, path: &Path) {
    let theme = ui.theme;
    let inset = 16.0;
    let area = Rect::new(
        rect.x + inset,
        rect.y + inset,
        (rect.w - inset * 2.0).max(0.0),
        (rect.h - inset * 2.0).max(0.0),
    );
    if area.w <= 8.0 || area.h <= 8.0 {
        return;
    }
    let px = ui.rect(area);
    let radius = ui.px(theme.radii.medium);
    // 近白半透明卡片盖住下层内容（页面 / 空状态），描边用半透明强调色。
    ui.renderer.draw_overlay_rect_with_border(
        px,
        radius,
        Color::from_argb(0xE6FF_FFFF),
        ui.px(1.5),
        theme.accent.with_alpha(0xA0),
    );

    let center_y = area.y + area.h * 0.5;
    let icon_size = 40.0;
    ui.renderer.draw_icon(
        '\u{E896}',
        ui.rect(Rect::new(
            area.x + (area.w - icon_size) * 0.5,
            center_y - icon_size - 12.0,
            icon_size,
            icon_size,
        )),
        ui.px(icon_size),
        theme.accent,
    );
    ui.renderer.draw_text(
        "松开以打开 PDF",
        ui.rect(Rect::new(
            area.x + 24.0,
            center_y + 4.0,
            (area.w - 48.0).max(80.0),
            28.0,
        )),
        ui.px(theme.fonts.subtitle),
        400,
        theme.text_primary,
        Align::Center,
        true,
    );
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if !name.is_empty() {
        ui.renderer.draw_text(
            name,
            ui.rect(Rect::new(
                area.x + 24.0,
                center_y + 34.0,
                (area.w - 48.0).max(80.0),
                20.0,
            )),
            ui.px(theme.fonts.caption),
            400,
            theme.text_secondary,
            Align::Center,
            true,
        );
    }
}
