//! wgpu 渲染基础设施：设备/表面上下文 + 共享的屏幕尺寸 uniform。

pub mod images;
pub mod renderer;
pub mod shapes;
pub mod text;

pub use images::{TextureHandle, UploadTarget};
pub use renderer::{Align, Rect, Renderer};

use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use winit::event_loop::OwnedDisplayHandle;
use winit::window::Window;

/// GPU 上下文：实例、设备、队列与窗口表面。
///
/// 字段顺序有意让 `surface` 早于 `instance` 之外的对象声明：窗口本身由上层（`Arc<Window>`）
/// 持有，`Surface<'static>` 内部已经持有一份窗口引用，不会悬垂。
pub struct GpuContext {
    pub instance: wgpu::Instance,
    pub adapter_info: wgpu::AdapterInfo,
    /// 当前适配器是否为软件光栅化（CPU 渲染 / 系统无独显时的回退）。
    pub software: bool,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub format: wgpu::TextureFormat,
}

impl GpuContext {
    /// 创建实例 → 表面 → 适配器 → 设备。
    ///
    /// 后端优先级：DX12 → Vulkan → GL。`request_adapter` 不一定按该顺序返回，
    /// 因此这里显式枚举适配器并按后端排序，逐个尝试创建设备。
    ///
    /// `prefer_software` 为真时（设置里的「CPU 渲染」）先请求系统的软件回退适配器
    /// （Windows 上是 DX12 WARP），失败后按正常流程回退，保证一定能出图。
    pub fn new(
        window: Arc<Window>,
        display: OwnedDisplayHandle,
        prefer_software: bool,
    ) -> Result<Self> {
        let backends = wgpu::Backends::DX12 | wgpu::Backends::VULKAN | wgpu::Backends::GL;
        let mut desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(display));
        desc.backends = backends;
        let instance = wgpu::Instance::new(desc);

        let surface = instance
            .create_surface(window.clone())
            .context("创建 wgpu 表面失败（窗口句柄无效？）")?;

        let device_desc = wgpu::DeviceDescriptor {
            label: Some("hp-pdf-reader device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            memory_hints: wgpu::MemoryHints::Performance,
            ..Default::default()
        };

        let mut candidates: Vec<(u8, wgpu::Adapter)> =
            pollster::block_on(instance.enumerate_adapters(backends))
                .into_iter()
                .filter(|adapter| !surface.get_capabilities(adapter).formats.is_empty())
                .map(|adapter| (backend_rank(adapter.get_info().backend), adapter))
                .collect();
        candidates.sort_by_key(|(rank, _)| *rank);

        let mut chosen: Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)> = None;
        if prefer_software {
            // 优先系统的软件回退适配器（WARP / lavapipe）。
            match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                force_fallback_adapter: true,
                compatible_surface: Some(&surface),
                ..Default::default()
            })) {
                Ok(adapter) => {
                    let info = adapter.get_info();
                    match pollster::block_on(adapter.request_device(&device_desc)) {
                        Ok((device, queue)) => {
                            log::info!("已启用 CPU 渲染：{}（{:?}）", info.name, info.device_type);
                            chosen = Some((adapter, device, queue));
                        }
                        Err(err) => log::warn!("软件适配器 {} 不可用：{err}", info.name),
                    }
                }
                Err(err) => log::warn!("没有可用的软件适配器（{err}），回退到硬件渲染"),
            }
        }
        if chosen.is_none() {
            for (_, adapter) in candidates {
                match pollster::block_on(adapter.request_device(&device_desc)) {
                    Ok((device, queue)) => {
                        chosen = Some((adapter, device, queue));
                        break;
                    }
                    Err(err) => log::warn!("适配器 {} 不可用：{err}", adapter.get_info().name),
                }
            }
        }
        let (adapter, device, queue) = match chosen {
            Some(triple) => triple,
            None => {
                // 枚举失败时退回请求默认适配器。
                let adapter =
                    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::HighPerformance,
                        compatible_surface: Some(&surface),
                        ..Default::default()
                    }))
                    .map_err(|e| anyhow!("没有可用的 GPU 适配器：{e}"))?;
                let adapter_info = adapter.get_info();
                let (device, queue) = pollster::block_on(adapter.request_device(&device_desc))
                    .with_context(|| format!("请求 wgpu 设备失败：{}", adapter_info.name))?;
                (adapter, device, queue)
            }
        };

        let adapter_info = adapter.get_info();
        let software = adapter_info.device_type == wgpu::DeviceType::Cpu;
        log::info!(
            "GPU: {} ({:?}, {:?}{})",
            adapter_info.name,
            adapter_info.backend,
            adapter_info.device_type,
            if software { "，软件渲染" } else { "" }
        );

        let caps = surface.get_capabilities(&adapter);
        if caps.formats.is_empty() {
            return Err(anyhow!("表面没有任何可用格式"));
        }
        // 优先 sRGB 表面格式，保证着色器输出经 sRGB 编码。
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .unwrap_or(caps.formats[0]);
        let alpha_mode = caps.alpha_modes.first().copied().unwrap_or_default();
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            wgpu::PresentMode::Fifo
        } else {
            caps.present_modes[0]
        };

        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        Ok(Self {
            instance,
            adapter_info,
            software,
            device,
            queue,
            surface,
            config,
            format,
        })
    }

    /// 适配器描述（设置面板展示用）：`名称 · 后端`。
    pub fn adapter_label(&self) -> String {
        format!(
            "{} · {:?}{}",
            self.adapter_info.name,
            self.adapter_info.backend,
            if self.software { "（软件）" } else { "" }
        )
    }

    /// 窗口尺寸变化后重配表面。
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            // 最小化时尺寸为 0，直接跳过，避免 configure 触发校验错误。
            return;
        }
        if self.config.width == width && self.config.height == height {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    /// 表面丢失后重建（`CurrentSurfaceTexture::Lost`）。
    pub fn recreate_surface(&mut self, window: Arc<Window>) -> Result<()> {
        self.surface = self
            .instance
            .create_surface(window)
            .context("重建 wgpu 表面失败")?;
        self.surface.configure(&self.device, &self.config);
        Ok(())
    }

    pub fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }
}

