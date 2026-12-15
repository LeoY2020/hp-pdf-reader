//! 后台渲染引擎：worker 线程池、请求分派、epoch 过期丢弃与事件回传。

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::{unbounded, Receiver, Sender};
use lru::LruCache;
use pdfium_render::prelude::{PdfBitmap, PdfBitmapFormat, PdfColor, PdfPage, PdfRenderConfig};

use crate::document::{DocInfo, WorkerDoc};
use crate::text::{self, PageText};
use crate::{PageSize, PdfError, Result};

/// 同时工作的渲染线程上限，避免超出 UI 需要造成过度订阅。
const MAX_THREADS: usize = 16;

/// 单个渲染任务允许的最大像素数（对应约 256 MB 的 RGBA 缓冲）。
const MAX_PIXELS: u64 = 64 * 1024 * 1024;

/// 每个 worker 的渲染去重缓存容量。
const RENDER_CACHE_CAPACITY: usize = 256;

/// 引擎回传给 UI 的事件。
pub enum Event {
    /// 页面位图渲染完成，`rgba` 为直通 alpha 的 RGBA8 数据，长度 = width * height * 4。
    ///
    /// 通道顺序在 worker 线程内就已完成转换，UI 线程可以直接上传显存。
    PageRendered {
        page: usize,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// 缩略图渲染完成（同样是 RGBA8）。
    ThumbRendered {
        page: usize,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// 文本层提取完成。
    TextExtracted { page: usize, text: Arc<PageText> },
    /// 任意步骤失败；`page` 为 `None` 表示与具体页面无关的失败。
    Failed {
        page: Option<usize>,
        message: String,
    },
}

/// worker 队列中的任务。
enum Job {
    Render {
        page: usize,
        width: u32,
        height: u32,
        epoch: u64,
        thumb: bool,
    },
    Text {
        page: usize,
    },
}

impl Job {
    fn page(&self) -> usize {
        match self {
            Job::Render { page, .. } | Job::Text { page } => *page,
        }
    }
}

/// 渲染去重键：同一页、同一像素尺寸只渲染一次。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RenderKey {
    page: usize,
    width: u32,
    height: u32,
    thumb: bool,
}

/// PDF 渲染引擎：持有 worker 池与事件通道。
///
/// 所有 `request_*` 方法都是非阻塞的，结果通过 [`Engine::try_recv`] 以 [`Event`] 形式取回。
pub struct Engine {
    /// 每个 worker 一条任务队列，按 `page % threads` 分派。
    jobs: Vec<Sender<Job>>,
    /// 事件通道（保留一个发送端用于直接回报请求错误）。
    events_tx: Sender<Event>,
    /// 事件通道接收端。
    events: Receiver<Event>,
    /// 各页显示尺寸。
    sizes: Arc<Vec<PageSize>>,
    /// 全局 epoch，滚动/缩放时递增。
    epoch: Arc<AtomicU64>,
    /// worker 线程数。
    threads: usize,
}

impl Engine {
    /// 打开文档；`bytes` 为整个 PDF 文件内容，会以 `Arc` 共享给所有 worker。
    pub fn open(bytes: Arc<Vec<u8>>, threads: usize) -> Result<(Self, DocInfo)> {
        let threads = threads.clamp(1, MAX_THREADS);

        // 先在当前线程打开一次：既完成可用性预检，也拿到页数与尺寸。
        let sizes = {
            let probe = WorkerDoc::open(bytes.clone())?;
            Arc::new(probe.page_sizes()?)
        };

        let (events_tx, events) = unbounded();
        let epoch = Arc::new(AtomicU64::new(0));
        let mut jobs = Vec::with_capacity(threads);

        for index in 0..threads {
            let (job_tx, job_rx) = unbounded();
            jobs.push(job_tx);

            let worker = Worker {
                bytes: bytes.clone(),
                doc: None,
                init_error: None,
                sizes: sizes.clone(),
                epoch: epoch.clone(),
                rendered_epoch: 0,
                rendered: LruCache::new(
                    NonZeroUsize::new(RENDER_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN),
                ),
                text_done: HashSet::new(),
            };

            let worker_events = events_tx.clone();

            std::thread::Builder::new()
                .name(format!("pdfcore-worker-{index}"))
                .spawn(move || run_worker(job_rx, worker_events, worker))
                .map_err(|err| PdfError::RenderFailed(format!("无法创建渲染线程: {err}")))?;
        }

        let doc_info = DocInfo {
            pages: (*sizes).clone(),
        };

        Ok((
            Self {
                jobs,
                events_tx,
                events,
                sizes,
                epoch,
                threads,
            },
            doc_info,
        ))
    }

    /// 请求把某页渲染成设备像素尺寸为 `target_w × target_h` 的位图。
    pub fn request_page(&self, page: usize, target_w: u32, target_h: u32, epoch: u64) {
        self.submit(Job::Render {
            page,
            width: target_w,
            height: target_h,
            epoch,
            thumb: false,
        });
    }

