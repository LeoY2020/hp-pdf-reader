//! 文本层：页面字符（glyph）、命中测试、选区矩形与搜索。
//!
//! `PageText` 本身是纯数据结构，命中测试 / 选区 / 搜索全部是纯逻辑，便于单元测试；
//! 只有 [`extract`] 需要调用 PDFium。

use pdfium_render::prelude::{PdfPage, PdfPageRenderRotation};

use crate::layout::RectPt;
use crate::{PdfError, Result};

/// 单个字符及其包围盒。
///
/// `rect` 使用页面**显示**坐标系：单位 pt，原点在页面左上角，y 轴向下，
/// 且已经折算页面固有旋转，可直接与渲染出的位图坐标（按缩放换算后）比对。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Glyph {
    pub ch: char,
    pub rect: RectPt,
}

/// 一页的文本层，`glyphs` 按阅读顺序（PDF 中的绘制顺序）排列。
#[derive(Clone, Debug, Default)]
pub struct PageText {
    pub glyphs: Vec<Glyph>,
}

impl PageText {
    /// 页面中的字符数。
    pub fn len(&self) -> usize {
        self.glyphs.len()
    }

    /// 文本层是否为空（扫描件等无文本页面）。
    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    /// 命中测试：返回 (x, y) 命中的字符索引（带 1pt 容差，取离中心最近者）。
    pub fn char_at(&self, x: f32, y: f32) -> Option<usize> {
        const TOLERANCE: f32 = 1.0;

        let mut best: Option<(usize, f32)> = None;

        for (index, glyph) in self.glyphs.iter().enumerate() {
            let rect = RectPt::new(
                glyph.rect.x - TOLERANCE,
                glyph.rect.y - TOLERANCE,
                glyph.rect.w + TOLERANCE * 2.0,
                glyph.rect.h + TOLERANCE * 2.0,
            );

            if rect.contains(x, y) {
                let distance = distance_squared(&glyph.rect, x, y);

                if best.is_none_or(|(_, best_distance)| distance < best_distance) {
                    best = Some((index, distance));
                }
            }
        }

        best.map(|(index, _)| index)
    }

    /// 拖选落点：返回离 (x, y) 最近的字符索引；文本层为空时返回 0。
    pub fn nearest_index(&self, x: f32, y: f32) -> usize {
        let mut best: Option<(usize, f32)> = None;

        for (index, glyph) in self.glyphs.iter().enumerate() {
            let distance = distance_squared(&glyph.rect, x, y);

            if best.is_none_or(|(_, best_distance)| distance < best_distance) {
                best = Some((index, distance));
            }
        }

        best.map(|(index, _)| index).unwrap_or(0)
    }

    /// 选区矩形：把 `[start, end)` 区间内同一行的字符合并成整行矩形，减少绘制批次。
    pub fn selection_rects(&self, start: usize, end: usize) -> Vec<RectPt> {
        let (start, end) = self.clamp_range(start, end);
        self.merge_runs(start..end)
    }

    /// 按阅读顺序取出 `[start, end)` 区间的文本，跨行时插入换行符。
    pub fn text_in(&self, start: usize, end: usize) -> String {
        let (start, end) = self.clamp_range(start, end);

        let mut text = String::new();
        let mut previous: Option<RectPt> = None;

        for glyph in &self.glyphs[start..end] {
            if let Some(prev) = previous {
                if !same_line(&prev, &glyph.rect) {
                    text.push('\n');
                }
            }

            text.push(glyph.ch);
            previous = Some(glyph.rect);
        }

        text
    }

    /// 大小写不敏感、忽略空白差异的搜索。
    ///
    /// 每个命中返回该命中覆盖的矩形列表（同一行已合并），可直接用于高亮绘制。
    pub fn find(&self, query: &str) -> Vec<Vec<RectPt>> {
        let needle: Vec<char> = fold_chars(query.chars());

        if needle.is_empty() {
            return Vec::new();
        }

        // 只保留非空白字符参与比较，从而忽略断行、多余空格等差异。
        let haystack: Vec<(usize, char)> = self
            .glyphs
            .iter()
            .enumerate()
            .filter(|(_, glyph)| !glyph.ch.is_whitespace())
            .map(|(index, glyph)| (index, fold_char(glyph.ch)))
            .collect();

        let mut hits = Vec::new();
        let mut cursor = 0;

        while cursor + needle.len() <= haystack.len() {
            let matched = haystack[cursor..cursor + needle.len()]
                .iter()
                .zip(needle.iter())
                .all(|((_, ch), wanted)| ch == wanted);

            if matched {
                let indices: Vec<usize> = haystack[cursor..cursor + needle.len()]
                    .iter()
                    .map(|(index, _)| *index)
                    .collect();

                hits.push(self.merge_runs(indices.into_iter()));
                cursor += needle.len();
            } else {
                cursor += 1;
            }
        }

        hits
    }

