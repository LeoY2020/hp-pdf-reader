//! 全文搜索：输入防抖、逐页命中汇总、命中导航与高亮数据。
//!
//! 数据流：命令栏文本 → [`Search::set_query`]（防抖） → [`Search::poll`] 到点后
//! 遍历所有已就绪的页面文本（`PageText::find`）→ 命中按「页升序 + 页内顺序」编号。
//! 文本层是异步就绪的，因此结果需要在文本到达后通过 [`Search::invalidate`] 重算（幂等）。

use std::time::{Duration, Instant};

use pdfcore::RectPt;

use super::text::TextLayer;

/// 输入防抖窗口（毫秒）。
pub const DEBOUNCE: Duration = Duration::from_millis(150);

/// 一个命中：所在页、高亮矩形（同一行已合并）与全文档顺序（0 起）。
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub page: usize,
    pub rects: Vec<RectPt>,
    pub order: usize,
}

impl SearchHit {
    /// 命中纵向中点（页内 pt），用于把命中滚动到可视区中部。
    pub fn mid_y(&self) -> f32 {
        let Some(first) = self.rects.first() else {
            return 0.0;
        };
        let top = self.rects.iter().fold(first.y, |acc, rect| acc.min(rect.y));
        let bottom = self
            .rects
            .iter()
            .fold(first.bottom(), |acc, rect| acc.max(rect.bottom()));
        (top + bottom) * 0.5
    }
}

/// 搜索状态机。
#[derive(Default)]
pub struct Search {
    /// 已生效的查询词（`hits` 对应它）。
    query: String,
    /// 输入框里的最新文本（等待防抖）。
    pending: String,
    /// 防抖起点。
    pending_since: Option<Instant>,
    /// 文本层变化：需要无条件重算。
    dirty: bool,
    hits: Vec<SearchHit>,
    /// 当前命中的下标。
    current: usize,
}

impl Search {
    pub fn new() -> Self {
        Self::default()
    }

    /// 更新查询词（每次输入 / 每帧同步都安全，内部只在变化时重设防抖）。
    pub fn set_query(&mut self, query: &str, now: Instant) {
        if self.pending == query {
            return;
        }
        self.pending = query.to_owned();
        // 清空查询不需要防抖，立刻生效。
        self.pending_since = Some(now);
        if self.pending.is_empty() {
            self.pending_since = None;
            self.dirty = true;
        }
    }

    /// 文本层变化（文本到达、换文档）：标记需要重算。
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// 关闭搜索：清空查询与高亮。
    pub fn clear(&mut self) {
        self.query.clear();
        self.pending.clear();
        self.pending_since = None;
        self.dirty = false;
        self.hits.clear();
        self.current = 0;
    }

    /// 是否需要遍历全部页面文本（有查询词时）。
    pub fn wants_texts(&self) -> bool {
        !self.pending.trim().is_empty() || self.is_active()
    }

    /// 是否有生效的查询词（用于决定是否绘制高亮）。
    pub fn is_active(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// 是否仍在等待防抖计时。
    pub fn is_pending(&self) -> bool {
        self.pending_since.is_some()
    }

    /// 推进防抖与重算；返回命中是否发生变化（变化时调用方需要跳转 / 重绘）。
    pub fn poll(&mut self, now: Instant, page_count: usize, texts: &TextLayer) -> bool {
        let due = self
            .pending_since
            .is_some_and(|at| now.saturating_duration_since(at) >= DEBOUNCE);
        if !due && !self.dirty {
            return false;
        }
        self.pending_since = None;
        self.dirty = false;
        let changed_query = self.pending != self.query;
        self.query = self.pending.clone();
        let hits = self.compute(page_count, texts);
        let changed = changed_query || hits != self.hits;
        self.hits = hits;
        if changed_query {
            self.current = 0;
        }
        self.current = self.current.min(self.hits.len().saturating_sub(1));
        changed
    }

    pub fn hits(&self) -> &[SearchHit] {
        &self.hits
    }

    /// 当前命中下标（无命中时为 `None`）。
    pub fn current_index(&self) -> Option<usize> {
        if self.hits.is_empty() {
            None
        } else {
            Some(self.current.min(self.hits.len() - 1))
        }
    }

    pub fn current_hit(&self) -> Option<&SearchHit> {
        self.current_index().and_then(|index| self.hits.get(index))
    }

    /// 命令栏 / 状态栏计数：`(当前序号 1 起（无命中为 0）, 总数)`。
    pub fn counter(&self) -> Option<(usize, usize)> {
        if !self.is_active() {
            return None;
        }
        Some((
            self.current_index().map_or(0, |index| index + 1),
            self.hits.len(),
        ))
    }

    /// 切换命中（`dir` 正为下一个），循环；返回是否有变化。
    pub fn step(&mut self, dir: i32) -> bool {
        if self.hits.is_empty() || dir == 0 {
            return false;
        }
        let len = self.hits.len() as isize;
        self.current = (self.current_index().unwrap_or(0) as isize + dir.signum() as isize)
            .rem_euclid(len) as usize;
        true
    }

    /// 计算命中：页升序 + 页内顺序，去重后重新编号。
    fn compute(&self, page_count: usize, texts: &TextLayer) -> Vec<SearchHit> {
        let mut hits = Vec::new();
        if !self.query.trim().is_empty() {
            for page in 0..page_count {
                let Some(text) = texts.get(page) else {
                    continue;
                };
                for rects in text.find(&self.query) {
                    hits.push(SearchHit {
                        page,
                        rects,
                        order: 0,
                    });
                }
            }
        }
        // 稳定排序保持页内顺序；同一页同一组矩形只保留一次。
        hits.sort_by_key(|hit| hit.page);
        hits.dedup_by(|a, b| a.page == b.page && a.rects == b.rects);
        for (index, hit) in hits.iter_mut().enumerate() {
            hit.order = index;
        }
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcore::{Glyph, PageText};
    use std::sync::Arc;

    /// 一页文本：单个单词按字符宽 10pt 排成一行。
    fn page(line: &str, top: f32) -> PageText {
        let glyphs = line
            .chars()
            .enumerate()
            .map(|(col, ch)| Glyph {
                ch,
                rect: RectPt::new(100.0 + col as f32 * 10.0, top, 10.0, 12.0),
            })
            .collect();
        PageText { glyphs }
    }

    fn layer(pages: &[(&str, f32)]) -> TextLayer {
        let mut layer = TextLayer::new();
        for (index, (line, top)) in pages.iter().enumerate() {
            layer.on_ready(index, Arc::new(page(line, *top)));
        }
        layer
    }

    #[test]
    fn hits_are_ordered_by_page_then_position() {
        let mut search = Search::new();
        let now = Instant::now();
        let texts = layer(&[("Page 1", 100.0), ("Page 2", 100.0), ("no hit", 100.0)]);
        search.set_query("page", now);
        assert!(search.poll(now + DEBOUNCE, 3, &texts));
        let hits = search.hits();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].page, 0);
        assert_eq!(hits[1].page, 1);
        assert_eq!(hits[0].order, 0);
        assert_eq!(hits[1].order, 1);
        // 每页一个合并矩形
        assert_eq!(hits[0].rects.len(), 1);
        assert_eq!(search.counter(), Some((1, 2)));
    }

