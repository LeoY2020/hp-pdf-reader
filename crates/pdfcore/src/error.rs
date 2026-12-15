use thiserror::Error;

pub type Result<T> = std::result::Result<T, PdfError>;

#[derive(Debug, Error)]
pub enum PdfError {
    #[error("无法加载 PDFium: {0}")]
    PdfiumUnavailable(String),
    #[error("无法打开文档: {0}")]
    OpenFailed(String),
    #[error("文档已加密，暂不支持")]
    Encrypted,
    #[error("页面索引越界: {0}")]
    PageOutOfRange(usize),
    #[error("渲染失败: {0}")]
    RenderFailed(String),
}
