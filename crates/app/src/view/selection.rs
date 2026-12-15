//! 文本选择：拖选、双击选词、三击选整页、全选与选区文本提取。
//!
//! 坐标约定：所有输入坐标都是**页内 pt**（左上原点，显示坐标系），
//! 与 `PageText::glyphs[].rect` 一致，换算由 [`super::document::DocumentView`] 完成；
//! 选区按字符区间 `[start, end)` 存储，绘制时再交给 `PageText::selection_rects` 合并成行矩形。

use std::time::{Duration, Instant};

use pdfcore::{PageText, RectPt};

use super::text::TextLayer;

/// 连击判定窗口（毫秒）。
const MULTI_CLICK: Duration = Duration::from_millis(450);
/// 连击判定的光标容差（页内 pt）。
const MULTI_CLICK_SLOP: f32 = 4.0;

/// 一次按下的连击类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickKind {
    Single,
    Double,
    Triple,
}

/// 选区：页索引 + 字符区间（`anchor` 为按下点，`focus` 为当前拖动点，两者可反序）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Range {
    page: usize,
    anchor: usize,
    focus: usize,
}

impl Range {
    /// 规范化成 `start <= end`。
    fn ordered(&self) -> (usize, usize) {
        (self.anchor.min(self.focus), self.anchor.max(self.focus))
    }
}

/// 文本选择状态机。
#[derive(Default)]
pub struct Selection {
    /// 当前选区；`None` 表示没有选区。
    range: Option<Range>,
    /// 拖选起点：单击空白会清空选区，但仍允许从该点继续拖选。
    anchor: Option<Range>,
    /// 左键按下未抬起。
    dragging: bool,
    /// 连击记录（时刻、位置、次数）。
    last_click: Option<(Instant, (f32, f32), u8)>,
}

impl Selection {
    pub fn new() -> Self {
        Self::default()
    }

    /// 清除选区（点击空白、换文档、Esc）。
    pub fn clear(&mut self) {
        self.range = None;
        self.anchor = None;
        self.dragging = false;
    }

    /// 拖选 / 待拖选的目标页（用于移动时查找文本层）。
    pub fn drag_page(&self) -> Option<usize> {
        if !self.dragging {
            return None;
        }
        self.anchor
            .map(|range| range.page)
            .or_else(|| self.range.map(|range| range.page))
    }

    /// 选区区间 `(page, start, end)`，已规范化。
    pub fn range(&self) -> Option<(usize, usize, usize)> {
        self.range.map(|range| {
            let (start, end) = range.ordered();
            (range.page, start, end)
        })
    }

    /// 全选一页。
    pub fn select_all(&mut self, page: usize, text: &PageText) {
        self.last_click = None;
        self.dragging = false;
        self.range = if text.is_empty() {
            None
        } else {
            Some(Range {
                page,
                anchor: 0,
                focus: text.len(),
            })
        };
        self.anchor = self.range;
    }

    /// 按下：按连击次数建立选区，返回连击类型。
    pub fn press(
        &mut self,
        page: usize,
        text: &PageText,
        x: f32,
        y: f32,
        now: Instant,
    ) -> ClickKind {
        let clicks = self.click_count(x, y, now);
        let index = text.nearest_index(x, y);
        self.dragging = true;
        match clicks {
            ClickKind::Double => {
                let (start, end) = word_range(text, index);
                self.range = Some(Range {
                    page,
                    anchor: start,
                    focus: end,
                });
                self.anchor = self.range;
            }
            ClickKind::Triple => {
                self.range = if text.is_empty() {
                    None
                } else {
                    Some(Range {
                        page,
                        anchor: 0,
                        focus: text.len(),
                    })
                };
                self.anchor = self.range;
            }
            ClickKind::Single => {
                // 光标下没有字符 = 点在空白处：清除选区，但保留拖选起点。
                let hit = text.char_at(x, y).is_some();
                self.range = if hit {
                    Some(Range {
                        page,
                        anchor: index,
                        focus: index,
                    })
                } else {
                    None
                };
                self.anchor = Some(Range {
                    page,
                    anchor: index,
                    focus: index,
                });
            }
        }
        clicks
    }

