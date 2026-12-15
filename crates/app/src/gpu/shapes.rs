//! 圆角矩形与柔和阴影绘制。
//!
//! 两个实例化管线：
//! - `rect`：圆角矩形，片元用 SDF 做抗锯齿，支持每角不同半径与描边；
//! - `shadow`：解析式柔和衰减阴影（不是高斯模糊），支持 blur / offset / spread。
//!
//! 同一帧内所有矩形只需 1 次 draw call，阴影同样 1 次。

use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;

use super::{InstanceBuffer, ScreenUniform};

/// 圆角矩形实例。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct RectInstance {
    /// x, y, w, h（物理像素）
    pub rect: [f32; 4],
    /// 左上、右上、右下、左下 半径
    pub radii: [f32; 4],
    /// 填充色（线性空间 RGBA）
    pub color: [f32; 4],
    /// x = 描边宽度（像素）
    pub border: [f32; 4],
    /// 描边色（线性空间 RGBA）
    pub border_color: [f32; 4],
    /// 预留：x = 边缘额外柔化（0 表示仅 1px 抗锯齿）
    pub shadow: [f32; 4],
}

/// 阴影实例。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct ShadowInstance {
    /// 已按 blur/spread/offset 扩展后的矩形（物理像素）
    pub rect: [f32; 4],
    pub radii: [f32; 4],
    /// 阴影色（线性空间 RGBA）
    pub color: [f32; 4],
    /// x = blur（柔和半径），y = spread，z = offset_x，w = offset_y
    pub params: [f32; 4],
}

const RECT_ATTRS: [wgpu::VertexAttribute; 6] = wgpu::vertex_attr_array![
    1 => Float32x4, // rect
    2 => Float32x4, // radii
    3 => Float32x4, // color
    4 => Float32x4, // border
    5 => Float32x4, // border_color
    6 => Float32x4, // shadow
];

const SHADOW_ATTRS: [wgpu::VertexAttribute; 4] = wgpu::vertex_attr_array![
    1 => Float32x4, // rect
    2 => Float32x4, // radii
    3 => Float32x4, // color
    4 => Float32x4, // params
];

const QUAD_ATTRS: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x2];

const RECT_WGSL: &str = r#"
struct Screen {
    size: vec2<f32>,
    _pad: vec2<f32>,
};
@group(0) @binding(0) var<uniform> screen: Screen;

struct VsIn {
    @location(0) pos: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) radii: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) border: vec4<f32>,
    @location(5) border_color: vec4<f32>,
    @location(6) shadow: vec4<f32>,
};

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) half_size: vec2<f32>,
    @location(2) radii: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) border: vec4<f32>,
    @location(5) border_color: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    let px = in.rect.xy + in.pos * in.rect.zw;
    let ndc = vec2<f32>(px.x / screen.size.x * 2.0 - 1.0, 1.0 - px.y / screen.size.y * 2.0);
    let min_half = min(in.rect.z, in.rect.w) * 0.5;
    var out: VsOut;
    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    out.local = in.pos * in.rect.zw - in.rect.zw * 0.5;
    out.half_size = in.rect.zw * 0.5;
    out.radii = min(in.radii, vec4<f32>(min_half));
    out.color = in.color;
    out.border = in.border;
    out.border_color = in.border_color;
    return out;
}

fn corner_radius(p: vec2<f32>, r: vec4<f32>) -> f32 {
    let right = select(r.x, r.y, p.x > 0.0);
    let left_bottom = select(r.w, r.z, p.x > 0.0);
    return select(right, left_bottom, p.y > 0.0);
}

// 圆角矩形有符号距离场：内部为负，边界为 0，外部为正。
fn sd_round_box(p: vec2<f32>, b: vec2<f32>, r: vec4<f32>) -> f32 {
    let rad = corner_radius(p, r);
    let q = abs(p) - b + rad;
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0))) - rad;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let d = sd_round_box(in.local, in.half_size, in.radii);
    let aa = max(fwidth(d), 0.0001);
    // 1 像素宽的 smoothstep 抗锯齿
    let outer = 1.0 - smoothstep(-aa, aa, d);
    // 无描边时内区等于整个形状；有描边时再按内缩矩形计算。
    var inner = 1.0;
    if (in.border.x > 0.0) {
        let bw = in.border.x;
        let d2 = sd_round_box(
            in.local,
            max(in.half_size - vec2<f32>(bw), vec2<f32>(0.0)),
            max(in.radii - vec4<f32>(bw), vec4<f32>(0.0)),
        );
        inner = 1.0 - smoothstep(-aa, aa, d2);
    }
    let fill_a = in.color.a * inner;
    let stroke_a = in.border_color.a * max(outer - inner, 0.0);
    let total = fill_a + stroke_a;
    if (total <= 0.0) {
        discard;
    }
    let rgb = (in.color.rgb * fill_a + in.border_color.rgb * stroke_a) / total;
    return vec4<f32>(rgb, clamp(total, 0.0, 1.0));
}
"#;

