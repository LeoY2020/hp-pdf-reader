//! 无边框窗口外壳：窗口创建、DWM（Mica / 圆角 / 深色）、自绘标题栏交互。
//!
//! 注意：这里的 `ApplicationHandler` 事件循环在 `app.rs` 中（它需要持有渲染器与场景状态），
//! 本模块只负责窗口相关的纯基础设施与交互判定。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalSize};
use winit::event::{ElementState, MouseButton};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Fullscreen, Window};

use crate::ui::theme::Color;

/// 标题栏高度（DIP）。
pub const TITLEBAR_HEIGHT: f32 = 32.0;
/// 标题栏按钮宽度（DIP）。
pub const CAPTION_BUTTON_WIDTH: f32 = 46.0;
/// 窗口最小尺寸（DIP）。
pub const MIN_WIDTH: f64 = 640.0;
pub const MIN_HEIGHT: f64 = 480.0;
/// 初始窗口尺寸（DIP）。
pub const DEFAULT_WIDTH: f64 = 1280.0;
pub const DEFAULT_HEIGHT: f64 = 860.0;
/// 窗口标题。
pub const TITLE: &str = "HP PDF Reader";
/// 窗口状态文件名（`%APPDATA%\HpPdfReader\window.json`）。
const STATE_FILE: &str = "window.json";
const STATE_DIR: &str = "HpPdfReader";

/// 上次退出时的窗口几何（DIP）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowState {
    pub width: f64,
    pub height: f64,
    pub maximized: bool,
}

impl WindowState {
    /// 默认状态（首次启动 / 保存值不可用时使用）。
    pub fn default_state() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            maximized: false,
        }
    }

    /// 保存值是否可用：必须是有限正数且不小于最小尺寸。
    fn is_valid(&self) -> bool {
        self.width.is_finite()
            && self.height.is_finite()
            && self.width >= MIN_WIDTH
            && self.height >= MIN_HEIGHT
    }

    /// 恢复到主显示器：尺寸超出屏幕时回退默认值，否则只做下限收紧。
    ///
    /// `screen` 为逻辑尺寸（DIP）。
    pub fn fit_to_screen(self, screen: (f64, f64)) -> Self {
        if !self.is_valid() {
            return Self {
                maximized: self.maximized,
                ..Self::default_state()
            };
        }
        let max_w = (screen.0 - 40.0).max(MIN_WIDTH);
        let max_h = (screen.1 - 40.0).max(MIN_HEIGHT);
        if self.width > max_w || self.height > max_h {
            // 换了更小的屏幕：不硬撑，回退默认尺寸。
            return Self {
                maximized: self.maximized,
                ..Self::default_state()
            };
        }
        self
    }
}

/// 序列化为一行 JSON。
pub fn format_state(state: &WindowState) -> String {
    format!(
        "{{\"width\":{:.0},\"height\":{:.0},\"maximized\":{}}}",
        state.width, state.height, state.maximized
    )
}

/// 解析 `format_state` 的输出（对多余空白、字段顺序不敏感）。
pub fn parse_state(text: &str) -> Option<WindowState> {
    let width = number_field(text, "width")?;
    let height = number_field(text, "height")?;
    let maximized = text
        .find("\"maximized\"")
        .map(|start| text[start..].contains("true"))
        .unwrap_or(false);
    let state = WindowState {
        width,
        height,
        maximized,
    };
    state.is_valid().then_some(state)
}

/// 取 `"key": number` 的数值。
fn number_field(text: &str, key: &str) -> Option<f64> {
    let key_at = text.find(&format!("\"{key}\""))? + key.len() + 2;
    let rest = &text[key_at..];
    let colon = rest.find(':')? + 1;
    let rest = rest[colon..].trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// 状态文件路径（`%APPDATA%` 不可用时返回 `None`）。
pub fn state_path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join(STATE_DIR).join(STATE_FILE))
}

/// 读取上次保存的窗口状态；文件缺失或损坏时返回 `None`。
pub fn load_state() -> Option<WindowState> {
    let path = state_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let state = parse_state(&text);
    if state.is_none() {
        log::warn!("窗口状态文件无效，改用默认尺寸：{}", path.display());
    }
    state
}

/// 保存窗口状态；失败只记录警告（例如只读的用户配置目录）。
pub fn save_state(state: &WindowState) -> Result<()> {
    let path = state_path().context("无法确定窗口状态文件位置（%APPDATA% 不可用）")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("创建目录失败：{}", dir.display()))?;
    }
    std::fs::write(&path, format_state(state))
        .with_context(|| format!("写入窗口状态失败：{}", path.display()))?;
    Ok(())
}