    /// 拖动：更新焦点字符。
    pub fn drag(&mut self, text: &PageText, x: f32, y: f32) {
        let Some(anchor) = self.anchor else {
            return;
        };
        // 只支持页内选择：换页拖动时保持锚点所在页的区间。
        if let Some(range) = self.range {
            if range.page != anchor.page {
                return;
            }
        }
        let index = text.nearest_index(x, y);
        self.range = Some(Range {
            page: anchor.page,
            anchor: anchor.anchor,
            focus: index,
        });
    }

    /// 抬起：结束拖选。
    pub fn release(&mut self) {
        self.dragging = false;
        self.anchor = None;
    }

    /// 选区矩形（按页分组），已由 `PageText` 合并成行矩形。
    pub fn rects(&self, texts: &TextLayer) -> Vec<(usize, RectPt)> {
        let Some((page, start, end)) = self.range() else {
            return Vec::new();
        };
        if start == end {
            return Vec::new();
        }
        let Some(text) = texts.get(page) else {
            return Vec::new();
        };
        text.selection_rects(start, end)
            .into_iter()
            .map(|rect| (page, rect))
            .collect()
    }

    /// 选区文本；没有选区时返回 `None`。
    pub fn text(&self, texts: &TextLayer) -> Option<String> {
        let (page, start, end) = self.range()?;
        if start == end {
            return None;
        }
        let text = texts.get(page)?;
        Some(text.text_in(start, end))
    }

    /// 统计连击次数并记录本次点击。
    fn click_count(&mut self, x: f32, y: f32, now: Instant) -> ClickKind {
        let count = match self.last_click {
            Some((at, pos, times))
                if now.saturating_duration_since(at) <= MULTI_CLICK
                    && (pos.0 - x).abs() <= MULTI_CLICK_SLOP
                    && (pos.1 - y).abs() <= MULTI_CLICK_SLOP =>
            {
                (times + 1).min(3)
            }
            _ => 1,
        };
        self.last_click = Some((now, (x, y), count));
        match count {
            1 => ClickKind::Single,
            2 => ClickKind::Double,
            _ => ClickKind::Triple,
        }
    }
}

/// 单词区间：按空白与标点分词；`index` 落在分隔符上时只选中该字符。
pub fn word_range(text: &PageText, index: usize) -> (usize, usize) {
    let glyphs = &text.glyphs;
    if glyphs.is_empty() {
        return (0, 0);
    }
    let index = index.min(glyphs.len() - 1);
    if !is_word_char(glyphs[index].ch) {
        return (index, index + 1);
    }
    let mut start = index;
    while start > 0 && is_word_char(glyphs[start - 1].ch) {
        start -= 1;
    }
    let mut end = index + 1;
    while end < glyphs.len() && is_word_char(glyphs[end].ch) {
        end += 1;
    }
    (start, end)
}

