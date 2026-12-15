//! 纹理四边形绘制 + 纹理仓库（按字节预算做 LRU 淘汰）。

use std::borrow::Cow;
use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use crossbeam_channel::{unbounded, Receiver, Sender, TryRecvError};
use wgpu::util::DeviceExt;

use super::{InstanceBuffer, ScreenUniform};

/// 纹理句柄。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureHandle(u32);

impl TextureHandle {
    /// 仅测试用：构造一个不与仓库关联的句柄。
    #[cfg(test)]
    pub fn test(id: u32) -> Self {
        Self(id)
    }
}

/// 纹理实例。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct ImageInstance {
    /// x, y, w, h（物理像素）
    pub rect: [f32; 4],
    /// u0, v0, u1, v1（裁剪 UV）
    pub uv: [f32; 4],
    /// 线性空间 RGBA，rgb 为染色，a 为整体透明度
    pub tint: [f32; 4],
    /// 左上、右上、右下、左下 圆角半径（像素，0 表示直角）
    pub radii: [f32; 4],
}

const IMAGE_ATTRS: [wgpu::VertexAttribute; 4] = wgpu::vertex_attr_array![
    1 => Float32x4, // rect
    2 => Float32x4, // uv
    3 => Float32x4, // tint
    4 => Float32x4, // radii
];

const QUAD_ATTRS: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x2];

const IMAGE_WGSL: &str = r#"
struct Screen {
    size: vec2<f32>,
    _pad: vec2<f32>,
};
@group(0) @binding(0) var<uniform> screen: Screen;

@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;

struct VsIn {
    @location(0) pos: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) uv: vec4<f32>,
    @location(3) tint: vec4<f32>,
    @location(4) radii: vec4<f32>,
};

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) local: vec2<f32>,
    @location(2) half_size: vec2<f32>,
    @location(3) radii: vec4<f32>,
    @location(4) tint: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    let px = in.rect.xy + in.pos * in.rect.zw;
    let ndc = vec2<f32>(px.x / screen.size.x * 2.0 - 1.0, 1.0 - px.y / screen.size.y * 2.0);
    let min_half = min(in.rect.z, in.rect.w) * 0.5;
    var out: VsOut;
    out.clip = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(in.uv.xy, in.uv.zw, in.pos);
    out.local = in.pos * in.rect.zw - in.rect.zw * 0.5;
    out.half_size = in.rect.zw * 0.5;
    out.radii = min(in.radii, vec4<f32>(min_half));
    out.tint = in.tint;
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
    // 纹理为 *UnormSrgb，采样后已是线性空间。
    let c = textureSample(tex, samp, in.uv);
    let d = sd_round_box(in.local, in.half_size, in.radii);
    let aa = max(fwidth(d), 0.0001);
    // 圆角处的 smoothstep 抗锯齿（直角时 d<0，cov 恒为 1）
    let cov = 1.0 - smoothstep(-aa, aa, d);
    let a = c.a * in.tint.a * cov;
    if (a <= 0.0) {
        discard;
    }
    return vec4<f32>(c.rgb * in.tint.rgb, a);
}
"#;

/// 单张纹理的最大边长（像素）：超过一律拒绝，避免异常数据分配超大纹理。
const MAX_TEXTURE_DIM: u32 = 16_384;
/// 单张纹理的最大像素数（约 256 MiB 的 RGBA 数据）。
const MAX_TEXTURE_PIXELS: u64 = 64 * 1024 * 1024;
/// 纹理拷贝要求的每行字节对齐（wgpu 规定 `COPY_BYTES_PER_ROW_ALIGNMENT`）。
const ROW_ALIGN: usize = 256;

/// 上传目标：把它分派回页面视图或缩略图侧栏。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadTarget {
    Page(usize),
    Thumb(usize),
}

/// 一次上传完成的通知：句柄已经可以用于绘制。
#[derive(Clone, Copy, Debug)]
pub struct CompletedUpload {
    pub target: UploadTarget,
    pub handle: TextureHandle,
    pub width: u32,
}