/// 从窗口取当前状态（逻辑尺寸 + 最大化）。
pub fn state_of(window: &Window) -> WindowState {
    let size = window.inner_size();
    let scale = window.scale_factor().max(0.5);
    WindowState {
        width: (size.width as f64 / scale).max(MIN_WIDTH),
        height: (size.height as f64 / scale).max(MIN_HEIGHT),
        maximized: window.is_maximized(),
    }
}

/// 恢复并前置窗口（第二实例转发请求后调用）。
///
/// 前台锁（`SetForegroundWindow` 的规则）可能拒绝本进程夺焦，此时只保证窗口恢复显示，
/// 由系统任务栏闪烁提示用户——不做 `AttachThreadInput` 之类的强制抢焦点。
#[cfg(windows)]
pub fn restore_and_foreground(window: &Window) {
    use std::ffi::c_void;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SetForegroundWindow, ShowWindow, SW_RESTORE};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut c_void);
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        if SetForegroundWindow(hwnd).as_bool() {
            log::info!("已前置第一实例窗口");
        } else {
            log::warn!("前置窗口被系统前台锁拒绝，已恢复显示");
        }
    }
}

#[cfg(not(windows))]
pub fn restore_and_foreground(window: &Window) {
    window.focus_window();
}

/// 系统是否处于深色模式（Windows 上对应「设置 → 个性化 → 颜色 → 选择默认应用模式」）。
///
/// winit 在 Windows 上通过注册表读取该值，取不到时按浅色处理。
pub fn system_is_dark(window: &Window) -> bool {
    matches!(window.theme(), Some(winit::window::Theme::Dark))
}

/// 标题栏命中区域。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TitlebarHit {
    #[default]
    None,
    /// 空白区域：可拖动窗口
    Drag,
    Minimize,
    Maximize,
    Close,
}

/// 标题栏布局（物理像素）。
#[derive(Clone, Copy, Debug)]
pub struct TitlebarLayout {
    pub height: f32,
    /// (x, y, w, h)
    pub close: (f32, f32, f32, f32),
    pub maximize: (f32, f32, f32, f32),
    pub minimize: (f32, f32, f32, f32),
}

impl TitlebarLayout {
    pub fn new(window_width: f32, height_dip: f32, scale: f32) -> Self {
        let button_width = CAPTION_BUTTON_WIDTH * scale;
        let height = height_dip * scale;
        let close = (window_width - button_width, 0.0, button_width, height);
        let maximize = (window_width - button_width * 2.0, 0.0, button_width, height);
        let minimize = (window_width - button_width * 3.0, 0.0, button_width, height);
        Self {
            height,
            close,
            maximize,
            minimize,
        }
    }

    /// 某个命中区域对应的矩形（`None` / `Drag` 无独立矩形）。
    pub fn rect_of(&self, hit: TitlebarHit) -> Option<(f32, f32, f32, f32)> {
        match hit {
            TitlebarHit::Close => Some(self.close),
            TitlebarHit::Maximize => Some(self.maximize),
            TitlebarHit::Minimize => Some(self.minimize),
            _ => None,
        }
    }
}

/// 标题栏命中测试（纯函数，便于单测）。
///
/// - `pos`：光标位置（物理像素，客户区坐标）
/// - `window_width`：客户区宽度（物理像素）
/// - `h`：标题栏高度（DIP）
/// - `scale`：DPI 缩放（按钮宽 = 46*scale，高 = h*scale）
pub fn titlebar_hit(pos: (f32, f32), window_width: f32, h: f32, scale: f32) -> TitlebarHit {
    let layout = TitlebarLayout::new(window_width, h, scale);
    if pos.1 < 0.0 || pos.1 >= layout.height {
        return TitlebarHit::None;
    }
    for hit in [
        TitlebarHit::Close,
        TitlebarHit::Maximize,
        TitlebarHit::Minimize,
    ] {
        if let Some((x, y, w, h)) = layout.rect_of(hit) {
            if pos.0 >= x && pos.0 < x + w && pos.1 >= y && pos.1 < y + h {
                return hit;
            }
        }
    }
    TitlebarHit::Drag
}

/// 标题栏交互状态（供渲染使用）。
#[derive(Clone, Copy, Debug, Default)]
pub struct TitlebarState {
    pub hover: TitlebarHit,
    pub pressed: TitlebarHit,
}

