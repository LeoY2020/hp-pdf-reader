//! 渲染器：收集一帧的绘制命令并按「阴影/面板 → 图片 → 文字」顺序提交。

use std::sync::Arc;

use anyhow::Result;
use winit::window::Window;

use super::images::{
    CompletedUpload, ImageInstance, ImageRenderer, TextureHandle, TextureStore, UploadTarget,
};
use super::shapes::{RectInstance, ShadowInstance, ShapeRenderer};
use super::text::TextSystem;
use super::{GpuContext, ScreenUniform};
use crate::ui::theme::Color;

/// 水平对齐方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    /// 预留：右对齐（后续工具栏 / 状态栏使用）。
    #[allow(dead_code)]
    Right,
}

/// 矩形（物理像素），左上角 + 宽高。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    /// 四周内缩。
    pub fn inset(&self, d: f32) -> Self {
        Self::new(
            self.x + d,
            self.y + d,
            (self.w - d * 2.0).max(0.0),
            (self.h - d * 2.0).max(0.0),
        )
    }
}

/// 一帧的绘制器。
pub struct Renderer {
    screen: ScreenUniform,
    shapes: ShapeRenderer,
    images: ImageRenderer,
    text: TextSystem,
    textures: TextureStore,
    clear: wgpu::Color,
    scale: f32,
}

impl Renderer {
    pub fn new(ctx: &GpuContext) -> Result<Self> {
        let screen = ScreenUniform::new(&ctx.device);
        let shapes = ShapeRenderer::new(&ctx.device, &screen, ctx.format);
        let textures = TextureStore::new(&ctx.device, &ctx.queue);
        let images = ImageRenderer::new(&ctx.device, &screen, &textures, ctx.format);
        let text = TextSystem::new(&ctx.device, &ctx.queue, ctx.format);
        Ok(Self {
            screen,
            shapes,
            images,
            text,
            textures,
            clear: wgpu::Color::BLACK,
            scale: 1.0,
        })
    }

    pub fn textures(&self) -> &TextureStore {
        &self.textures
    }

    pub fn textures_mut(&mut self) -> &mut TextureStore {
        &mut self.textures
    }

    /// 字体预热：见 [`TextSystem::warm_up`]。
    pub fn warm_up_text(&mut self, scale: f32) {
        self.text.warm_up(scale);
    }

    /// 提交一张 RGBA8 图片的上传（页面位图 / 缩略图）。
    ///
    /// 实际拷贝在专用上传线程完成，结果通过 [`Renderer::poll_uploads`] 取回。
    pub fn upload_rgba(
        &mut self,
        ctx: &GpuContext,
        target: UploadTarget,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) -> bool {
        self.textures
            .enqueue_upload(&ctx.device, &ctx.queue, target, width, height, rgba)
    }

    /// 收取上传完成的通知（每帧一次）。
    pub fn poll_uploads(&mut self) -> Vec<CompletedUpload> {
        self.textures.poll_uploads()
    }

    /// 丢弃所有未完成的异步上传（换文档时调用）。
    pub fn discard_uploads(&mut self, ctx: &GpuContext) {
        self.textures.discard_uploads(&ctx.device, &ctx.queue);
    }

    /// 开始新一帧：更新屏幕尺寸、清空绘制命令。
    pub fn begin_frame(&mut self, ctx: &GpuContext, scale: f32, clear: Color) {
        let (width, height) = ctx.size();
        if (scale - self.scale).abs() > f32::EPSILON {
            self.scale = scale;
            // DPI 变化后字号（物理像素）全部变化，旧排版缓存失效。
            self.text.clear_cache();
        }
        self.screen.update(&ctx.queue, width, height);
        let linear = clear.linear();
        self.clear = wgpu::Color {
            r: linear[0] as f64,
            g: linear[1] as f64,
            b: linear[2] as f64,
            a: linear[3] as f64,
        };
        self.shapes.begin();
        self.images.begin();
        self.text.begin();
    }

    /// 阴影：解析式柔和衰减，`blur` / `spread` / `offset` 均为物理像素。
    pub fn draw_shadow(
        &mut self,
        rect: Rect,
        radius: f32,
        blur: f32,
        spread: f32,
        offset: (f32, f32),
        color: Color,
    ) {
        let expand = blur + spread;
        let expanded = Rect::new(
            rect.x - expand + offset.0,
            rect.y - expand + offset.1,
            rect.w + expand * 2.0,
            rect.h + expand * 2.0,
        );
        if expanded.w <= 0.0 || expanded.h <= 0.0 {
            return;
        }
        self.shapes.push_shadow(ShadowInstance {
            rect: [expanded.x, expanded.y, expanded.w, expanded.h],
            radii: [radius; 4],
            color: color.linear(),
            params: [blur, spread, offset.0, offset.1],
        });
    }

    /// 纯色圆角矩形。
    pub fn draw_rect(&mut self, rect: Rect, radius: f32, color: Color) {
        self.draw_rect_with_border(rect, radius, color, 0.0, Color::TRANSPARENT);
    }

    /// 支持每角不同半径的圆角矩形（单一半径时用 `draw_rect` 即可）。
    #[allow(dead_code)]
    pub fn draw_rect_radii(&mut self, rect: Rect, radii: [f32; 4], color: Color) {
        if rect.w <= 0.0 || rect.h <= 0.0 || color.a == 0 {
            return;
        }
        self.shapes.push_rect(RectInstance {
            rect: [rect.x, rect.y, rect.w, rect.h],
            radii,
            color: color.linear(),
            border: [0.0; 4],
            border_color: [0.0; 4],
            shadow: [0.0; 4],
        });
    }