    /// 把区间规范化为 `start <= end` 并裁剪到有效范围。
    fn clamp_range(&self, start: usize, end: usize) -> (usize, usize) {
        let len = self.glyphs.len();
        let (a, b) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };

        (a.min(len), b.min(len))
    }

    /// 把一组字符索引合并成若干整行矩形。
    fn merge_runs<I: Iterator<Item = usize>>(&self, indices: I) -> Vec<RectPt> {
        let mut rects: Vec<RectPt> = Vec::new();
        let mut previous: Option<RectPt> = None;

        for index in indices {
            let Some(glyph) = self.glyphs.get(index) else {
                continue;
            };

            let rect = glyph.rect;

            let can_merge = match (rects.last().copied(), previous) {
                (Some(_), Some(prev)) => {
                    same_line(&prev, &rect)
                        && horizontal_gap(&prev, &rect) <= rect.h.max(1.0) * 0.35
                }
                _ => false,
            };

            if can_merge {
                if let Some(last) = rects.last_mut() {
                    *last = union(last, &rect);
                }
            } else {
                rects.push(rect);
            }

            previous = Some(rect);
        }

        rects
    }
}

/// 从 PDFium 页面提取文本层（由 worker 调用）。
pub(crate) fn extract(page: &PdfPage<'_>) -> Result<PageText> {
    let page_width = page.width().value;
    let page_height = page.height().value;
    let rotation = page.rotation().unwrap_or(PdfPageRenderRotation::None);

    let text_page = page
        .text()
        .map_err(|err| PdfError::RenderFailed(format!("无法加载文本层: {err}")))?;

    let chars = text_page.chars();
    let mut glyphs = Vec::with_capacity(chars.len());

    for character in chars.iter() {
        let Some(ch) = character.unicode_char() else {
            continue;
        };

        // 控制字符没有可见宽度，换行由行几何推断，因此直接跳过。
        if ch.is_control() {
            continue;
        }

        // 优先取整个字符格（loose box），它比字形轮廓（tight box）更适合选区绘制。
        let Ok(bounds) = character
            .loose_bounds()
            .or_else(|_| character.tight_bounds())
        else {
            continue;
        };

        // PDF 坐标系原点在左下角，这里翻转到左上角。
        let left = bounds.left().value;
        let right = bounds.right().value;
        let top = page_height - bounds.top().value;
        let bottom = page_height - bounds.bottom().value;

        let (left, right) = (left.min(right), left.max(right));
        let (top, bottom) = (top.min(bottom), top.max(bottom));

        let rect = RectPt::new(left, top, right - left, bottom - top);
        let rect = rotate_rect(rect, rotation, page_width, page_height);

        glyphs.push(Glyph { ch, rect });
    }

    Ok(PageText { glyphs })
}

/// 把未旋转坐标系中的矩形映射到显示坐标系（顺时针旋转 /Rotate 后的结果）。
fn rotate_rect(
    rect: RectPt,
    rotation: PdfPageRenderRotation,
    page_width: f32,
    page_height: f32,
) -> RectPt {
    let map = |x: f32, y: f32| -> (f32, f32) {
        match rotation {
            PdfPageRenderRotation::None => (x, y),
            PdfPageRenderRotation::Degrees90 => (page_height - y, x),
            PdfPageRenderRotation::Degrees180 => (page_width - x, page_height - y),
            PdfPageRenderRotation::Degrees270 => (y, page_width - x),
        }
    };

    let (x0, y0) = map(rect.x, rect.y);
    let (x1, y1) = map(rect.right(), rect.bottom());

    RectPt::new(x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs())
}