/// 由标题栏交互产生的窗口命令。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitlebarCommand {
    /// 开始拖动窗口
    Drag,
    Minimize,
    Maximize,
    Close,
}

/// DWM 效果状态。
#[derive(Clone, Copy, Debug)]
pub struct DwmState {
    /// Mica 背景是否设置成功（Win11 22H2+）
    pub mica: bool,
    /// 深色沉浸模式是否设置成功
    pub dark: bool,
    /// 圆角窗口是否设置成功
    pub rounded: bool,
    /// 系统强调色
    pub accent: Color,
}

impl Default for DwmState {
    fn default() -> Self {
        Self {
            mica: false,
            dark: false,
            rounded: false,
            accent: Color::from_argb(0xFF00_67C0),
        }
    }
}

/// 窗口壳：持有窗口与所有窗口相关状态。
pub struct WindowShell {
    pub window: std::sync::Arc<Window>,
    pub dwm: DwmState,
    pub titlebar: TitlebarState,
    pub size: PhysicalSize<u32>,
    pub scale: f32,
    pub maximized: bool,
    /// 全屏（F11）：隐藏标题栏，命令栏保留。
    pub fullscreen: bool,
    last_cursor: (f32, f32),
    last_press: Option<(Instant, (f32, f32), bool)>,
}

impl WindowShell {
    pub fn create(event_loop: &ActiveEventLoop) -> Result<Self> {
        // 恢复上次的窗口尺寸（超出屏幕则回退默认值），然后居中到主显示器。
        let monitor = event_loop.primary_monitor();
        let screen = monitor
            .as_ref()
            .map(|monitor| {
                let scale = monitor.scale_factor();
                let size = monitor.size();
                (size.width as f64 / scale, size.height as f64 / scale)
            })
            .unwrap_or((DEFAULT_WIDTH, DEFAULT_HEIGHT));
        let saved = load_state().unwrap_or_else(WindowState::default_state);
        let state = saved.fit_to_screen(screen);
        log::info!(
            "窗口尺寸：{:.0}×{:.0}（保存值 {:.0}×{:.0}，最大化 {}）",
            state.width,
            state.height,
            saved.width,
            saved.height,
            state.maximized
        );

        let mut attributes = Window::default_attributes()
            .with_title(TITLE)
            .with_decorations(false)
            .with_transparent(false)
            .with_inner_size(LogicalSize::new(state.width, state.height))
            .with_min_inner_size(LogicalSize::new(MIN_WIDTH, MIN_HEIGHT));
        let x = (screen.0 - state.width) * 0.5;
        let y = (screen.1 - state.height) * 0.5;
        attributes = attributes.with_position(LogicalPosition::new(x.max(0.0), y.max(0.0)));

        let window = event_loop
            .create_window(attributes)
            .context("创建 winit 窗口失败")?;
        window.set_ime_allowed(true);
        if state.maximized {
            window.set_maximized(true);
        }

        let dwm = apply_dwm(&window);
        log::info!(
            "DWM: mica={} dark={} rounded={} accent=#{:02X}{:02X}{:02X}",
            dwm.mica,
            dwm.dark,
            dwm.rounded,
            dwm.accent.r,
            dwm.accent.g,
            dwm.accent.b
        );

        let size = window.inner_size();
        let scale = window.scale_factor() as f32;
        let maximized = window.is_maximized();
        Ok(Self {
            window: std::sync::Arc::new(window),
            dwm,
            titlebar: TitlebarState::default(),
            size,
            scale,
            maximized,
            fullscreen: false,
            last_cursor: (-1.0, -1.0),
            last_press: None,
        })
    }

    /// 切换深色沉浸模式（标题栏系统菜单、投影等跟随主题）。
    ///
    /// 窗口创建时先应用一次；之后跟随「颜色模式」设置或系统主题变化再次调用。
    pub fn set_dark(&mut self, dark: bool) {
        self.dwm.dark = apply_dark_mode(&self.window, dark).unwrap_or(false);
        log::info!("深色沉浸模式：{}", self.dwm.dark);
    }

    /// 标题栏高度（DIP）：全屏时为 0，相当于隐藏标题栏。
    pub fn titlebar_height(&self) -> f32 {
        if self.fullscreen {
            0.0
        } else {
            TITLEBAR_HEIGHT
        }
    }