    /// 圆角矩形 + 描边。
    pub fn draw_rect_with_border(
        &mut self,
        rect: Rect,
        radius: f32,
        color: Color,
        border_width: f32,
        border_color: Color,
    ) {
        // 允许「只描边、不填充」的矩形（开关关闭态的轨道）。
        if rect.w <= 0.0
            || rect.h <= 0.0
            || (color.a == 0 && (border_width <= 0.0 || border_color.a == 0))
        {
            return;
        }
        self.shapes.push_rect(RectInstance {
            rect: [rect.x, rect.y, rect.w, rect.h],
            radii: [radius; 4],
            color: color.linear(),
            border: [border_width, 0.0, 0.0, 0.0],
            border_color: border_color.linear(),
            shadow: [0.0; 4],
        });
    }

    /// 叠加层矩形：绘制在页面位图之上、所有文字之下（文本选区 / 搜索高亮）。
    pub fn draw_overlay_rect(&mut self, rect: Rect, radius: f32, color: Color) {
        self.draw_overlay_rect_with_border(rect, radius, color, 0.0, Color::TRANSPARENT);
    }

    /// 叠加层阴影：与叠加层矩形同批次（页面位图之上），用于悬浮提示的轻微投影。
    pub fn draw_overlay_shadow(
        &mut self,
        rect: Rect,
        radius: f32,
        blur: f32,
        spread: f32,
        offset: (f32, f32),
        color: Color,
    ) {
        let expand = blur + spread;
        let expanded = Rect::new(
            rect.x - expand + offset.0,
            rect.y - expand + offset.1,
            rect.w + expand * 2.0,
            rect.h + expand * 2.0,
        );
        if expanded.w <= 0.0 || expanded.h <= 0.0 {
            return;
        }
        self.shapes.push_overlay_shadow(ShadowInstance {
            rect: [expanded.x, expanded.y, expanded.w, expanded.h],
            radii: [radius; 4],
            color: color.linear(),
            params: [blur, spread, offset.0, offset.1],
        });
    }

    /// 叠加层矩形 + 描边（当前搜索命中使用强调色描边）。
    pub fn draw_overlay_rect_with_border(
        &mut self,
        rect: Rect,
        radius: f32,
        color: Color,
        border_width: f32,
        border_color: Color,
    ) {
        // 允许「只描边、不填充」的矩形。
        if rect.w <= 0.0
            || rect.h <= 0.0
            || (color.a == 0 && (border_width <= 0.0 || border_color.a == 0))
        {
            return;
        }
        self.shapes.push_overlay(RectInstance {
            rect: [rect.x, rect.y, rect.w, rect.h],
            radii: [radius; 4],
            color: color.linear(),
            border: [border_width, 0.0, 0.0, 0.0],
            border_color: border_color.linear(),
            shadow: [0.0; 4],
        });
    }

    /// 纹理四边形，`uv` 为 (u0, v0, u1, v1)。
    #[allow(clippy::too_many_arguments)]
    pub fn draw_image(
        &mut self,
        handle: TextureHandle,
        rect: Rect,
        uv: [f32; 4],
        opacity: f32,
        radius: f32,
    ) {
        if rect.w <= 0.0 || rect.h <= 0.0 || opacity <= 0.0 {
            return;
        }
        // 标记为最近使用，参与纹理仓库的 LRU 淘汰。
        self.textures.touch(handle);
        self.images.push(
            handle,
            ImageInstance {
                rect: [rect.x, rect.y, rect.w, rect.h],
                uv,
                tint: [1.0, 1.0, 1.0, opacity.clamp(0.0, 1.0)],
                radii: [radius; 4],
            },
        );
    }

    /// 绘制文字，`rect` / `px` 均为物理像素。
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        text: &str,
        rect: Rect,
        px: f32,
        weight: u16,
        color: Color,
        align: Align,
        ellipsis: bool,
    ) {
        self.text
            .draw_text(text, rect, px, weight, color.to_glyphon(), align, ellipsis);
    }

    /// 绘制图标字形。
    pub fn draw_icon(&mut self, glyph: char, rect: Rect, px: f32, color: Color) {
        self.text.draw_icon(glyph, rect, px, color.to_glyphon());
    }

    /// 上传实例数据与文字图集；必须在 `present` 之前调用。
    pub fn prepare(&mut self, ctx: &GpuContext) {
        self.shapes.prepare(&ctx.device, &ctx.queue);
        self.images.prepare(&ctx.device, &ctx.queue, &self.textures);
        let (width, height) = ctx.size();
        if let Err(err) = self.text.prepare(&ctx.device, &ctx.queue, (width, height)) {
            log::warn!("文字准备失败: {err}");
        }
    }

    /// 获取表面纹理、编码并提交。
    pub fn present(&mut self, ctx: &mut GpuContext, window: &Arc<Window>) -> Result<()> {
        let frame = match ctx.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                // 仍然可以显示这一帧，但需要重新配置。
                log::debug!("表面状态不理想，重新配置");
                ctx.surface.configure(&ctx.device, &ctx.config);
                frame
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                ctx.surface.configure(&ctx.device, &ctx.config);
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                ctx.recreate_surface(window.clone())?;
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(anyhow::anyhow!("获取表面纹理时发生校验错误"));
            }
        };

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ui pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(self.clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.shapes.render(&mut pass, &self.screen);
            self.images.render(&mut pass, &self.screen, &self.textures);
            // 叠加层：选区 / 搜索高亮必须压在页面位图之上、文字之下。
            self.shapes.render_overlay(&mut pass, &self.screen);
            self.text.render(&mut pass);
        }

        ctx.queue.submit(Some(encoder.finish()));
        ctx.queue.present(frame);
        Ok(())
    }
}