const SHADOW_WGSL: &str = r#"
struct Screen {
    size: vec2<f32>,
    _pad: vec2<f32>,
};
@group(0) @binding(0) var<uniform> screen: Screen;

struct VsIn {
    @location(0) pos: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) radii: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) params: vec4<f32>,
};

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) half_size: vec2<f32>,
    @location(2) radii: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) params: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    let px = in.rect.xy + in.pos * in.rect.zw;
    let ndc = vec2<f32>(px.x / screen.size.x * 2.0 - 1.0, 1.0 - px.y / screen.size.y * 2.0);
    let min_half = min(in.rect.z, in.rect.w) * 0.5;
    var out: VsOut;
    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    out.local = in.pos * in.rect.zw - in.rect.zw * 0.5;
    out.half_size = in.rect.zw * 0.5;
    out.radii = min(in.radii, vec4<f32>(min_half));
    out.color = in.color;
    out.params = in.params;
    return out;
}

fn corner_radius(p: vec2<f32>, r: vec4<f32>) -> f32 {
    let right = select(r.x, r.y, p.x > 0.0);
    let left_bottom = select(r.w, r.z, p.x > 0.0);
    return select(right, left_bottom, p.y > 0.0);
}

fn sd_round_box(p: vec2<f32>, b: vec2<f32>, r: vec4<f32>) -> f32 {
    let rad = corner_radius(p, r);
    let q = abs(p) - b + rad;
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0))) - rad;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let d = sd_round_box(in.local, in.half_size, in.radii);
    // 解析式柔和衰减：0.5 处为半强度，blur 距离内平滑过渡，不使用模糊纹理。
    let blur = max(in.params.x, 0.5);
    let t = clamp(0.5 - d / blur, 0.0, 1.0);
    let falloff = t * t * (3.0 - 2.0 * t);
    let a = in.color.a * falloff;
    if (a <= 0.001) {
        discard;
    }
    return vec4<f32>(in.color.rgb, a);
}
"#;

/// 圆角矩形 + 阴影的实例化绘制器。
pub struct ShapeRenderer {
    rect_pipeline: wgpu::RenderPipeline,
    shadow_pipeline: wgpu::RenderPipeline,
    quad: wgpu::Buffer,
    rect_instances: InstanceBuffer,
    shadow_instances: InstanceBuffer,
    overlay_instances: InstanceBuffer,
    overlay_shadow_instances: InstanceBuffer,
    rects: Vec<RectInstance>,
    shadows: Vec<ShadowInstance>,
    /// 叠加层矩形：在页面位图之上、文字之下（选区 / 搜索高亮 / 悬浮提示）。
    overlay: Vec<RectInstance>,
    /// 叠加层阴影：与 `overlay` 同批次，先画阴影再画矩形（悬浮提示用）。
    overlay_shadows: Vec<ShadowInstance>,
}