    /// 切换全屏（F11）。
    pub fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        let mode = self.fullscreen.then_some(Fullscreen::Borderless(None));
        self.window.set_fullscreen(mode);
        // 进入 / 退出全屏后客户区尺寸变化，同步一次窗口状态。
        self.size = self.window.inner_size();
        self.maximized = self.window.is_maximized();
        log::info!("全屏：{}", self.fullscreen);
    }

    pub fn layout(&self) -> TitlebarLayout {
        TitlebarLayout::new(self.size.width as f32, self.titlebar_height(), self.scale)
    }

    /// 光标位置的命中区域。
    pub fn hit(&self, pos: (f32, f32)) -> TitlebarHit {
        titlebar_hit(
            pos,
            self.size.width as f32,
            self.titlebar_height(),
            self.scale,
        )
    }

    /// 光标移动：更新 hover 状态，返回是否需要重绘。
    pub fn cursor_moved(&mut self, pos: (f32, f32)) -> bool {
        self.last_cursor = pos;
        let hover = self.hit(pos);
        if hover != self.titlebar.hover {
            self.titlebar.hover = hover;
            return true;
        }
        false
    }

    /// 光标离开窗口。
    pub fn cursor_left(&mut self) -> bool {
        let changed =
            self.titlebar.hover != TitlebarHit::None || self.titlebar.pressed != TitlebarHit::None;
        self.titlebar.hover = TitlebarHit::None;
        self.titlebar.pressed = TitlebarHit::None;
        changed
    }

    /// 鼠标按键：返回需要执行的窗口命令。
    pub fn mouse_input(
        &mut self,
        state: ElementState,
        button: MouseButton,
    ) -> Option<TitlebarCommand> {
        if button != MouseButton::Left {
            return None;
        }
        let pos = self.last_cursor;
        match state {
            ElementState::Pressed => {
                let hit = self.hit(pos);
                self.titlebar.pressed = hit;
                match hit {
                    TitlebarHit::None => None,
                    TitlebarHit::Drag => {
                        let now = Instant::now();
                        let double_click = self
                            .last_press
                            .map(|(time, last_pos, was_maximized)| {
                                now.duration_since(time) < Duration::from_millis(400)
                                    && (pos.0 - last_pos.0).abs() < 6.0 * self.scale
                                    && (pos.1 - last_pos.1).abs() < 6.0 * self.scale
                                    && was_maximized == self.maximized
                            })
                            .unwrap_or(false);
                        if double_click {
                            self.last_press = None;
                            let target = !self.maximized;
                            self.window.set_maximized(target);
                            None
                        } else {
                            self.last_press = Some((now, pos, self.maximized));
                            Some(TitlebarCommand::Drag)
                        }
                    }
                    TitlebarHit::Minimize => Some(TitlebarCommand::Minimize),
                    TitlebarHit::Maximize => {
                        self.last_press = None;
                        Some(TitlebarCommand::Maximize)
                    }
                    TitlebarHit::Close => Some(TitlebarCommand::Close),
                }
            }
            ElementState::Released => {
                self.titlebar.pressed = TitlebarHit::None;
                None
            }
        }
    }

    /// 窗口尺寸变化。
    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        self.size = size;
        self.maximized = self.window.is_maximized();
    }

    /// DPI 变化。
    pub fn scale_changed(&mut self, scale: f64) {
        self.scale = scale as f32;
        self.size = self.window.inner_size();
        self.maximized = self.window.is_maximized();
    }
}

/// 应用 DWM 属性。
///
/// Win10 上 `DWMWA_SYSTEMBACKDROP_TYPE` / `DWMWA_WINDOW_CORNER_PREFERENCE` 会失败，
/// 这里全部忽略错误，由上层回退到不透明底色。
#[cfg(windows)]
fn apply_dwm(window: &Window) -> DwmState {
    use std::ffi::c_void;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DwmExtendFrameIntoClientArea, DwmGetColorizationColor, DwmSetWindowAttribute,
        DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE,
    };
    use windows::Win32::UI::Controls::MARGINS;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let mut state = DwmState::default();
    let Ok(handle) = window.window_handle() else {
        return state;
    };
    let raw = handle.as_raw();
    let RawWindowHandle::Win32(win32) = raw else {
        return state;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut c_void);

    unsafe {
        // 深色沉浸模式（默认浅色，创建后由 `set_dark` 按设置覆盖）。
        state.dark = apply_dark_mode(window, false).unwrap_or(false);

        // 圆角窗口（Win11）。
        let corner = DWMWCP_ROUND;
        state.rounded = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const DWM_WINDOW_CORNER_PREFERENCE as *const c_void,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        )
        .is_ok();

        // Mica 背景（Win11 22H2+）：DWMSBT_MAINWINDOW = 2。
        let backdrop = DWM_SYSTEMBACKDROP_TYPE(2);
        state.mica = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop as *const DWM_SYSTEMBACKDROP_TYPE as *const c_void,
            std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
        )
        .is_ok();

        // 让客户区覆盖整窗（含隐式标题栏区域）。
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);

        // 强调色：优先使用系统着色色（Win8+ 可用，Win10 无 Mica 时作为强调色回退）。
        let mut argb: u32 = 0;
        let mut opaque = windows::core::BOOL(0);
        if DwmGetColorizationColor(&mut argb, &mut opaque).is_ok() && argb != 0 {
            state.accent = Color::from_argb(argb).opaque();
        }
    }

    state
}

