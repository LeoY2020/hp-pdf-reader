//! 无边框窗口外壳：窗口创建、DWM（Mica / 圆角 / 深色）、自绘标题栏交互。
//!
//! 注意：这里的 `ApplicationHandler` 事件循环在 `app.rs` 中（它需要持有渲染器与场景状态），
//! 本模块只负责窗口相关的纯基础设施与交互判定。

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalSize};
use winit::event::{ElementState, MouseButton};
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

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
    last_cursor: (f32, f32),
    last_press: Option<(Instant, (f32, f32), bool)>,
}

impl WindowShell {
    pub fn create(event_loop: &ActiveEventLoop) -> Result<Self> {
        let mut attributes = Window::default_attributes()
            .with_title(TITLE)
            .with_decorations(false)
            .with_transparent(false)
            .with_inner_size(LogicalSize::new(DEFAULT_WIDTH, DEFAULT_HEIGHT))
            .with_min_inner_size(LogicalSize::new(MIN_WIDTH, MIN_HEIGHT));

        // 居中到主显示器。
        if let Some(monitor) = event_loop.primary_monitor() {
            let scale = monitor.scale_factor();
            let size = monitor.size();
            let x = (size.width as f64 / scale - DEFAULT_WIDTH) * 0.5;
            let y = (size.height as f64 / scale - DEFAULT_HEIGHT) * 0.5;
            attributes = attributes.with_position(LogicalPosition::new(x.max(0.0), y.max(0.0)));
        }

        let window = event_loop
            .create_window(attributes)
            .context("创建 winit 窗口失败")?;
        window.set_ime_allowed(true);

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
            last_cursor: (-1.0, -1.0),
            last_press: None,
        })
    }

    pub fn layout(&self) -> TitlebarLayout {
        TitlebarLayout::new(self.size.width as f32, TITLEBAR_HEIGHT, self.scale)
    }

    /// 光标位置的命中区域。
    pub fn hit(&self, pos: (f32, f32)) -> TitlebarHit {
        titlebar_hit(pos, self.size.width as f32, TITLEBAR_HEIGHT, self.scale)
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
        DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND, DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE,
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
        // 深色沉浸模式（浅色 UI 传 0）。Win10 1809+ 支持。
        let dark: i32 = 0;
        state.dark = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        )
        .is_ok();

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
}
