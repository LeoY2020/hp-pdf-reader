//! 页面文本层缓存：按需向引擎请求，结果按页缓存，供选择与搜索共用。
//!
//! 文本提取是异步的（`Engine::request_text` → `Event::TextExtracted`），
//! 所以这里的职责是「谁需要文本 → 规划请求 → 记录在飞状态 → 收下结果」，
//! 请求规划是纯逻辑，便于单元测试（不依赖 PDFium）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pdfcore::PageText;

/// 请求超时（毫秒）：超时后允许重发，避免某次请求丢失导致该页永远没有文本。
const REQUEST_TIMEOUT: Duration = Duration::from_millis(3000);

/// 各页文本层缓存。
#[derive(Default)]
pub struct TextLayer {
    /// 已就绪的页面文本。
    pages: HashMap<usize, Arc<PageText>>,
    /// 已发出请求但尚未收到结果的页（值为发出时刻）。
    inflight: HashMap<usize, Instant>,
    /// 提取失败的页：worker 侧对同一页只解析一次，重发没有意义，直接标记不再请求。
    failed: HashMap<usize, Instant>,
}

impl TextLayer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 换文档：清空全部状态。
    pub fn clear(&mut self) {
        self.pages.clear();
        self.inflight.clear();
        self.failed.clear();
    }

    /// 取某页文本层。
    pub fn get(&self, page: usize) -> Option<&Arc<PageText>> {
        self.pages.get(&page)
    }

    /// 是否仍有请求在飞（用于决定是否继续轮询重绘）。
    pub fn pending(&self) -> bool {
        !self.inflight.is_empty()
    }

    /// 规划本帧需要请求的页：跳过已就绪 / 已失败 / 仍在超时窗口内的页，最多 `limit` 页。
    pub fn plan(
        &mut self,
        pages: impl Iterator<Item = usize>,
        now: Instant,
        limit: usize,
    ) -> Vec<usize> {
        let mut planned = Vec::new();
        for page in pages {
            if planned.len() >= limit {
                break;
            }
            if self.pages.contains_key(&page) || self.failed.contains_key(&page) {
                continue;
            }
            if let Some(at) = self.inflight.get(&page) {
                if now.saturating_duration_since(*at) <= REQUEST_TIMEOUT {
                    continue;
                }
            }
            self.inflight.insert(page, now);
            planned.push(page);
        }
        planned
    }

    /// 收下提取结果。
    pub fn on_ready(&mut self, page: usize, text: Arc<PageText>) {
        self.inflight.remove(&page);
        self.failed.remove(&page);
        self.pages.insert(page, text);
    }

    /// 记录提取失败：只有确实有在飞请求时才标记，避免把渲染失败误记成文本失败。
    pub fn on_failed(&mut self, page: usize, now: Instant) {
        if self.inflight.remove(&page).is_none() {
            return;
        }
        self.failed.insert(page, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(content: &str) -> Arc<PageText> {
        let _ = content;
        Arc::new(PageText::default())
    }

    #[test]
    fn plan_requests_missing_pages_once() {
        let mut layer = TextLayer::new();
        let now = Instant::now();
        let planned = layer.plan(0..4, now, 8);
        assert_eq!(planned, vec![0, 1, 2, 3]);
        // 仍在超时窗口内：不重复请求
        assert!(layer.plan(0..4, now + REQUEST_TIMEOUT / 2, 8).is_empty());
        // 超时后允许重发
        let planned = layer.plan(0..2, now + REQUEST_TIMEOUT * 2, 8);
        assert_eq!(planned, vec![0, 1]);
    }

    #[test]
    fn plan_respects_limit_and_skips_settled_pages() {
        let mut layer = TextLayer::new();
        let now = Instant::now();
        layer.on_ready(0, text("hello"));
        let planned = layer.plan(0..10, now, 2);
        assert_eq!(planned, vec![1, 2]);
        // 已就绪的页不再请求
        assert!(layer.plan(std::iter::once(0), now, 1).is_empty());
        assert!(layer.get(0).is_some());
    }

    #[test]
    fn failed_pages_are_not_requested_again() {
        let mut layer = TextLayer::new();
        let now = Instant::now();
        // 先有在飞请求，再记录失败
        assert_eq!(layer.plan(std::iter::once(3), now, 1), vec![3]);
        layer.on_failed(3, now);
        assert!(!layer.pending());
        assert!(layer.plan(std::iter::once(3), now, 1).is_empty());
        // 没有在飞请求的失败事件不影响其他页
        layer.on_failed(9, now);
        assert_eq!(layer.plan(std::iter::once(9), now, 1), vec![9]);
    }
}