impl ShapeRenderer {
    pub fn new(device: &wgpu::Device, screen: &ScreenUniform, format: wgpu::TextureFormat) -> Self {
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("shapes pipeline layout"),
            bind_group_layouts: &[Some(screen.layout())],
            immediate_size: 0,
        });

        let rect_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shapes rect shader"),
            source: wgpu::ShaderSource::Wgsl(RECT_WGSL.into()),
        });
        let shadow_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shapes shadow shader"),
            source: wgpu::ShaderSource::Wgsl(SHADOW_WGSL.into()),
        });

        let rect_pipeline = Self::make_pipeline(
            device,
            &layout,
            &rect_module,
            "shapes rect pipeline",
            &RECT_ATTRS,
            format,
        );
        let shadow_pipeline = Self::make_pipeline(
            device,
            &layout,
            &shadow_module,
            "shapes shadow pipeline",
            &SHADOW_ATTRS,
            format,
        );

        // 单位四边形（两个三角形，直接展开成 6 个顶点，无需索引缓冲）。
        #[rustfmt::skip]
        let quad_vertices: [[f32; 2]; 6] = [
            [0.0, 0.0], [1.0, 0.0], [1.0, 1.0],
            [0.0, 0.0], [1.0, 1.0], [0.0, 1.0],
        ];
        let quad = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("shapes quad vertices"),
            contents: bytemuck::cast_slice(&quad_vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });

        Self {
            rect_pipeline,
            shadow_pipeline,
            quad,
            rect_instances: InstanceBuffer::new(),
            shadow_instances: InstanceBuffer::new(),
            overlay_instances: InstanceBuffer::new(),
            overlay_shadow_instances: InstanceBuffer::new(),
            rects: Vec::new(),
            shadows: Vec::new(),
            overlay: Vec::new(),
            overlay_shadows: Vec::new(),
        }
    }

    fn make_pipeline(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        module: &wgpu::ShaderModule,
        label: &str,
        instance_attrs: &[wgpu::VertexAttribute],
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        let buffers = [
            Some(wgpu::VertexBufferLayout {
                array_stride: 2 * 4,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &QUAD_ATTRS,
            }),
            Some(wgpu::VertexBufferLayout {
                array_stride: instance_attrs.len() as u64 * 16,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: instance_attrs,
            }),
        ];
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &buffers,
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        })
    }

    /// 开始新一帧（清空收集列表）。
    pub fn begin(&mut self) {
        self.rects.clear();
        self.shadows.clear();
        self.overlay.clear();
        self.overlay_shadows.clear();
    }

    /// 压入一个（已按需要扩展的）阴影实例。
    pub fn push_shadow(&mut self, instance: ShadowInstance) {
        self.shadows.push(instance);
    }

    /// 压入一个叠加层阴影实例（绘制在页面位图之上）。
    pub fn push_overlay_shadow(&mut self, instance: ShadowInstance) {
        self.overlay_shadows.push(instance);
    }

    /// 压入一个矩形实例。
    pub fn push_rect(&mut self, instance: RectInstance) {
        self.rects.push(instance);
    }

    /// 压入一个叠加层矩形实例（绘制在页面位图之上）。
    pub fn push_overlay(&mut self, instance: RectInstance) {
        self.overlay.push(instance);
    }

    /// 上传实例数据（有变化时才写缓冲）。
    pub fn prepare(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        self.rect_instances.upload(
            device,
            queue,
            bytemuck::cast_slice(&self.rects),
            std::mem::size_of::<RectInstance>(),
            "shapes rect instances",
        );
        self.shadow_instances.upload(
            device,
            queue,
            bytemuck::cast_slice(&self.shadows),
            std::mem::size_of::<ShadowInstance>(),
            "shapes shadow instances",
        );
        self.overlay_instances.upload(
            device,
            queue,
            bytemuck::cast_slice(&self.overlay),
            std::mem::size_of::<RectInstance>(),
            "shapes overlay instances",
        );
        self.overlay_shadow_instances.upload(
            device,
            queue,
            bytemuck::cast_slice(&self.overlay_shadows),
            std::mem::size_of::<ShadowInstance>(),
            "shapes overlay shadow instances",
        );
    }

    /// 在给定 render pass 内绘制（阴影在下，矩形在上）。
    pub fn render(&self, pass: &mut wgpu::RenderPass<'_>, screen: &ScreenUniform) {
        pass.set_bind_group(0, screen.bind_group(), &[]);

        if let (Some(buffer), true) = (
            self.shadow_instances.buffer(),
            self.shadow_instances.len() > 0,
        ) {
            pass.set_pipeline(&self.shadow_pipeline);
            pass.set_vertex_buffer(0, self.quad.slice(..));
            pass.set_vertex_buffer(1, buffer.slice(..));
            pass.draw(0..6, 0..self.shadow_instances.len() as u32);
        }

        if let (Some(buffer), true) = (self.rect_instances.buffer(), self.rect_instances.len() > 0)
        {
            pass.set_pipeline(&self.rect_pipeline);
            pass.set_vertex_buffer(0, self.quad.slice(..));
            pass.set_vertex_buffer(1, buffer.slice(..));
            pass.draw(0..6, 0..self.rect_instances.len() as u32);
        }
    }

    /// 绘制叠加层矩形；调用方需要在图片之后、文字之前调用。
    pub fn render_overlay(&self, pass: &mut wgpu::RenderPass<'_>, screen: &ScreenUniform) {
        pass.set_bind_group(0, screen.bind_group(), &[]);

        // 先画叠加层阴影，再画叠加层矩形（悬浮提示的轻微投影）。
        if let (Some(buffer), true) = (
            self.overlay_shadow_instances.buffer(),
            self.overlay_shadow_instances.len() > 0,
        ) {
            pass.set_pipeline(&self.shadow_pipeline);
            pass.set_vertex_buffer(0, self.quad.slice(..));
            pass.set_vertex_buffer(1, buffer.slice(..));
            pass.draw(0..6, 0..self.overlay_shadow_instances.len() as u32);
        }

        let (Some(buffer), true) = (
            self.overlay_instances.buffer(),
            self.overlay_instances.len() > 0,
        ) else {
            return;
        };
        pass.set_pipeline(&self.rect_pipeline);
        pass.set_vertex_buffer(0, self.quad.slice(..));
        pass.set_vertex_buffer(1, buffer.slice(..));
        pass.draw(0..6, 0..self.overlay_instances.len() as u32);
    }
}