/// 是否属于单词字符（字母 / 数字；CJK 汉字按 Unicode 归类为字母，整段算一个词）。
fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcore::Glyph;

    /// 构造一页文本：`lines` 中每个字符串为一行，字符宽 10pt、高 12pt、行距 20pt。
    fn page(lines: &[&str]) -> PageText {
        let mut glyphs = Vec::new();
        for (row, line) in lines.iter().enumerate() {
            for (col, ch) in line.chars().enumerate() {
                glyphs.push(Glyph {
                    ch,
                    rect: RectPt::new(
                        100.0 + col as f32 * 10.0,
                        100.0 + row as f32 * 20.0,
                        10.0,
                        12.0,
                    ),
                });
            }
        }
        PageText { glyphs }
    }

    fn layer(lines: &[&str]) -> TextLayer {
        let mut layer = TextLayer::new();
        layer.on_ready(0, std::sync::Arc::new(page(lines)));
        layer
    }

    #[test]
    fn word_range_splits_on_space_and_punctuation() {
        let text = page(&["Hello, world!"]);
        let glyphs: Vec<char> = text.glyphs.iter().map(|glyph| glyph.ch).collect();
        assert_eq!(glyphs[0], 'H');
        // "Hello" 为 0..5，逗号单独一个字符
        assert_eq!(word_range(&text, 2), (0, 5));
        assert_eq!(word_range(&text, 5), (5, 6));
        // "world" 从 7 开始（空格是 6）
        assert_eq!(word_range(&text, 8), (7, 12));
        assert_eq!(word_range(&text, 12), (12, 13));
        // 越界索引被裁剪
        assert_eq!(word_range(&text, 999), (12, 13));
        assert_eq!(word_range(&PageText::default(), 0), (0, 0));
    }

    #[test]
    fn single_click_on_text_starts_empty_selection_then_drag_extends() {
        let mut selection = Selection::new();
        let texts = layer(&["abcdef"]);
        let text = texts.get(0).unwrap().clone();
        let now = Instant::now();
        // 第一个字符中心 (105, 106)
        assert_eq!(
            selection.press(0, &text, 105.0, 106.0, now),
            ClickKind::Single
        );
        assert_eq!(selection.range(), Some((0, 0, 0)), "单击后应为零长度选区");
        selection.drag(&text, 145.0, 106.0);
        assert_eq!(selection.range(), Some((0, 0, 4)));
        selection.release();
        assert!(selection.drag_page().is_none());
    }

    #[test]
    fn click_on_blank_clears_selection() {
        let mut selection = Selection::new();
        let texts = layer(&["abcdef"]);
        let text = texts.get(0).unwrap().clone();
        let now = Instant::now();
        selection.select_all(0, &text);
        assert_eq!(selection.range(), Some((0, 0, 6)));
        // 点在页面下方很远处：光标下没有字符
        assert_eq!(
            selection.press(0, &text, 5000.0, 5000.0, now),
            ClickKind::Single
        );
        assert!(selection.range().is_none(), "点在空白处应清除选区");
    }

    #[test]
    fn double_click_selects_word_and_triple_selects_page() {
        let mut selection = Selection::new();
        let texts = layer(&["Hello, world!"]);
        let text = texts.get(0).unwrap().clone();
        let now = Instant::now();
        // 同一位置连点三次："wor" 所在位置 (100 + 8*10 + 5, 106)
        let x = 100.0 + 8.0 * 10.0 + 5.0;
        selection.press(0, &text, x, 106.0, now);
        assert_eq!(
            selection.press(0, &text, x, 106.0, now + Duration::from_millis(80)),
            ClickKind::Double
        );
        assert_eq!(selection.range(), Some((0, 7, 12)), "双击选中单词 world");
        assert_eq!(
            selection.press(0, &text, x, 106.0, now + Duration::from_millis(160)),
            ClickKind::Triple
        );
        assert_eq!(selection.range(), Some((0, 0, 13)), "三击选中整页");
    }

    #[test]
    fn selection_rects_and_text_follow_reversed_drag() {
        let mut selection = Selection::new();
        let texts = layer(&["abc", "def"]);
        let text = texts.get(0).unwrap().clone();
        let now = Instant::now();
        // 从第一行的 'a' 拖到第二行的 'e'：跨行选区
        selection.press(0, &text, 105.0, 106.0, now);
        selection.drag(&text, 115.0, 126.0);
        assert_eq!(selection.range(), Some((0, 0, 4)));
        assert_eq!(selection.text(&texts).as_deref(), Some("abc\nd"));
        let rects = selection.rects(&texts);
        assert_eq!(rects.len(), 2, "两行各一个合并矩形");
        assert_eq!(rects[0].0, 0);
    }
}