    /// 请求缩略图：宽度固定，高度按页面宽高比计算。
    pub fn request_thumb(&self, page: usize, width: u32, epoch: u64) {
        let Some(size) = self.sizes.get(page).copied() else {
            self.report_out_of_range(page);
            return;
        };

        let width = width.max(1);
        let height = ((width as f32) * size.height / size.width.max(1.0))
            .round()
            .max(1.0) as u32;

        self.submit(Job::Render {
            page,
            width,
            height,
            epoch,
            thumb: true,
        });
    }

    /// 请求某页文本层（幂等：同一页多次请求只解析一次）。
    pub fn request_text(&self, page: usize) {
        self.submit(Job::Text { page });
    }

    /// 非阻塞取出一个事件。
    pub fn try_recv(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// 页数。
    pub fn page_count(&self) -> usize {
        self.sizes.len()
    }

    /// 某页的显示尺寸。
    pub fn page_size(&self, page: usize) -> Option<PageSize> {
        self.sizes.get(page).copied()
    }

    /// 递增全局 epoch，返回新值；worker 会丢弃过期一代以上的请求。
    pub fn bump_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 当前 epoch。
    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// 把任务投递到对应 worker 的队列。
    fn submit(&self, job: Job) {
        let page = job.page();

        if page >= self.sizes.len() {
            self.report_out_of_range(page);
            return;
        }

        let index = page % self.threads;

        if let Err(err) = self.jobs[index].send(job) {
            log::warn!("渲染任务投递失败（page={page}）: {err}");
        }
    }

    /// 页面索引越界时回报错误，便于 UI 自身定位问题。
    fn report_out_of_range(&self, page: usize) {
        log::warn!("页面索引越界: {page} / {}", self.sizes.len());
        let _ = self.events_tx.send(Event::Failed {
            page: Some(page),
            message: format!("页面索引越界: {page}"),
        });
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // 丢弃所有任务队列的发送端，worker 的 `recv` 会返回错误并自行退出。
        // 这里不做 join，避免 UI 线程在关闭文档时被一次进行中的渲染阻塞。
        self.jobs.clear();
    }
}

/// worker 线程主循环。
fn run_worker(jobs: Receiver<Job>, events: Sender<Event>, mut worker: Worker) {
    while let Ok(job) = jobs.recv() {
        worker.handle(job, &events);
    }

    log::debug!("渲染线程退出");
}

/// 单个 worker 的状态：独占一份文档句柄，并维护去重记录。
struct Worker {
    bytes: Arc<Vec<u8>>,
    doc: Option<WorkerDoc>,
    init_error: Option<String>,
    sizes: Arc<Vec<PageSize>>,
    epoch: Arc<AtomicU64>,
    /// 当前去重记录所属的 epoch。
    rendered_epoch: u64,
    rendered: LruCache<RenderKey, ()>,
    text_done: HashSet<usize>,
}

impl Worker {
    fn handle(&mut self, job: Job, events: &Sender<Event>) {
        match job {
            Job::Render {
                page,
                width,
                height,
                epoch,
                thumb,
            } => self.render(page, width, height, epoch, thumb, events),
            Job::Text { page } => self.extract_text(page, events),
        }
    }

    fn render(
        &mut self,
        page: usize,
        width: u32,
        height: u32,
        epoch: u64,
        thumb: bool,
        events: &Sender<Event>,
    ) {
        // 进入新 epoch 时清空去重记录：UI 可能已经丢弃旧位图，需要重新渲染。
        if epoch != self.rendered_epoch {
            self.rendered.clear();
            self.rendered_epoch = epoch;
        }

        let key = RenderKey {
            page,
            width,
            height,
            thumb,
        };

        let current = self.epoch.load(Ordering::Relaxed);

        // 过期一代以上说明用户已经继续滚动/缩放，直接丢弃并清理去重记录。
        if epoch.saturating_add(1) < current {
            self.rendered.pop(&key);
            log::debug!("丢弃过期渲染请求 page={page} epoch={epoch} current={current}");
            return;
        }

        if self.rendered.contains(&key) {
            return;
        }

        match self.render_impl(page, width, height) {
            Ok((rendered_w, rendered_h, rgba)) => {
                self.rendered.put(key, ());

                let event = if thumb {
                    Event::ThumbRendered {
                        page,
                        width: rendered_w,
                        height: rendered_h,
                        rgba,
                    }
                } else {
                    Event::PageRendered {
                        page,
                        width: rendered_w,
                        height: rendered_h,
                        rgba,
                    }
                };

                if events.send(event).is_err() {
                    log::debug!("事件通道已关闭，停止发送 page={page}");
                }
            }
            Err(err) => {
                log::error!("渲染第 {page} 页失败: {err}");
                let _ = events.send(Event::Failed {
                    page: Some(page),
                    message: err.to_string(),
                });
            }
        }
    }

