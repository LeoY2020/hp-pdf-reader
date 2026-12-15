//! 最小可运行骨架：winit 事件循环 + wgpu 自绘自检界面。
//!
//! 这里的内容是**临时自检界面**，用于验证 GPU 渲染、DWM 与标题栏交互是否正常；
//! 可复用的部分（`gpu` / `win` / `ui::theme`）与演示代码保持分离，后续任务只需替换 `draw_scene`。

use std::time::Instant;

use anyhow::{anyhow, Result};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};

use crate::gpu::{Align, GpuContext, Rect, Renderer, TextureHandle};
use crate::ui::theme::{Color, Theme};
use crate::win::{self, TitlebarCommand, TitlebarHit, WindowShell};

/// 启动事件循环。
pub fn run() -> Result<()> {
    let stats = std::env::args().any(|arg| arg == "--stats");
    let event_loop = EventLoop::new().map_err(|e| anyhow!("创建事件循环失败：{e}"))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App::new(stats);
    event_loop
        .run_app(&mut app)
        .map_err(|e| anyhow!("事件循环异常退出：{e}"))?;
    Ok(())
}

/// 自检用的假页面纹理尺寸。
const DEMO_TEXTURE_SIZE: (u32, u32) = (480, 300);

struct App {
    stats: bool,
    shell: Option<WindowShell>,
    gpu: Option<GpuContext>,
    renderer: Option<Renderer>,
    theme: Theme,
    demo: Option<TextureHandle>,
    /// 帧耗时采样（毫秒）
    frame_samples: u32,
    frame_sum_ms: f32,
    last_avg_ms: Option<f32>,
}

impl App {
    fn new(stats: bool) -> Self {
        Self {
            stats,
            shell: None,
            gpu: None,
            renderer: None,
            theme: Theme::light(),
            demo: None,
            frame_samples: 0,
            frame_sum_ms: 0.0,
            last_avg_ms: None,
        }
    }

    fn init(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let shell = WindowShell::create(event_loop)?;
        let gpu = GpuContext::new(shell.window.clone(), event_loop.owned_display_handle())?;
        let mut renderer = Renderer::new(&gpu)?;

        // 用系统强调色覆盖默认主题色（Win10/11 都可用）。
        self.theme = Theme::light().with_accent(shell.dwm.accent);

        let pixels = demo_texture(DEMO_TEXTURE_SIZE.0, DEMO_TEXTURE_SIZE.1);
        self.demo = renderer.upload_bgra(&gpu, DEMO_TEXTURE_SIZE.0, DEMO_TEXTURE_SIZE.1, &pixels);
        // 页纹理缓存预算（临时自检给一个够用的值）。
        renderer.textures_mut().set_budget_bytes(128 * 1024 * 1024);

        println!(
            "HP PDF Reader 自检启动：{}×{} @ {:.2}x，GPU = {} ({:?})",
            shell.size.width,
            shell.size.height,
            shell.scale,
            gpu.adapter_info.name,
            gpu.adapter_info.backend
        );

        self.shell = Some(shell);
        self.gpu = Some(gpu);
        self.renderer = Some(renderer);
        Ok(())
    }