/// 上传线程的作业：像素已由 worker 线程转成 RGBA8。
struct UploadJob {
    target: UploadTarget,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// 上传线程的产物：纹理与绑定组都已就绪，主线程只需登记句柄。
struct PreparedUpload {
    target: UploadTarget,
    width: u32,
    entry: TextureEntry,
}

/// 上传线程句柄。
struct Uploader {
    jobs: Sender<UploadJob>,
    done: Receiver<PreparedUpload>,
}

/// 一张已上传的纹理。
pub struct TextureEntry {
    /// 纹理尺寸（调试与统计用）。
    #[allow(dead_code)]
    pub width: u32,
    #[allow(dead_code)]
    pub height: u32,
    pub bytes: usize,
    /// 持有纹理本体，避免视图悬垂。
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    last_used: u64,
}

impl TextureEntry {
    fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bind_group
    }

    /// 尺寸与数据长度校验：不合法直接拒绝，避免越界读取或分配超大纹理。
    fn validate(width: u32, height: u32, len: usize) -> bool {
        if width == 0 || height == 0 {
            log::warn!("纹理尺寸为空，已拒绝上传：{width}×{height}");
            return false;
        }
        if width > MAX_TEXTURE_DIM
            || height > MAX_TEXTURE_DIM
            || u64::from(width) * u64::from(height) > MAX_TEXTURE_PIXELS
        {
            log::warn!("纹理尺寸超限，已拒绝上传：{width}×{height}");
            return false;
        }
        let expected = width as usize * 4 * height as usize;
        if len < expected {
            log::warn!("纹理上传数据不足：期望 {expected} 字节，实际 {len}");
            return false;
        }
        true
    }

    /// 创建纹理、上传像素并建立绑定组。
    ///
    /// 可以在任意线程调用（`Device` / `Queue` 内部同步）。
    fn create(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Option<Self> {
        let (pixels, stride) = align_rows(rgba, width, height);

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("image texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride as u32),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("image texture bind group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });

        Some(Self {
            width,
            height,
            bytes: stride * height as usize,
            _texture: texture,
            bind_group,
            last_used: 0,
        })
    }
}

/// 把 RGBA8 行补齐到 256 字节对齐，返回（像素, 每行字节数）。
///
/// 行宽本身已对齐时零拷贝借用，否则按行 `copy_from_slice`，不再逐像素处理。
fn align_rows(rgba: &[u8], width: u32, height: u32) -> (Cow<'_, [u8]>, usize) {
    let row = width as usize * 4;
    let stride = (row + ROW_ALIGN - 1) & !(ROW_ALIGN - 1);
    if stride == row {
        return (Cow::Borrowed(rgba), row);
    }
    let mut pixels = vec![0u8; stride * height as usize];
    for y in 0..height as usize {
        let src = &rgba[y * row..(y + 1) * row];
        let dst = &mut pixels[y * stride..y * stride + row];
        dst.copy_from_slice(src);
    }
    (Cow::Owned(pixels), stride)
}

/// 上传线程主循环：建纹理 → 写像素 → 建绑定组，然后把结果送回主线程。
fn run_uploader(
    jobs: Receiver<UploadJob>,
    done: Sender<PreparedUpload>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
) {
    while let Ok(job) = jobs.recv() {
        let Some(entry) = TextureEntry::create(
            &device, &queue, &layout, &sampler, job.width, job.height, &job.rgba,
        ) else {
            continue;
        };
        if done
            .send(PreparedUpload {
                target: job.target,
                width: job.width,
                entry,
            })
            .is_err()
        {
            break;
        }
    }
    log::debug!("纹理上传线程退出");
}