#[cfg(not(windows))]
fn apply_dwm(_window: &Window) -> DwmState {
    DwmState::default()
}

/// 设置 / 取消深色沉浸模式；返回是否设置成功（`None` 表示拿不到窗口句柄）。
#[cfg(windows)]
fn apply_dark_mode(window: &Window, dark: bool) -> Option<bool> {
    use std::ffi::c_void;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = window.window_handle().ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut c_void);
    let value: i32 = if dark { 1 } else { 0 };
    Some(unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &value as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        )
        .is_ok()
    })
}

#[cfg(not(windows))]
fn apply_dark_mode(_window: &Window, _dark: bool) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_regions_are_at_top_right() {
        let scale = 1.0;
        let width = 1280.0;
        // 关闭按钮在最右
        assert_eq!(
            titlebar_hit((1270.0, 10.0), width, TITLEBAR_HEIGHT, scale),
            TitlebarHit::Close
        );
        assert_eq!(
            titlebar_hit((1280.0 - 46.0 * 1.5, 10.0), width, TITLEBAR_HEIGHT, scale),
            TitlebarHit::Maximize
        );
        assert_eq!(
            titlebar_hit((1280.0 - 46.0 * 2.5, 10.0), width, TITLEBAR_HEIGHT, scale),
            TitlebarHit::Minimize
        );
        // 下方不是标题栏
        assert_eq!(
            titlebar_hit((1270.0, 40.0), width, TITLEBAR_HEIGHT, scale),
            TitlebarHit::None
        );
        // 中间是拖动区
        assert_eq!(
            titlebar_hit((600.0, 10.0), width, TITLEBAR_HEIGHT, scale),
            TitlebarHit::Drag
        );
    }

    #[test]
    fn window_state_round_trip() {
        let state = WindowState {
            width: 1440.0,
            height: 900.0,
            maximized: true,
        };
        assert_eq!(
            format_state(&state),
            "{\"width\":1440,\"height\":900,\"maximized\":true}"
        );
        assert_eq!(parse_state(&format_state(&state)), Some(state));
        // 字段顺序无关，空白可忽略
        let shuffled = "{ \"maximized\" : false , \"height\": 800 , \"width\" : 1024 }";
        assert_eq!(
            parse_state(shuffled),
            Some(WindowState {
                width: 1024.0,
                height: 800.0,
                maximized: false,
            })
        );
    }

    #[test]
    fn invalid_window_state_is_rejected() {
        assert_eq!(parse_state(""), None);
        assert_eq!(parse_state("{\"height\":800}"), None);
        // 小于最小尺寸 / 非数字
        assert_eq!(
            parse_state("{\"width\":10,\"height\":800,\"maximized\":false}"),
            None
        );
        assert_eq!(
            parse_state("{\"width\":abc,\"height\":800,\"maximized\":false}"),
            None
        );
    }

    #[test]
    fn restore_falls_back_when_larger_than_screen() {
        let state = WindowState {
            width: 3000.0,
            height: 2000.0,
            maximized: false,
        };
        // 屏幕放不下：回退默认尺寸
        let fitted = state.fit_to_screen((1920.0, 1080.0));
        assert_eq!(fitted.width, DEFAULT_WIDTH);
        assert_eq!(fitted.height, DEFAULT_HEIGHT);
        // 放得下：原样返回
        let small = WindowState {
            width: 1000.0,
            height: 700.0,
            maximized: true,
        };
        assert_eq!(small.fit_to_screen((1920.0, 1080.0)), small);
    }
}