    fn render_impl(
        &mut self,
        page_index: usize,
        width: u32,
        height: u32,
    ) -> Result<(u32, u32, Vec<u8>)> {
        let width = width.max(1);
        let height = height.max(1);

        if (width as u64) * (height as u64) > MAX_PIXELS {
            return Err(PdfError::RenderFailed(format!(
                "目标尺寸过大: {width}x{height}"
            )));
        }

        let page = self.page(page_index)?;
        let started = Instant::now();

        let mut buffer = vec![0u8; width as usize * height as usize * 4];

        {
            let mut bitmap = PdfBitmap::from_bytes(
                width as i32,
                height as i32,
                PdfBitmapFormat::BGRA,
                &mut buffer,
            )
            .map_err(|err| PdfError::RenderFailed(err.to_string()))?;

            page.render_into_bitmap_with_config(&mut bitmap, &render_config(width, height))
                .map_err(|err| PdfError::RenderFailed(err.to_string()))?;
        }

        // 在这里（worker 线程）就地完成 BGRA → RGBA，避免 UI 线程逐像素转换造成卡顿。
        bgra_to_rgba_in_place(&mut buffer);

        log::debug!(
            "渲染第 {page_index} 页 {width}x{height} 用时 {:?}",
            started.elapsed()
        );

        Ok((width, height, buffer))
    }

    fn extract_text(&mut self, page_index: usize, events: &Sender<Event>) {
        if self.text_done.contains(&page_index) {
            return;
        }

        let result = self.page(page_index).and_then(|page| text::extract(&page));

        match result {
            Ok(text) => {
                self.text_done.insert(page_index);
                let _ = events.send(Event::TextExtracted {
                    page: page_index,
                    text: Arc::new(text),
                });
            }
            Err(err) => {
                log::error!("提取第 {page_index} 页文本失败: {err}");
                let _ = events.send(Event::Failed {
                    page: Some(page_index),
                    message: err.to_string(),
                });
            }
        }
    }

    /// 取得指定页面（借用期与 `self` 无关，返回 `'static` 句柄）。
    fn page(&mut self, index: usize) -> Result<PdfPage<'static>> {
        if index >= self.sizes.len() {
            return Err(PdfError::PageOutOfRange(index));
        }

        self.ensure_doc()?;

        let doc = self
            .doc
            .as_ref()
            .ok_or_else(|| PdfError::OpenFailed("文档尚未打开".to_string()))?;

        doc.document()
            .pages()
            .get(index as i32)
            .map_err(|_| PdfError::PageOutOfRange(index))
    }

    /// 惰性打开本线程独占的文档句柄。
    fn ensure_doc(&mut self) -> Result<()> {
        if self.doc.is_some() {
            return Ok(());
        }

        if let Some(message) = &self.init_error {
            return Err(PdfError::OpenFailed(message.clone()));
        }

        match WorkerDoc::open(self.bytes.clone()) {
            Ok(doc) => {
                self.doc = Some(doc);
                Ok(())
            }
            Err(err) => {
                let message = err.to_string();
                log::error!("worker 打开文档失败: {message}");
                self.init_error = Some(message.clone());
                Err(PdfError::OpenFailed(message))
            }
        }
    }
}

/// 把 BGRA8 像素就地转成 RGBA8：逐像素交换首尾通道。
///
/// 长度不是 4 的倍数时忽略末尾残余字节，保证不会越界。
fn bgra_to_rgba_in_place(pixels: &mut [u8]) {
    let mut index = 0;
    while index + 4 <= pixels.len() {
        pixels.swap(index, index + 2);
        index += 4;
    }
}

/// 统一的渲染配置：BGRA8、白底、开启文本/图像/路径抗锯齿。
fn render_config(width: u32, height: u32) -> PdfRenderConfig {
    PdfRenderConfig::new()
        .set_target_size(width as i32, height as i32)
        .set_format(PdfBitmapFormat::BGRA)
        // PDFium 默认会把 BGR 交换成 RGB，这里保持原生 BGRA 顺序。
        .set_reverse_byte_order(false)
        .clear_before_rendering(true)
        .set_clear_color(PdfColor::WHITE)
        .render_annotations(true)
        .set_text_smoothing(true)
        .set_image_smoothing(true)
        .set_path_smoothing(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}

        // UI 线程需要把 Engine 放进共享状态，因此必须满足 Send + Sync。
        assert_send_sync::<Engine>();
        // 事件同样要能跨线程传递。
        assert_send_sync::<Event>();
    }

    #[test]
    fn bgra_is_converted_in_place() {
        // 两个像素：B=1,G=2,R=3,A=4 → R=3,G=2,B=1,A=4。
        let mut pixels = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        bgra_to_rgba_in_place(&mut pixels);
        assert_eq!(pixels, vec![3, 2, 1, 4, 7, 6, 5, 8]);

        // 末尾残余字节保持不动（不会 panic）。
        let mut odd = vec![1u8, 2, 3, 4, 9, 9];
        bgra_to_rgba_in_place(&mut odd);
        assert_eq!(odd, vec![3, 2, 1, 4, 9, 9]);
    }
}