/// 启动纹理上传线程；失败时返回 `None`，调用方退化为同步上传。
fn spawn_uploader(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
) -> Option<Uploader> {
    let (job_tx, job_rx) = unbounded();
    let (done_tx, done_rx) = unbounded();
    let device = device.clone();
    let queue = queue.clone();
    let layout = layout.clone();
    let sampler = sampler.clone();
    let spawned = std::thread::Builder::new()
        .name("gpu-texture-upload".to_string())
        .spawn(move || run_uploader(job_rx, done_tx, device, queue, layout, sampler));
    match spawned {
        Ok(_) => Some(Uploader {
            jobs: job_tx,
            done: done_rx,
        }),
        Err(err) => {
            log::warn!("无法创建纹理上传线程，改在主线程上传：{err}");
            None
        }
    }
}

/// 纹理仓库：RGBA8 上传、句柄管理、按字节预算 LRU 淘汰。
///
/// 纹理的创建与像素拷贝默认在专用上传线程完成，主线程只负责登记句柄，
/// 从而把每页数 MB 的 `write_texture` 拷贝移出 UI 线程。
pub struct TextureStore {
    entries: HashMap<TextureHandle, TextureEntry>,
    sampler: wgpu::Sampler,
    layout: wgpu::BindGroupLayout,
    budget_bytes: usize,
    used_bytes: usize,
    next_id: u32,
    clock: u64,
    uploader: Option<Uploader>,
    /// 已提交但尚未收取的上传数量。
    inflight: usize,
    /// 同步上传（或线程关闭后的回退）产生的结果。
    completed: Vec<CompletedUpload>,
}

impl TextureStore {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("image texture layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("image sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        // 专用上传线程：把建纹理与像素拷贝移出 UI 线程。失败时退化为同步上传。
        let uploader = spawn_uploader(device, queue, &layout, &sampler);

        Self {
            entries: HashMap::new(),
            sampler,
            layout,
            // 默认预算 64 MiB，足够缓存若干页。
            budget_bytes: 64 * 1024 * 1024,
            used_bytes: 0,
            next_id: 1,
            clock: 0,
            uploader,
            inflight: 0,
            completed: Vec::new(),
        }
    }

    pub fn layout(&self) -> &wgpu::BindGroupLayout {
        &self.layout
    }