/// 两个字符是否位于同一行（垂直投影重叠超过较矮者的一半）。
fn same_line(a: &RectPt, b: &RectPt) -> bool {
    let overlap = (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0);
    let min_height = a.h.min(b.h).max(0.1);

    overlap >= min_height * 0.5
}

/// 两个字符在水平方向上的间隙（重叠时为 0）。
fn horizontal_gap(a: &RectPt, b: &RectPt) -> f32 {
    if b.x >= a.right() {
        b.x - a.right()
    } else if a.x >= b.right() {
        a.x - b.right()
    } else {
        0.0
    }
}

/// 两个矩形的并集。
fn union(a: &RectPt, b: &RectPt) -> RectPt {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());

    RectPt::new(x, y, right - x, bottom - y)
}

/// 到字符矩形中心点的距离平方。
fn distance_squared(rect: &RectPt, x: f32, y: f32) -> f32 {
    let cx = rect.x + rect.w * 0.5;
    let cy = rect.y + rect.h * 0.5;
    let dx = cx - x;
    let dy = cy - y;

    dx * dx + dy * dy
}

/// 单个字符的大小写折叠；无法折叠成单字符时保留原字符。
fn fold_char(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

/// 字符串的大小写折叠，同时丢弃空白字符。
fn fold_chars(chars: impl Iterator<Item = char>) -> Vec<char> {
    chars
        .filter(|ch| !ch.is_whitespace())
        .map(fold_char)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 按行构造测试用文本层：每行字符宽 10pt、高 12pt，行距 8pt。
    fn sample() -> PageText {
        let mut glyphs = Vec::new();

        for (row, line) in ["Hello", "world"].iter().enumerate() {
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

    #[test]
    fn char_at_finds_glyph_under_point() {
        let text = sample();

        // 'H' 的矩形为 (100..110, 100..112)。
        assert_eq!(text.char_at(105.0, 106.0), Some(0));
        assert_eq!(text.char_at(115.0, 106.0), Some(1));
        assert_eq!(text.char_at(1000.0, 1000.0), None);
    }

    #[test]
    fn nearest_index_returns_closest_glyph() {
        let text = sample();

        assert_eq!(text.nearest_index(101.0, 101.0), 0);
        assert_eq!(text.nearest_index(1000.0, 100.0), 4);
        assert_eq!(PageText::default().nearest_index(0.0, 0.0), 0);
    }

    #[test]
    fn selection_rects_merges_within_a_line() {
        let text = sample();

        let first_line = text.selection_rects(0, 5);
        assert_eq!(first_line.len(), 1);
        assert_eq!(first_line[0], RectPt::new(100.0, 100.0, 50.0, 12.0));

        let both_lines = text.selection_rects(0, 10);
        assert_eq!(both_lines.len(), 2);
        assert_eq!(both_lines[1], RectPt::new(100.0, 120.0, 50.0, 12.0));
    }

    #[test]
    fn selection_rects_normalizes_reversed_range() {
        let text = sample();
        assert_eq!(text.selection_rects(5, 0), text.selection_rects(0, 5));
    }

    #[test]
    fn text_in_inserts_newline_between_lines() {
        let text = sample();

        assert_eq!(text.text_in(0, 5), "Hello");
        assert_eq!(text.text_in(0, 10), "Hello\nworld");
        assert_eq!(text.text_in(0, 100), "Hello\nworld");
    }

    #[test]
    fn find_is_case_insensitive_and_groups_rects() {
        let text = sample();

        let hits = text.find("WORLD");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0], vec![RectPt::new(100.0, 120.0, 50.0, 12.0)]);

        let hits = text.find("lo wo");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].len(), 2);

        assert!(text.find("xyz").is_empty());
        assert!(text.find("   ").is_empty());
    }

    #[test]
    fn find_keeps_non_overlapping_hits() {
        let glyphs = "aaa"
            .chars()
            .enumerate()
            .map(|(index, ch)| Glyph {
                ch,
                rect: RectPt::new(10.0 + index as f32 * 10.0, 0.0, 10.0, 10.0),
            })
            .collect();

        let text = PageText { glyphs };

        assert_eq!(text.find("aa").len(), 1);
    }
}
