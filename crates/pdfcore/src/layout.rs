//! 纯计算型布局逻辑（不依赖 PDFium，便于单元测试）。

use crate::PageSize;

/// 矩形，左上角原点，单位 pt。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RectPt {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectPt {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x <= self.right() && y >= self.y && y <= self.bottom()
    }

    pub fn intersects(&self, other: &RectPt) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    pub fn intersect(&self, other: &RectPt) -> RectPt {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let r = self.right().min(other.right());
        let b = self.bottom().min(other.bottom());
        RectPt::new(x, y, (r - x).max(0.0), (b - y).max(0.0))
    }
}

/// 连续滚动页面的布局：页间距 + 上下留白，页面水平居中。
#[derive(Clone, Copy, Debug)]
pub struct ScrollLayout {
    pub gap: f32,
    pub margin: f32,
}

impl Default for ScrollLayout {
    fn default() -> Self {
        Self {
            gap: 12.0,
            margin: 16.0,
        }
    }
}

impl ScrollLayout {
    /// 内容总高度（未乘缩放）。
    pub fn total_height(&self, pages: &[PageSize]) -> f32 {
        let sum: f32 = pages.iter().map(|p| p.height).sum();
        self.margin * 2.0 + sum + self.gap * (pages.len().saturating_sub(1) as f32)
    }

    /// 第 `idx` 页在内容坐标系中的矩形（未乘缩放，原点为内容左上角）。
    pub fn page_origin_y(&self, pages: &[PageSize], idx: usize) -> f32 {
        let mut y = self.margin;
        for page in pages.iter().take(idx) {
            y += page.height + self.gap;
        }
        y
    }

    /// 第 `idx` 页矩形（未乘缩放）。
    pub fn page_rect(&self, pages: &[PageSize], idx: usize, viewport_w: f32) -> RectPt {
        let pages_w = pages
            .iter()
            .map(|p| p.width)
            .fold(0.0_f32, f32::max);
        let offset_x = ((viewport_w - pages_w) * 0.5).max(0.0);
        RectPt::new(
            offset_x,
            self.page_origin_y(pages, idx),
            pages[idx].width,
            pages[idx].height,
        )
    }

    /// 命中测试：内容坐标 (x, y) 所在的页面索引。
    pub fn page_at_point(&self, pages: &[PageSize], y: f32) -> Option<usize> {
        let mut cursor = self.margin;
        for (i, page) in pages.iter().enumerate() {
            if y >= cursor - self.gap * 0.5 && y <= cursor + page.height + self.gap * 0.5 {
                return Some(i);
            }
            cursor += page.height + self.gap;
        }
        None
    }
}

/// 缩放分级：把任意倍率吸附到 1.25 的幂次，避免缩放抖动导致反复重渲染。
pub fn scale_bucket(scale: f32) -> f32 {
    if scale <= 0.0 {
        return 1.0;
    }
    let step = 1.25_f32;
    let exp = (scale.ln() / step.ln()).ceil();
    let bucket = step.powf(exp);
    // 与设备像素比相关的最小值限制由渲染层处理
    bucket.clamp(0.125, 16.0)
}

/// 适应宽度模式下的缩放倍率。
pub fn fit_width_scale(page_width_pt: f32, viewport_w_px: f32, dpi_scale: f32) -> f32 {
    if page_width_pt <= 0.0 || viewport_w_px <= 0.0 || dpi_scale <= 0.0 {
        return 1.0;
    }
    (viewport_w_px / dpi_scale) / page_width_pt
}

/// 适应页面模式下的缩放倍率。
pub fn fit_page_scale(
    page_w_pt: f32,
    page_h_pt: f32,
    viewport_w_px: f32,
    viewport_h_px: f32,
    dpi_scale: f32,
) -> f32 {
    if page_w_pt <= 0.0 || page_h_pt <= 0.0 {
        return 1.0;
    }
    let s = fit_width_scale(page_w_pt, viewport_w_px, dpi_scale);
    let v = (viewport_h_px / dpi_scale) / page_h_pt;
    s.min(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages() -> Vec<PageSize> {
        vec![
            PageSize {
                width: 600.0,
                height: 800.0,
            },
            PageSize {
                width: 600.0,
                height: 800.0,
            },
            PageSize {
                width: 400.0,
                height: 500.0,
            },
        ]
    }

    #[test]
    fn total_height_includes_margins_and_gaps() {
        let l = ScrollLayout {
            gap: 10.0,
            margin: 20.0,
        };
        assert_eq!(l.total_height(&pages()), 20.0 * 2.0 + 2100.0 + 10.0 * 2.0);
    }

    #[test]
    fn page_origin_accumulates() {
        let l = ScrollLayout {
            gap: 10.0,
            margin: 20.0,
        };
        assert_eq!(l.page_origin_y(&pages(), 0), 20.0);
        assert_eq!(l.page_origin_y(&pages(), 1), 830.0);
        assert_eq!(l.page_origin_y(&pages(), 2), 1640.0);
    }

    #[test]
    fn page_rect_centers_horizontally() {
        let l = ScrollLayout {
            gap: 10.0,
            margin: 20.0,
        };
        let r = l.page_rect(&pages(), 2, 1000.0);
        assert_eq!(r.w, 400.0);
        assert_eq!(r.x, 300.0);
    }

    #[test]
    fn page_at_point_hits_correct_page() {
        let l = ScrollLayout {
            gap: 10.0,
            margin: 20.0,
        };
        assert_eq!(l.page_at_point(&pages(), 100.0), Some(0));
        assert_eq!(l.page_at_point(&pages(), 900.0), Some(1));
        assert_eq!(l.page_at_point(&pages(), 1700.0), Some(2));
        assert_eq!(l.page_at_point(&pages(), 5000.0), None);
    }

    #[test]
    fn scale_bucket_is_monotonic_and_snapped() {
        let a = scale_bucket(1.0);
        let b = scale_bucket(1.3);
        assert!(b >= a);
        assert!((scale_bucket(1.0) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn fit_width_matches_viewport() {
        let s = fit_width_scale(600.0, 1200.0, 2.0);
        assert!((s - 1.0).abs() < 1e-5);
    }

    #[test]
    fn rect_intersection_clamps() {
        let a = RectPt::new(0.0, 0.0, 10.0, 10.0);
        let b = RectPt::new(5.0, 5.0, 10.0, 10.0);
        let i = a.intersect(&b);
        assert_eq!(i, RectPt::new(5.0, 5.0, 5.0, 5.0));
    }
}