/// 后端优先级：DX12 最优，其次 Vulkan，再次 GL。
fn backend_rank(backend: wgpu::Backend) -> u8 {
    match backend {
        wgpu::Backend::Dx12 => 0,
        wgpu::Backend::Vulkan => 1,
        wgpu::Backend::Gl => 2,
        _ => 3,
    }
}

/// 全屏尺寸 uniform，供各管线把像素坐标映射到 NDC。
pub struct ScreenUniform {
    buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    layout: wgpu::BindGroupLayout,
}

impl ScreenUniform {
    pub fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("screen uniform layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("screen uniform"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("screen uniform bind group"),
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            }],
        });
        Self {
            buffer,
            bind_group,
            layout,
        }
    }

    pub fn update(&self, queue: &wgpu::Queue, width: u32, height: u32) {
        let data = [width as f32, height as f32, 0.0, 0.0];
        queue.write_buffer(&self.buffer, 0, bytemuck::cast_slice(&data));
    }

    pub fn layout(&self) -> &wgpu::BindGroupLayout {
        &self.layout
    }

    pub fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bind_group
    }
}

/// 顶点缓冲/实例缓冲的按需扩容封装。
///
/// 容量按 2 倍增长；数据未变化时跳过上传，避免每帧重写同一份实例数据。
pub(crate) struct InstanceBuffer {
    buffer: Option<wgpu::Buffer>,
    capacity: usize,
    len: usize,
    last: Vec<u8>,
}

impl InstanceBuffer {
    pub(crate) fn new() -> Self {
        Self {
            buffer: None,
            capacity: 0,
            len: 0,
            last: Vec::new(),
        }
    }

    pub(crate) fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        data: &[u8],
        stride: usize,
        label: &str,
    ) {
        debug_assert!(stride > 0);
        if data.is_empty() {
            self.len = 0;
            return;
        }
        let count = data.len() / stride;
        if self.buffer.is_none() || count > self.capacity {
            let mut capacity = self.capacity.max(64);
            while capacity < count {
                capacity *= 2;
            }
            self.buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: (capacity * stride) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.capacity = capacity;
            // 新缓冲内容未定义，强制重写。
            self.last.clear();
        }
        if self.last.as_slice() != data {
            if let Some(buffer) = &self.buffer {
                queue.write_buffer(buffer, 0, data);
            }
            self.last.clear();
            self.last.extend_from_slice(data);
        }
        self.len = count;
    }

    pub(crate) fn buffer(&self) -> Option<&wgpu::Buffer> {
        self.buffer.as_ref()
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }
}
