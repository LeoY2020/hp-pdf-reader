//! PDF 引擎层：PDFium 封装、后台渲染线程池、页面光栅化、文本提取与搜索。

pub mod error;
pub mod layout;

pub use error::{PdfError, Result};

/// 页面在 PDF 坐标系中的尺寸（单位：pt）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageSize {
    pub width: f32,
    pub height: f32,
}