    #[test]
    fn debounce_delays_recompute_until_window_elapses() {
        let mut search = Search::new();
        let now = Instant::now();
        let texts = layer(&[("Page 1", 100.0)]);
        search.set_query("Page", now);
        assert!(!search.poll(now, 1, &texts), "防抖窗口内不应计算");
        assert!(search.is_pending());
        assert!(search.hits().is_empty());
        assert!(search.poll(now + DEBOUNCE, 1, &texts));
        assert_eq!(search.hits().len(), 1);
        assert!(!search.is_pending());
    }

    #[test]
    fn empty_query_clears_hits_without_debounce() {
        let mut search = Search::new();
        let now = Instant::now();
        let texts = layer(&[("Page 1", 100.0)]);
        search.set_query("Page", now);
        search.poll(now + DEBOUNCE, 1, &texts);
        assert_eq!(search.hits().len(), 1);
        search.set_query("", now);
        assert!(search.poll(now, 1, &texts));
        assert!(search.hits().is_empty());
        assert_eq!(search.counter(), None);
        // 纯空白查询不产生命中
        search.set_query("   ", now);
        search.poll(now + DEBOUNCE, 1, &texts);
        assert!(search.hits().is_empty());
    }

    #[test]
    fn navigation_wraps_around() {
        let mut search = Search::new();
        let now = Instant::now();
        let texts = layer(&[("hit hit", 100.0), ("hit", 100.0)]);
        search.set_query("hit", now);
        search.poll(now + DEBOUNCE, 2, &texts);
        assert_eq!(search.hits().len(), 3);
        assert_eq!(search.counter(), Some((1, 3)));
        assert!(search.step(1));
        assert_eq!(search.counter(), Some((2, 3)));
        assert!(search.step(1));
        assert_eq!(search.counter(), Some((3, 3)));
        assert!(search.step(1), "最后一项再往后回到第一项");
        assert_eq!(search.counter(), Some((1, 3)));
        assert!(search.step(-1));
        assert_eq!(search.counter(), Some((3, 3)));
    }

    #[test]
    fn text_arrival_triggers_idempotent_recompute() {
        let mut search = Search::new();
        let now = Instant::now();
        let mut texts = TextLayer::new();
        texts.on_ready(0, Arc::new(page("Page 1", 100.0)));
        search.set_query("Page", now);
        search.poll(now + DEBOUNCE, 2, &texts);
        assert_eq!(search.hits().len(), 1, "第二页文本尚未就绪");
        // 第二页文本到达：重算后命中增加，且重复重算结果一致
        texts.on_ready(1, Arc::new(page("Page 2", 100.0)));
        search.invalidate();
        assert!(search.poll(now + DEBOUNCE, 2, &texts));
        assert_eq!(search.hits().len(), 2);
        search.invalidate();
        search.poll(now + DEBOUNCE * 2, 2, &texts);
        assert_eq!(search.hits().len(), 2, "重算必须幂等");
    }

    #[test]
    fn clear_resets_query_and_hits() {
        let mut search = Search::new();
        let now = Instant::now();
        let texts = layer(&[("Page 1", 100.0)]);
        search.set_query("Page", now);
        search.poll(now + DEBOUNCE, 1, &texts);
        assert!(search.is_active());
        search.clear();
        assert!(!search.is_active());
        assert!(search.hits().is_empty());
        assert_eq!(search.counter(), None);
        assert!(!search.wants_texts());
    }
}