    /// 设置字节预算，超出部分立刻按 LRU 淘汰。
    pub fn set_budget_bytes(&mut self, bytes: usize) {
        self.budget_bytes = bytes;
        self.evict();
    }

    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 提交一次 RGBA8 上传（页面或缩略图）。
    ///
    /// 像素已是 RGBA8 且由调用方移交所有权，投递给上传线程后立即返回；
    /// 结果通过 [`Self::poll_uploads`] 取回。上传线程不可用时退化为同步上传。
    pub fn enqueue_upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: UploadTarget,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) -> bool {
        if !TextureEntry::validate(width, height, rgba.len()) {
            return false;
        }
        let job = UploadJob {
            target,
            width,
            height,
            rgba,
        };

        if let Some(uploader) = self.uploader.take() {
            match uploader.jobs.send(job) {
                Ok(()) => {
                    self.uploader = Some(uploader);
                    self.inflight += 1;
                    return true;
                }
                Err(err) => {
                    log::warn!("纹理上传线程已停止，回退到主线程上传：{err}");
                    return self.upload_blocking(device, queue, err.into_inner());
                }
            }
        }
        self.upload_blocking(device, queue, job)
    }

    /// 在调用线程直接完成上传，并把结果放入完成队列。
    fn upload_blocking(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        job: UploadJob,
    ) -> bool {
        let Some(entry) = TextureEntry::create(
            device,
            queue,
            &self.layout,
            &self.sampler,
            job.width,
            job.height,
            &job.rgba,
        ) else {
            return false;
        };
        let handle = self.insert(entry);
        self.completed.push(CompletedUpload {
            target: job.target,
            handle,
            width: job.width,
        });
        true
    }

    /// 收取已完成的纹理上传（每帧调用一次），返回可以绘制的新句柄。
    pub fn poll_uploads(&mut self) -> Vec<CompletedUpload> {
        let mut ready = Vec::new();
        if let Some(uploader) = self.uploader.take() {
            let mut connected = true;
            loop {
                match uploader.done.try_recv() {
                    Ok(prepared) => ready.push(prepared),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        connected = false;
                        break;
                    }
                }
            }
            if connected {
                self.uploader = Some(uploader);
            } else {
                log::warn!("纹理上传线程已退出，后续上传改在主线程完成");
                self.inflight = 0;
            }
        }

        for prepared in ready {
            self.inflight = self.inflight.saturating_sub(1);
            let handle = self.insert(prepared.entry);
            self.completed.push(CompletedUpload {
                target: prepared.target,
                handle,
                width: prepared.width,
            });
        }
        std::mem::take(&mut self.completed)
    }

    /// 已提交但尚未完成的上传数量（用于判断是否还需要继续轮询）。
    pub fn uploads_in_flight(&self) -> usize {
        self.inflight
    }

    /// 丢弃所有未完成的异步上传，并换一条新的上传线程。
    ///
    /// 换文档时必须调用：否则旧文档的位图会在稍后落到新文档的同号页面上。
    pub fn discard_uploads(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        // 丢弃旧句柄即关闭两条通道：线程处理完当前作业后自行退出。
        self.uploader = None;
        self.inflight = 0;
        self.completed.clear();
        self.uploader = spawn_uploader(device, queue, &self.layout, &self.sampler);
    }

    /// 登记一张已建好的纹理，分配句柄并按预算淘汰。
    fn insert(&mut self, mut entry: TextureEntry) -> TextureHandle {
        let handle = TextureHandle(self.next_id);
        self.next_id += 1;
        self.clock += 1;
        entry.last_used = self.clock;
        self.used_bytes += entry.bytes;
        self.entries.insert(handle, entry);
        self.evict();
        handle
    }

    pub fn remove(&mut self, handle: TextureHandle) -> bool {
        if let Some(entry) = self.entries.remove(&handle) {
            self.used_bytes = self.used_bytes.saturating_sub(entry.bytes);
            true
        } else {
            false
        }
    }

    pub fn get(&self, handle: TextureHandle) -> Option<&TextureEntry> {
        self.entries.get(&handle)
    }

    /// 标记为最近使用（供 LRU）。
    pub fn touch(&mut self, handle: TextureHandle) {
        self.clock += 1;
        let clock = self.clock;
        if let Some(entry) = self.entries.get_mut(&handle) {
            entry.last_used = clock;
        }
    }

    fn evict(&mut self) {
        while self.used_bytes > self.budget_bytes && self.entries.len() > 1 {
            let victim = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(handle, _)| *handle);
            match victim {
                Some(handle) => {
                    self.remove(handle);
                }
                None => break,
            }
        }
    }
}

/// 纹理四边形绘制器：按纹理分批，每批 1 次 draw call。
pub struct ImageRenderer {
    pipeline: wgpu::RenderPipeline,
    quad: wgpu::Buffer,
    pending: Vec<(TextureHandle, ImageInstance)>,
    /// (句柄, pending 起始, pending 结束)
    batches: Vec<(TextureHandle, usize, usize)>,
    batch_buffers: Vec<InstanceBuffer>,
}