    fn redraw(&mut self) {
        let Self {
            shell,
            gpu,
            renderer,
            theme,
            demo,
            last_avg_ms,
            ..
        } = self;
        let (Some(shell), Some(gpu), Some(renderer)) =
            (shell.as_mut(), gpu.as_mut(), renderer.as_mut())
        else {
            return;
        };

        let started = Instant::now();
        renderer.begin_frame(gpu, shell.scale, theme.background);
        draw_scene(renderer, theme, shell, *demo, *last_avg_ms);
        renderer.prepare(gpu);
        if let Err(err) = renderer.present(gpu, &shell.window) {
            log::error!("提交帧失败：{err:#}");
        }

        // 每 60 帧打印一次滚动平均（--stats）。
        if self.stats {
            let ms = started.elapsed().as_secs_f32() * 1000.0;
            self.frame_samples += 1;
            self.frame_sum_ms += ms;
            if self.frame_samples >= 60 {
                let avg = self.frame_sum_ms / self.frame_samples as f32;
                self.last_avg_ms = Some(avg);
                self.frame_samples = 0;
                self.frame_sum_ms = 0.0;
                let cache = renderer.textures();
                let cache_note = if cache.is_empty() {
                    "纹理缓存：空".to_owned()
                } else {
                    format!(
                        "纹理缓存：{} 张 / {} KiB（预算 {} MiB）",
                        cache.len(),
                        cache.used_bytes() / 1024,
                        cache.budget_bytes() / (1024 * 1024)
                    )
                };
                println!(
                    "frame: {avg:.2} ms（约 {:.0} fps） | {cache_note}",
                    1000.0 / avg.max(0.01)
                );
            }
        }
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
        if let Some(shell) = &self.shell {
            shell.window.request_redraw();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        let Some(shell) = self.shell.as_mut() else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(size) => {
                shell.resize(size);
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                }
                shell.window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                shell.scale_changed(scale_factor);
                let size = shell.window.inner_size();
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                }
                shell.window.request_redraw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                if shell.cursor_moved((position.x as f32, position.y as f32)) {
                    shell.window.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if shell.cursor_left() {
                    shell.window.request_redraw();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                match shell.mouse_input(state, button) {
                    Some(TitlebarCommand::Drag) => {
                        if let Err(err) = shell.window.drag_window() {
                            log::warn!("拖动窗口失败：{err}");
                        }
                    }
                    Some(TitlebarCommand::Minimize) => shell.window.set_minimized(true),
                    Some(TitlebarCommand::Maximize) => {
                        let target = !shell.window.is_maximized();
                        shell.window.set_maximized(target);
                    }
                    Some(TitlebarCommand::Close) => event_loop.exit(),
                    None => {}
                }
                shell.window.request_redraw();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed
                    && matches!(event.logical_key, Key::Named(NamedKey::Escape))
                {
                    event_loop.exit();
                }
            }
            // 最大化 / 还原后按钮图标需要切换。
            WindowEvent::Occluded(false) => shell.window.request_redraw(),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        // 仅 --stats 测量模式连续重绘（Fifo 呈现被垂直同步限速，不是忙等）。
        if self.stats {
            if let Some(shell) = &self.shell {
                shell.window.request_redraw();
            }
        }
    }
}

/// 自检界面（临时）。
fn draw_scene(
    renderer: &mut Renderer,
    theme: &Theme,
    shell: &WindowShell,
    demo: Option<TextureHandle>,
    stats_ms: Option<f32>,
) {
    let scale = shell.scale;
    let dip = |v: f32| v * scale;
    let window_w = shell.size.width as f32;
    let window_h = shell.size.height as f32;

    draw_caption_buttons(renderer, theme, shell, dip);

    // 顶部命令栏。
    let bar = Rect::new(
        dip(theme.space.sm),
        dip(win::TITLEBAR_HEIGHT + theme.space.sm),
        (window_w - dip(theme.space.sm * 2.0)).max(dip(120.0)),
        dip(40.0),
    );
    renderer.draw_shadow(
        bar,
        dip(theme.radii.medium),
        dip(12.0),
        0.0,
        (0.0, dip(2.0)),
        theme.shadow,
    );
    renderer.draw_rect_with_border(
        bar,
        dip(theme.radii.medium),
        theme.layer,
        dip(1.0),
        theme.stroke,
    );

    // 三个图标按钮。
    let icons = ['\u{E8E5}', '\u{E71E}', '\u{E713}']; // 打开 / 缩放 / 设置
    let button_px = dip(32.0);
    for (index, glyph) in icons.iter().enumerate() {
        let rect = Rect::new(
            bar.x + dip(theme.space.xs) + index as f32 * (button_px + dip(theme.space.xs)),
            bar.y + (bar.h - button_px) * 0.5,
            button_px,
            button_px,
        );
        renderer.draw_rect(rect, dip(theme.radii.small), theme.control_hover);
        renderer.draw_icon(*glyph, rect, dip(14.0), theme.text_primary);
    }

    // 命令栏标题文字。
    let title_x =
        bar.x + dip(theme.space.xs) + 3.0 * (button_px + dip(theme.space.xs)) + dip(theme.space.sm);
    let title_rect = Rect::new(
        title_x,
        bar.y,
        (bar.right() - dip(theme.space.lg) - title_x).max(dip(60.0)),
        bar.h,
    );
    renderer.draw_text(
        "HP PDF 阅读器",
        title_rect,
        dip(theme.fonts.subtitle),
        600,
        theme.text_primary,
        Align::Left,
        true,
    );

    // 居中的「纸张」面板。
    let content_top = bar.bottom() + dip(theme.space.sm);
    let content_bottom = (window_h - dip(theme.space.lg + 24.0)).max(content_top + dip(120.0));
    let paper_w = (window_w * 0.62).min(dip(720.0)).max(dip(240.0));
    let paper = Rect::new(
        (window_w - paper_w) * 0.5,
        content_top,
        paper_w,
        (content_bottom - content_top).max(dip(120.0)),
    );
    // 纸张：两层阴影（贴近的接触阴影 + 柔和外扩），验证阴影管线的多实例绘制。
    renderer.draw_shadow(
        paper,
        dip(theme.radii.medium),
        dip(8.0),
        0.0,
        (0.0, dip(2.0)),
        theme.shadow.with_alpha(0x14),
    );
    renderer.draw_shadow(
        paper,
        dip(theme.radii.medium),
        dip(28.0),
        0.0,
        (0.0, dip(10.0)),
        theme.shadow.with_alpha(0x1F),
    );
    renderer.draw_rect_with_border(
        paper,
        dip(theme.radii.medium),
        Color::WHITE,
        dip(1.0),
        theme.stroke,
    );

    // 纸张内部：图片 + 说明文字。
    let inner = paper.inset(dip(24.0));
    if let Some(handle) = demo {
        let dims = renderer
            .textures()
            .get(handle)
            .map(|entry| (entry.width, entry.height));
        if let Some((tex_w, tex_h)) = dims {
            let aspect = tex_w as f32 / tex_h.max(1) as f32;
            let mut w = inner.w;
            let mut h = w / aspect;
            if h > inner.h * 0.72 {
                h = inner.h * 0.72;
                w = h * aspect;
            }
            let image = Rect::new(inner.x + (inner.w - w) * 0.5, inner.y, w, h);
            renderer.draw_image(
                handle,
                image,
                [0.0, 0.0, 1.0, 1.0],
                1.0,
                dip(theme.radii.small),
            );

            let caption = Rect::new(
                inner.x,
                image.bottom() + dip(theme.space.md),
                inner.w,
                dip(24.0),
            );
            renderer.draw_text(
                "渲染自检：圆角矩形 · 阴影 · 纹理 · 文字",
                caption,
                dip(theme.fonts.body),
                400,
                theme.text_secondary,
                Align::Center,
                true,
            );
        }
    }

    // 左下角示例文字。
    let sample = Rect::new(
        dip(theme.space.lg),
        window_h - dip(theme.space.lg + 20.0),
        (window_w - dip(theme.space.lg * 2.0)).max(dip(80.0)),
        dip(20.0),
    );
    renderer.draw_text(
        "HP PDF 阅读器 · 渲染自检",
        sample,
        dip(theme.fonts.body),
        400,
        theme.text_secondary,
        Align::Left,
        true,
    );

    if let Some(ms) = stats_ms {
        // 放在标题栏右端（按钮左侧），避免与命令栏重叠。
        let buttons_left = window_w - dip(win::CAPTION_BUTTON_WIDTH * 3.0);
        let stats_rect = Rect::new(
            dip(theme.space.md),
            0.0,
            (buttons_left - dip(theme.space.lg)).max(dip(120.0)),
            dip(win::TITLEBAR_HEIGHT),
        );
        renderer.draw_text(
            &format!("{ms:.2} ms / frame"),
            stats_rect,
            dip(theme.fonts.caption),
            400,
            theme.accent,
            Align::Right,
            false,
        );
    }
}

/// 标题栏右侧的最小化 / 最大化 / 关闭按钮。
fn draw_caption_buttons(
    renderer: &mut Renderer,
    theme: &Theme,
    shell: &WindowShell,
    dip: impl Fn(f32) -> f32,
) {
    let layout = shell.layout();
    for hit in [
        TitlebarHit::Minimize,
        TitlebarHit::Maximize,
        TitlebarHit::Close,
    ] {
        let Some((x, y, w, h)) = layout.rect_of(hit) else {
            continue;
        };
        let rect = Rect::new(x, y, w, h);
        let hovered = shell.titlebar.hover == hit;
        let pressed = hovered && shell.titlebar.pressed == hit;
        let is_close = hit == TitlebarHit::Close;
        if hovered {
            let background = if pressed {
                theme.control_pressed
            } else if is_close {
                Color::from_argb(0xFFC4_2B1C)
            } else {
                theme.control_hover
            };
            renderer.draw_rect(rect, 0.0, background);
        }
        let glyph = match hit {
            TitlebarHit::Minimize => '\u{E921}',
            TitlebarHit::Maximize => {
                if shell.maximized {
                    '\u{E923}'
                } else {
                    '\u{E922}'
                }
            }
            TitlebarHit::Close => '\u{E8BB}',
            TitlebarHit::None | TitlebarHit::Drag => continue,
        };
        let color = if hovered && is_close {
            Color::WHITE
        } else {
            theme.text_primary
        };
        renderer.draw_icon(glyph, rect, dip(10.0), color);
    }
}

/// 生成一张假的 BGRA 页面图，用于验证纹理管线。
fn demo_texture(width: u32, height: u32) -> Vec<u8> {
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    for y in 0..height {
        for x in 0..width {
            let index = ((y * width + x) * 4) as usize;
            let grad_b = (x * 40 / width.max(1)) as u8;
            let grad_g = (y * 30 / height.max(1)) as u8;
            let mut b = 250u8.saturating_sub(grad_b);
            let mut g = 250u8.saturating_sub(grad_g);
            let mut r = 252u8;
            // 顶部标题条
            if y < height / 10 {
                b = 214;
                g = 196;
                r = 150;
            } else if y % 22 < 7 && x > width / 12 && x < width - width / 12 {
                // 正文行
                b = 226;
                g = 226;
                r = 230;
            }
            pixels[index] = b;
            pixels[index + 1] = g;
            pixels[index + 2] = r;
            pixels[index + 3] = 255;
        }
    }
    pixels
}
