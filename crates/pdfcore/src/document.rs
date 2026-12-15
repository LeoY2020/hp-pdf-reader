//! 文档层：PDFium 动态库绑定、文档打开与页面尺寸读取。

use std::path::PathBuf;
use std::sync::Arc;

use once_cell::sync::OnceCell;
use pdfium_render::prelude::{
    PdfDocument, PdfPage, PdfPageRenderRotation, Pdfium, PdfiumError, PdfiumInternalError,
};

use crate::{PageSize, PdfError, Result};

/// 文档基本信息：各页的显示尺寸（单位 pt，已含页面固有旋转）。
#[derive(Clone, Debug)]
pub struct DocInfo {
    pub pages: Vec<PageSize>,
}

/// 进程内唯一的 PDFium 实例。
///
/// `pdfium-render` 0.9 把底层动态库函数表保存在一个进程级 `OnceCell` 中，第二次调用
/// `Pdfium::bind_to_library` / `bind_to_system_library` 会直接返回
/// `PdfiumLibraryBindingsAlreadyInitialized`。因此这里只能创建一次 `Pdfium`，
/// 再由所有 worker 线程共享（`Pdfium` 已实现 `Send + Sync`，内部对 FFI 调用做了串行化）。
static PDFIUM: OnceCell<Pdfium> = OnceCell::new();

/// 获取（必要时先绑定）全局 PDFium 实例。
pub(crate) fn pdfium() -> Result<&'static Pdfium> {
    PDFIUM.get_or_try_init(bind_pdfium)
}

/// 按约定的顺序查找并绑定 PDFium 动态库：
/// 1. `PDFIUM_DYNAMIC_LIB_PATH` 环境变量指向的目录；
/// 2. 可执行文件所在目录；
/// 3. 系统库搜索路径。
fn bind_pdfium() -> Result<Pdfium> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(dir) = std::env::var_os("PDFIUM_DYNAMIC_LIB_PATH") {
        candidates.push(Pdfium::pdfium_platform_library_name_at_path(
            &PathBuf::from(dir),
        ));
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(Pdfium::pdfium_platform_library_name_at_path(dir));
        }
    }

    for candidate in candidates {
        match Pdfium::bind_to_library(&candidate) {
            Ok(bindings) => {
                log::info!("已加载 PDFium 动态库: {}", candidate.display());
                return Ok(Pdfium::new(bindings));
            }
            Err(err) => {
                log::debug!("无法从 {} 加载 PDFium: {err}", candidate.display());
            }
        }
    }

    match Pdfium::bind_to_system_library() {
        Ok(bindings) => {
            log::info!("已从系统库加载 PDFium");
            Ok(Pdfium::new(bindings))
        }
        Err(err) => {
            log::error!("PDFium 绑定失败: {err}");
            Err(PdfError::PdfiumUnavailable(format!(
                "{err}（请将 pdfium 动态库放到可执行文件目录，或设置 PDFIUM_DYNAMIC_LIB_PATH）"
            )))
        }
    }
}

/// 一个 worker 线程独占的文档句柄。
///
/// `PdfDocument<'a>` 借用打开文档时传入的字节缓冲，而该缓冲由 `Arc` 与 UI 线程共享，
/// 并不是 `'static` 数据，因此这里用一次 `unsafe` 把借用期延长到 `'static`，
/// 再依靠字段顺序保证“先关闭文档、后释放缓冲”：
///
/// * Rust 按字段声明顺序 drop 结构体字段，所以 `doc` 一定先于 `_bytes` 被析构；
/// * `_bytes` 持有 `Arc<Vec<u8>>`，只要文档存活，缓冲就不会被释放；
/// * `Pdfium` 由进程级静态变量持有，生命周期长于本结构体，满足 `PdfDocument` 对绑定的借用要求。
pub(crate) struct WorkerDoc {
    /// 文档句柄，必须先于 `_bytes` 释放。
    doc: PdfDocument<'static>,
    /// 仅用于维持字节缓冲的生命周期，不直接读取。
    _bytes: Arc<Vec<u8>>,
}

impl WorkerDoc {
    /// 打开一份文档的内存副本。每个 worker 线程各自打开一份，避免跨线程共享句柄。
    pub(crate) fn open(bytes: Arc<Vec<u8>>) -> Result<Self> {
        let pdfium = pdfium()?;

        // SAFETY: 见 `WorkerDoc` 的类型注释。这里只把 `bytes.as_slice()` 的借用期
        // 从 `&self.bytes` 延长到 `'static`；实际存活期由 `_bytes` 字段保证，
        // 且字段顺序保证文档先析构。除此之外不改变指针与所有权。
        let raw: &'static [u8] =
            unsafe { std::mem::transmute::<&[u8], &'static [u8]>(bytes.as_slice()) };

        let doc = pdfium
            .load_pdf_from_byte_slice(raw, None)
            .map_err(map_open_error)?;

        Ok(Self { doc, _bytes: bytes })
    }

    /// 底层文档引用。
    pub(crate) fn document(&self) -> &PdfDocument<'static> {
        &self.doc
    }

    /// 读取所有页面的显示尺寸（已按页面固有旋转交换宽高）。
    pub(crate) fn page_sizes(&self) -> Result<Vec<PageSize>> {
        /// 页数上限：UI 侧按页数分配数组，异常文档不应让它无上限增长。
        const MAX_PAGES: i32 = 20_000;

        let pages = self.doc.pages();
        if pages.len() > MAX_PAGES {
            return Err(PdfError::OpenFailed(format!(
                "页数过多（{} 页，上限 {MAX_PAGES} 页）",
                pages.len()
            )));
        }
        let mut sizes = Vec::with_capacity(pages.len().max(0) as usize);

        for index in 0..pages.len() {
            let page = pages
                .get(index)
                .map_err(|err| PdfError::OpenFailed(format!("读取第 {index} 页失败: {err}")))?;

            sizes.push(page_display_size(&page));
        }

        Ok(sizes)
    }
}

/// 页面在屏幕上的显示尺寸：把 PDF 的固有旋转（/Rotate）折算进来，单位 pt。
pub(crate) fn page_display_size(page: &PdfPage<'_>) -> PageSize {
    let width = page.width().value.max(1.0);
    let height = page.height().value.max(1.0);

    match page.rotation() {
        Ok(PdfPageRenderRotation::Degrees90) | Ok(PdfPageRenderRotation::Degrees270) => PageSize {
            width: height,
            height: width,
        },
        _ => PageSize { width, height },
    }
}

/// 把 PDFium 的打开错误映射成引擎错误。
fn map_open_error(err: PdfiumError) -> PdfError {
    match err {
        PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError) => {
            PdfError::Encrypted
        }
        other => PdfError::OpenFailed(other.to_string()),
    }
}