impl ImageRenderer {
    pub fn new(
        device: &wgpu::Device,
        screen: &ScreenUniform,
        store: &TextureStore,
        format: wgpu::TextureFormat,
    ) -> Self {
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("images pipeline layout"),
            bind_group_layouts: &[Some(screen.layout()), Some(store.layout())],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("images shader"),
            source: wgpu::ShaderSource::Wgsl(IMAGE_WGSL.into()),
        });
        let buffers = [
            Some(wgpu::VertexBufferLayout {
                array_stride: 2 * 4,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &QUAD_ATTRS,
            }),
            Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<ImageInstance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &IMAGE_ATTRS,
            }),
        ];
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("images pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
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
                module: &module,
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
        });

        #[rustfmt::skip]
        let quad_vertices: [[f32; 2]; 6] = [
            [0.0, 0.0], [1.0, 0.0], [1.0, 1.0],
            [0.0, 0.0], [1.0, 1.0], [0.0, 1.0],
        ];
        let quad = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("images quad vertices"),
            contents: bytemuck::cast_slice(&quad_vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });

        Self {
            pipeline,
            quad,
            pending: Vec::new(),
            batches: Vec::new(),
            batch_buffers: Vec::new(),
        }
    }

    pub fn begin(&mut self) {
        self.pending.clear();
        self.batches.clear();
    }

    pub fn push(&mut self, handle: TextureHandle, instance: ImageInstance) {
        self.pending.push((handle, instance));
    }

    pub fn prepare(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, store: &TextureStore) {
        let mut start = 0;
        while start < self.pending.len() {
            let handle = self.pending[start].0;
            let mut end = start;
            while end < self.pending.len() && self.pending[end].0 == handle {
                end += 1;
            }
            if store.get(handle).is_some() {
                self.batches.push((handle, start, end));
            }
            start = end;
        }

        for index in 0..self.batches.len() {
            while self.batch_buffers.len() <= index {
                self.batch_buffers.push(InstanceBuffer::new());
            }
            let (_, start, end) = self.batches[index];
            let instances: Vec<ImageInstance> =
                self.pending[start..end].iter().map(|(_, i)| *i).collect();
            self.batch_buffers[index].upload(
                device,
                queue,
                bytemuck::cast_slice(&instances),
                std::mem::size_of::<ImageInstance>(),
                "image instances",
            );
        }
    }

    pub fn render(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        screen: &ScreenUniform,
        store: &TextureStore,
    ) {
        if self.batches.is_empty() {
            return;
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, screen.bind_group(), &[]);
        pass.set_vertex_buffer(0, self.quad.slice(..));
        for (index, (handle, _, _)) in self.batches.iter().enumerate() {
            let Some(entry) = store.get(*handle) else {
                continue;
            };
            let Some(buffer) = self.batch_buffers.get(index).and_then(|b| b.buffer()) else {
                continue;
            };
            let count = self.batch_buffers[index].len() as u32;
            if count == 0 {
                continue;
            }
            pass.set_bind_group(1, entry.bind_group(), &[]);
            pass.set_vertex_buffer(1, buffer.slice(..));
            pass.draw(0..6, 0..count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_rows_pads_unaligned_rows() {
        // 宽 3 → 每行 12 字节，需要补齐到 256。
        let rgba: Vec<u8> = (0..3 * 2 * 4).map(|v| v as u8).collect();
        let (pixels, stride) = align_rows(&rgba, 3, 2);
        assert_eq!(stride, ROW_ALIGN);
        assert_eq!(pixels.len(), ROW_ALIGN * 2);
        for y in 0..2 {
            assert_eq!(
                &pixels[y * stride..y * stride + 12],
                &rgba[y * 12..(y + 1) * 12]
            );
        }
    }

    #[test]
    fn align_rows_borrows_aligned_rows() {
        // 宽 64 → 每行正好 256 字节，无需复制。
        let rgba = vec![7u8; 64 * 4 * 3];
        let (pixels, stride) = align_rows(&rgba, 64, 3);
        assert_eq!(stride, ROW_ALIGN);
        assert!(matches!(pixels, Cow::Borrowed(_)));
        assert_eq!(pixels.len(), rgba.len());
    }

    #[test]
    fn validate_rejects_bad_sizes() {
        assert!(!TextureEntry::validate(0, 10, 40));
        assert!(!TextureEntry::validate(10, 10, 399));
        assert!(TextureEntry::validate(10, 10, 400));
        assert!(!TextureEntry::validate(
            MAX_TEXTURE_DIM + 1,
            1,
            64 * 1024 * 1024
        ));
    }
}
