//! Continuous vertical page layout: pages stacked top to bottom (single or two-page spreads),
//! centred horizontally.

use std::ops::Range;

/// The smallest zoom [`PageLayout::fit_width_zoom`] and [`PageLayout::fit_page_zoom`] return, so a tiny
/// view never yields a zero zoom.
const MIN_FIT_ZOOM: f64 = 0.05;

/// How pages are arranged in rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SpreadMode {
    /// One page per row, centred horizontally (the default).
    #[default]
    Single,
    /// Two pages side-by-side per row: `(0, 1), (2, 3), …`.
    Facing,
    /// First page alone as a cover row, then two pages side-by-side: `(0), (1, 2), (3, 4), …`.
    FacingCover,
}

/// Continuous vertical layout. Zoom 1.0 = 1 bp per logical pixel; gap between pages in logical px.
///
/// All view coordinates are document coordinates in logical pixels (before scrolling): rows are
/// stacked top to bottom with `gap` between them and a `gap` margin above the first and below the last
/// row. Horizontally each row is centred in `max(view_width, content width)`, with `gap` separating
/// the two pages of a spread row and a `gap` margin on each outer side. The gap does not scale with
/// zoom.
///
/// Page indices are 0-based. Page coordinates are PDF big points with the origin at the page's
/// top-left corner and y growing downward (the SyncTeX convention).
#[derive(Clone, Debug)]
pub struct PageLayout {
    sizes: Vec<(f64, f64)>,
    gap: f64,
    spread: SpreadMode,
    /// Prefix sums of row heights in bp: `row_heights_before[r]` is the total height of rows `0..r`.
    row_heights_before: Vec<f64>,
    /// Maximum width in bp among single-page rows (`0.0` if there are none).
    max_single_width: f64,
    /// Maximum combined width `(left + right)` in bp among two-page rows (`0.0` if there are none).
    max_pair_width: f64,
    has_pair_row: bool,
    max_height: f64,
}

/// Scroll anchor that survives reloads: page and fraction of the page height at the viewport top, plus x.
///
/// `frac` is negative when the viewport top lies in the gap above `page`. `x` is the horizontal scroll
/// offset, carried unchanged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    pub page: u32,
    pub frac: f64,
    pub x: f64,
}

impl PageLayout {
    /// Creates a single-page layout for pages of the given `(width, height)` in bp. A negative gap
    /// is treated as 0.
    pub fn new(sizes: Vec<(f64, f64)>, gap: f64) -> Self {
        Self::with_spread(sizes, gap, SpreadMode::Single)
    }

    /// Creates a layout with the given [`SpreadMode`]. A negative gap is treated as 0.
    pub fn with_spread(sizes: Vec<(f64, f64)>, gap: f64, spread: SpreadMode) -> Self {
        let mut layout = Self {
            sizes,
            gap: gap.max(0.0),
            spread,
            row_heights_before: Vec::new(),
            max_single_width: 0.0,
            max_pair_width: 0.0,
            has_pair_row: false,
            max_height: 0.0,
        };
        layout.rebuild_rows();
        layout
    }

    /// Current spread mode.
    pub fn spread(&self) -> SpreadMode {
        self.spread
    }

    /// Switches the spread mode and recomputes row geometry.
    pub fn set_spread(&mut self, spread: SpreadMode) {
        if self.spread != spread {
            self.spread = spread;
            self.rebuild_rows();
        }
    }

    /// The contiguous 0-based page range sharing `page`'s row (clamped when past the end; empty
    /// for an empty layout).
    pub fn spread_pages(&self, page: u32) -> Range<u32> {
        let Some(i) = self.clamp_page(page) else {
            return 0..0;
        };
        let (left, right) = self.row_pages(self.row_of(i));
        let end = right.map_or(left + 1, |r| r + 1);
        left as u32..end as u32
    }

    fn rebuild_rows(&mut self) {
        let rows = self.row_count();
        self.row_heights_before.clear();
        self.row_heights_before.reserve(rows + 1);
        let mut total = 0.0;
        let mut max_single_width = 0.0f64;
        let mut max_pair_width = 0.0f64;
        let mut has_pair_row = false;
        let mut max_height = 0.0f64;
        self.row_heights_before.push(total);
        for r in 0..rows {
            let (left, right) = self.row_pages(r);
            let (lw, lh) = self.sizes[left];
            let row_h = match right {
                Some(ri) => {
                    let (rw, rh) = self.sizes[ri];
                    has_pair_row = true;
                    max_pair_width = max_pair_width.max(lw + rw);
                    lh.max(rh)
                }
                None => {
                    max_single_width = max_single_width.max(lw);
                    lh
                }
            };
            max_height = max_height.max(row_h);
            total += row_h;
            self.row_heights_before.push(total);
        }
        self.max_single_width = max_single_width;
        self.max_pair_width = max_pair_width;
        self.has_pair_row = has_pair_row;
        self.max_height = max_height;
    }

    /// Number of pages.
    pub fn page_count(&self) -> u32 {
        self.sizes.len() as u32
    }

    /// Size of `page` in bp, or `None` if it does not exist.
    pub fn page_size(&self, page: u32) -> Option<(f64, f64)> {
        self.sizes.get(page as usize).copied()
    }

    /// The sizes of every page in bp.
    pub fn sizes(&self) -> &[(f64, f64)] {
        &self.sizes
    }

    /// Width and height of the whole document in logical px, margins included.
    pub fn content_size(&self, zoom: f64) -> (f64, f64) {
        let rows = self.row_count();
        let single_w = self.max_single_width * zoom + 2.0 * self.gap;
        let width = if self.has_pair_row {
            let pair_w = self.max_pair_width * zoom + 3.0 * self.gap;
            pair_w.max(single_w)
        } else {
            single_w
        };
        (
            width,
            self.row_heights_before[rows] * zoom + (rows as f64 + 1.0) * self.gap,
        )
    }

    /// `(x, y, width, height)` of `page` in logical px. A page past the end is clamped to the last page;
    /// an empty layout yields an empty rectangle.
    pub fn page_rect(&self, page: u32, zoom: f64, view_width: f64) -> (f64, f64, f64, f64) {
        let Some(i) = self.clamp_page(page) else {
            return (0.0, 0.0, 0.0, 0.0);
        };
        let r = self.row_of(i);
        let (left, right) = self.row_pages(r);
        let (w, h) = self.sizes[i];
        let (w, h) = (w * zoom, h * zoom);
        let span = view_width.max(self.content_size(zoom).0);
        let y = self.row_top(r, zoom);
        let x = match right {
            None => (span - w) / 2.0,
            Some(ri) => {
                let lw = self.sizes[left].0 * zoom;
                let rw = self.sizes[ri].0 * zoom;
                let row_w = lw + self.gap + rw;
                let row_x = (span - row_w) / 2.0;
                if i == left {
                    row_x
                } else {
                    row_x + lw + self.gap
                }
            }
        };
        (x, y, w, h)
    }

    /// Pages whose rows intersect the vertical span `[y0, y1)` (empty when `y1 <= y0`).
    pub fn visible(&self, y0: f64, y1: f64, zoom: f64) -> Range<u32> {
        let rows = self.row_count();
        if rows == 0 {
            return 0..0;
        }
        let first_row = partition_point(rows, |r| self.row_bottom(r, zoom) <= y0);
        let end_row = if y1 > y0 {
            partition_point(rows, |r| self.row_top(r, zoom) < y1).max(first_row)
        } else {
            first_row
        };
        let first_page = if first_row < rows {
            self.row_pages(first_row).0
        } else {
            self.sizes.len()
        };
        let end_page = if end_row < rows {
            self.row_pages(end_row).0
        } else {
            self.sizes.len()
        };
        first_page as u32..end_page as u32
    }

    /// Converts a point on `page` (bp, top-left origin) to document coordinates in logical px.
    pub fn to_view(
        &self,
        page: u32,
        x_bp: f64,
        y_bp: f64,
        zoom: f64,
        view_width: f64,
    ) -> (f64, f64) {
        let (x, y, _, _) = self.page_rect(page, zoom, view_width);
        (x + x_bp * zoom, y + y_bp * zoom)
    }

    /// Converts a point in document coordinates to `(page, x_bp, y_bp)`, or `None` if the point is not on
    /// a page (in a gap or margin). Page edges are inclusive.
    pub fn to_page(&self, x: f64, y: f64, zoom: f64, view_width: f64) -> Option<(u32, f64, f64)> {
        let rows = self.row_count();
        if rows == 0 || zoom <= 0.0 {
            return None;
        }
        let r = partition_point(rows, |r| self.row_bottom(r, zoom) < y);
        if r == rows {
            return None;
        }
        let (left, right) = self.row_pages(r);
        for i in [Some(left), right].into_iter().flatten() {
            let (px, py, pw, ph) = self.page_rect(i as u32, zoom, view_width);
            if y >= py && y <= py + ph && x >= px && x <= px + pw {
                return Some((i as u32, (x - px) / zoom, (y - py) / zoom));
            }
        }
        None
    }

    /// The anchor for a viewport whose top edge is at `y` and whose horizontal scroll offset is `x`.
    ///
    /// The anchor page is the first page of the first row whose bottom edge lies below `y` (the
    /// last row when `y` is past the end).
    pub fn anchor_at(&self, y: f64, x: f64, zoom: f64) -> Anchor {
        let rows = self.row_count();
        if rows == 0 {
            return Anchor {
                page: 0,
                frac: 0.0,
                x,
            };
        }
        let r = partition_point(rows, |r| self.row_bottom(r, zoom) <= y).min(rows - 1);
        let page = self.row_pages(r).0;
        let h = self.row_height(r) * zoom;
        let frac = if h > 0.0 {
            (y - self.row_top(r, zoom)) / h
        } else {
            0.0
        };
        Anchor {
            page: page as u32,
            frac,
            x,
        }
    }

    /// The viewport top for `a` in this layout. Clamps the page to the new page count and the result to
    /// `[0, content height]`.
    pub fn y_for_anchor(&self, a: Anchor, zoom: f64) -> f64 {
        let Some(i) = self.clamp_page(a.page) else {
            return 0.0;
        };
        let r = self.row_of(i);
        let y = self.row_top(r, zoom) + a.frac * self.row_height(r) * zoom;
        y.clamp(0.0, self.content_size(zoom).1)
    }

    /// The zoom at which the widest row plus its margins exactly fills `view_width` (1.0 when there
    /// are no pages; never below 0.05).
    pub fn fit_width_zoom(&self, view_width: f64) -> f64 {
        if self.sizes.is_empty() {
            return 1.0;
        }
        let mut zoom = f64::INFINITY;
        if self.max_single_width > 0.0 {
            zoom = zoom.min((view_width - 2.0 * self.gap) / self.max_single_width);
        }
        if self.has_pair_row && self.max_pair_width > 0.0 {
            zoom = zoom.min((view_width - 3.0 * self.gap) / self.max_pair_width);
        }
        if !zoom.is_finite() {
            return 1.0;
        }
        zoom.max(MIN_FIT_ZOOM)
    }

    /// The largest zoom at which every row, with the gaps above and below it, fits a view of
    /// `view_width` × `view_height`: at most [`PageLayout::fit_width_zoom`], and the tallest row
    /// fills the height (1.0 when there are no pages; never below 0.05).
    pub fn fit_page_zoom(&self, view_width: f64, view_height: f64) -> f64 {
        let width = self.fit_width_zoom(view_width);
        if self.max_height <= 0.0 {
            return width;
        }
        ((view_height - 2.0 * self.gap) / self.max_height)
            .min(width)
            .max(MIN_FIT_ZOOM)
    }

    fn clamp_page(&self, page: u32) -> Option<usize> {
        let n = self.sizes.len();
        (n > 0).then(|| (page as usize).min(n - 1))
    }

    fn row_count(&self) -> usize {
        let n = self.sizes.len();
        match self.spread {
            SpreadMode::Single => n,
            SpreadMode::Facing => n.div_ceil(2),
            SpreadMode::FacingCover => {
                if n == 0 {
                    0
                } else {
                    1 + (n - 1).div_ceil(2)
                }
            }
        }
    }

    fn row_of(&self, page: usize) -> usize {
        match self.spread {
            SpreadMode::Single => page,
            SpreadMode::Facing => page / 2,
            SpreadMode::FacingCover => page.div_ceil(2),
        }
    }

    fn row_pages(&self, row: usize) -> (usize, Option<usize>) {
        let n = self.sizes.len();
        match self.spread {
            SpreadMode::Single => (row, None),
            SpreadMode::Facing => {
                let left = row * 2;
                let right = (left + 1 < n).then_some(left + 1);
                (left, right)
            }
            SpreadMode::FacingCover => {
                if row == 0 {
                    (0, None)
                } else {
                    let left = row * 2 - 1;
                    let right = (left + 1 < n).then_some(left + 1);
                    (left, right)
                }
            }
        }
    }

    fn row_height(&self, r: usize) -> f64 {
        self.row_heights_before[r + 1] - self.row_heights_before[r]
    }

    fn row_top(&self, r: usize, zoom: f64) -> f64 {
        self.gap * (r as f64 + 1.0) + self.row_heights_before[r] * zoom
    }

    fn row_bottom(&self, r: usize, zoom: f64) -> f64 {
        self.gap * (r as f64 + 1.0) + self.row_heights_before[r + 1] * zoom
    }
}

/// The first index in `0..n` for which `pred` is false, given that `pred` is true for a prefix.
fn partition_point(n: usize, pred: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const LETTER: (f64, f64) = (612.0, 792.0);

    fn letters(n: usize) -> PageLayout {
        PageLayout::new(vec![LETTER; n], 10.0)
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1.0)
    }

    #[test]
    fn rects_stack_with_gaps_and_centre() {
        let l = letters(3);
        assert_eq!(l.page_count(), 3);
        assert_eq!(l.content_size(1.0), (632.0, 3.0 * 792.0 + 40.0));
        assert_eq!(l.page_rect(0, 1.0, 1000.0), (194.0, 10.0, 612.0, 792.0));
        assert_eq!(l.page_rect(1, 1.0, 1000.0), (194.0, 812.0, 612.0, 792.0));
        assert_eq!(l.page_rect(2, 2.0, 1000.0).1, 30.0 + 4.0 * 792.0);
        // A view narrower than the content scrolls horizontally: the page sits at the left margin.
        assert_eq!(l.page_rect(0, 1.0, 300.0).0, 10.0);
        // Past-the-end pages clamp to the last page.
        assert_eq!(l.page_rect(7, 1.0, 1000.0), l.page_rect(2, 1.0, 1000.0));
    }

    #[test]
    fn mixed_sizes_centre_in_content_width() {
        let l = PageLayout::new(vec![LETTER, (792.0, 612.0)], 0.0);
        assert_eq!(l.content_size(1.0), (792.0, 792.0 + 612.0));
        assert_eq!(l.page_rect(0, 1.0, 100.0), (90.0, 0.0, 612.0, 792.0));
        assert_eq!(l.page_rect(1, 1.0, 100.0), (0.0, 792.0, 792.0, 612.0));
        assert_eq!(l.page_size(1), Some((792.0, 612.0)));
        assert_eq!(l.page_size(2), None);
    }

    #[test]
    fn visible_ranges() {
        let l = letters(5);
        assert_eq!(l.visible(0.0, 5.0, 1.0), 0..0);
        assert_eq!(l.visible(0.0, 11.0, 1.0), 0..1);
        assert_eq!(l.visible(0.0, 900.0, 1.0), 0..2);
        // Entirely inside the gap between pages 0 and 1.
        assert_eq!(l.visible(803.0, 811.0, 1.0), 1..1);
        assert_eq!(l.visible(805.0, 2000.0, 1.0), 1..3);
        assert_eq!(l.visible(-100.0, 1e9, 1.0), 0..5);
        assert_eq!(l.visible(1e9, 2e9, 1.0), 5..5);
        assert_eq!(l.visible(500.0, 400.0, 1.0), 0..0);
        let (_, y, _, h) = l.page_rect(3, 0.5, 800.0);
        assert_eq!(l.visible(y + 1.0, y + h - 1.0, 0.5), 3..4);
    }

    #[test]
    fn to_page_rejects_gaps_and_margins() {
        let l = letters(2);
        assert_eq!(l.to_page(300.0, 5.0, 1.0, 1000.0), None);
        assert_eq!(l.to_page(300.0, 806.0, 1.0, 1000.0), None);
        assert_eq!(l.to_page(100.0, 400.0, 1.0, 1000.0), None);
        assert_eq!(l.to_page(300.0, 1e6, 1.0, 1000.0), None);
        assert_eq!(l.to_page(194.0, 10.0, 1.0, 1000.0), Some((0, 0.0, 0.0)));
        assert_eq!(
            l.to_page(806.0, 1604.0, 1.0, 1000.0),
            Some((1, 612.0, 792.0))
        );
    }

    #[test]
    fn anchor_clamps_to_new_page_count() {
        let long = letters(10);
        let a = long.anchor_at(long.page_rect(8, 1.0, 0.0).1 + 396.0, 12.0, 1.0);
        assert_eq!(a.page, 8);
        assert!(close(a.frac, 0.5));
        assert_eq!(a.x, 12.0);
        let short = letters(3);
        assert_eq!(
            short.y_for_anchor(a, 1.0),
            short.page_rect(2, 1.0, 0.0).1 + 396.0
        );
        assert_eq!(PageLayout::new(Vec::new(), 10.0).y_for_anchor(a, 1.0), 0.0);
        // Past the end of the content the result is clamped.
        let far = Anchor {
            page: 2,
            frac: 50.0,
            x: 0.0,
        };
        assert_eq!(short.y_for_anchor(far, 1.0), short.content_size(1.0).1);
    }

    #[test]
    fn anchor_survives_reload_with_changed_sizes() {
        let old = letters(4);
        let a = old.anchor_at(old.page_rect(2, 1.5, 0.0).1 + 0.25 * 792.0 * 1.5, 0.0, 1.5);
        let new = PageLayout::new(vec![(612.0, 500.0), LETTER, LETTER, LETTER], 10.0);
        let y = new.y_for_anchor(a, 1.5);
        assert!(close(y, new.page_rect(2, 1.5, 0.0).1 + 0.25 * 792.0 * 1.5));
    }

    #[test]
    fn fit_width_fills_the_view() {
        let l = PageLayout::new(vec![LETTER, (500.0, 700.0)], 12.0);
        let z = l.fit_width_zoom(800.0);
        assert!(close(z, (800.0 - 24.0) / 612.0));
        let (x, _, w, _) = l.page_rect(0, z, 800.0);
        assert!(close(x, 12.0));
        assert!(close(w, 776.0));
        assert!(close(l.content_size(z).0, 800.0));
        assert_eq!(l.fit_width_zoom(1.0), MIN_FIT_ZOOM);
        assert_eq!(PageLayout::new(Vec::new(), 12.0).fit_width_zoom(800.0), 1.0);
    }

    #[test]
    fn fit_page_shows_the_tallest_page_whole() {
        let l = PageLayout::new(vec![LETTER, (500.0, 900.0)], 12.0);
        // A tall view: the width decides, as at fit width.
        assert_eq!(l.fit_page_zoom(800.0, 5000.0), l.fit_width_zoom(800.0));
        // A wide one: the tallest page and its two gaps fill the height.
        let z = l.fit_page_zoom(800.0, 600.0);
        assert!(close(z, (600.0 - 24.0) / 900.0));
        let (_, y, w, h) = l.page_rect(1, z, 800.0);
        assert!(close(h + 2.0 * 12.0, 600.0));
        assert!(w < 800.0);
        assert_eq!(l.visible(y - 12.0, y - 12.0 + 600.0, z), 1..2);
        assert_eq!(l.fit_page_zoom(800.0, 1.0), MIN_FIT_ZOOM);
        assert_eq!(
            PageLayout::new(Vec::new(), 12.0).fit_page_zoom(800.0, 600.0),
            1.0
        );
    }

    #[test]
    fn empty_layout_is_harmless() {
        let l = PageLayout::new(Vec::new(), 8.0);
        assert_eq!(l.page_count(), 0);
        assert_eq!(l.visible(0.0, 100.0, 1.0), 0..0);
        assert_eq!(l.to_page(10.0, 10.0, 1.0, 100.0), None);
        assert_eq!(l.page_rect(0, 1.0, 100.0), (0.0, 0.0, 0.0, 0.0));
        assert_eq!(
            l.anchor_at(10.0, 3.0, 1.0),
            Anchor {
                page: 0,
                frac: 0.0,
                x: 3.0
            }
        );
    }

    #[test]
    fn facing_and_facing_cover_geometry() {
        // Facing: (0, 1), (2, 3), (4)
        let mut l = PageLayout::with_spread(vec![LETTER; 5], 10.0, SpreadMode::Facing);
        assert_eq!(l.spread(), SpreadMode::Facing);
        assert_eq!(
            l.content_size(1.0),
            (2.0 * 612.0 + 30.0, 3.0 * 792.0 + 40.0)
        );
        assert_eq!(l.spread_pages(0), 0..2);
        assert_eq!(l.spread_pages(1), 0..2);
        assert_eq!(l.spread_pages(4), 4..5);
        assert_eq!(l.page_rect(0, 1.0, 1400.0), (83.0, 10.0, 612.0, 792.0));
        assert_eq!(l.page_rect(1, 1.0, 1400.0), (705.0, 10.0, 612.0, 792.0));
        // Gap between left and right pages returns None.
        assert_eq!(l.to_page(700.0, 200.0, 1.0, 1400.0), None);
        assert_eq!(l.to_page(705.0, 10.0, 1.0, 1400.0), Some((1, 0.0, 0.0)));
        // Fit width fills the two-page spread.
        let z = l.fit_width_zoom(1400.0);
        assert!(close(l.content_size(z).0, 1400.0));

        // Switch in-place to FacingCover: (0), (1, 2), (3, 4)
        l.set_spread(SpreadMode::FacingCover);
        assert_eq!(l.spread(), SpreadMode::FacingCover);
        assert_eq!(l.spread_pages(0), 0..1);
        assert_eq!(l.spread_pages(1), 1..3);
        assert_eq!(l.spread_pages(2), 1..3);
        assert_eq!(l.page_rect(0, 1.0, 1400.0), (394.0, 10.0, 612.0, 792.0));
        assert_eq!(l.page_rect(1, 1.0, 1400.0), (83.0, 812.0, 612.0, 792.0));
        assert_eq!(l.page_rect(2, 1.0, 1400.0), (705.0, 812.0, 612.0, 792.0));
        assert_eq!(l.visible(0.0, 100.0, 1.0), 0..1);
        assert_eq!(l.visible(820.0, 900.0, 1.0), 1..3);
    }

    fn spread_mode() -> impl Strategy<Value = SpreadMode> {
        prop_oneof![
            Just(SpreadMode::Single),
            Just(SpreadMode::Facing),
            Just(SpreadMode::FacingCover),
        ]
    }

    fn layout() -> impl Strategy<Value = PageLayout> {
        (
            prop::collection::vec((50.0f64..2000.0, 50.0f64..2000.0), 1..40),
            prop_oneof![Just(0.0), 1.0f64..40.0],
        )
            .prop_map(|(sizes, gap)| PageLayout::new(sizes, gap))
    }

    fn spread_layout() -> impl Strategy<Value = PageLayout> {
        (
            prop::collection::vec((50.0f64..2000.0, 50.0f64..2000.0), 1..40),
            prop_oneof![Just(0.0), 1.0f64..40.0],
            spread_mode(),
        )
            .prop_map(|(sizes, gap, spread)| PageLayout::with_spread(sizes, gap, spread))
    }

    proptest! {
        #[test]
        fn view_page_round_trip(l in spread_layout(), page in 0u32..40, fx in 0.0f64..=1.0, fy in 0.0f64..1.0,
                                zoom in 0.05f64..8.0, view_width in 0.0f64..5000.0) {
            let page = page % l.page_count();
            let (w, h) = l.page_size(page).unwrap();
            let (x_bp, y_bp) = (fx * w, fy * h);
            let (x, y) = l.to_view(page, x_bp, y_bp, zoom, view_width);
            let (p, bx, by) = l.to_page(x, y, zoom, view_width).expect("a point on a page maps back");
            if l.gap > 0.0 || (fx > 0.0 && fy > 0.0) {
                prop_assert_eq!(p, page);
                prop_assert!((bx - x_bp).abs() < 1e-6, "{} vs {}", bx, x_bp);
                prop_assert!((by - y_bp).abs() < 1e-6, "{} vs {}", by, y_bp);
            } else {
                // Without a gap, a shared page edge belongs to the upper/left page; the point is still the same.
                let back = l.to_view(p, bx, by, zoom, view_width);
                prop_assert!((back.0 - x).abs() < 1e-6 && (back.1 - y).abs() < 1e-6);
            }
        }

        #[test]
        fn anchor_round_trip(l in spread_layout(), fy in 0.0f64..=1.0, x in 0.0f64..100.0, zoom in 0.05f64..8.0) {
            let y = fy * l.content_size(zoom).1;
            let a = l.anchor_at(y, x, zoom);
            prop_assert!(a.page < l.page_count());
            prop_assert_eq!(a.x, x);
            let back = l.y_for_anchor(a, zoom);
            prop_assert!((back - y).abs() <= 1e-6 * y.max(1.0), "{} vs {}", back, y);
        }

        #[test]
        fn visible_matches_brute_force(l in layout(), y0 in -100.0f64..60000.0, len in 0.0f64..5000.0, zoom in 0.05f64..4.0) {
            let y1 = y0 + len;
            let expected: Vec<u32> = (0..l.page_count())
                .filter(|&p| {
                    let (_, top, _, h) = l.page_rect(p, zoom, 0.0);
                    y0 < y1 && top < y1 && top + h > y0
                })
                .collect();
            let got: Vec<u32> = l.visible(y0, y1, zoom).collect();
            prop_assert_eq!(got, expected);
        }

        #[test]
        fn spread_visible_covers_every_intersecting_page(
            l in spread_layout(),
            y0 in -100.0f64..60000.0,
            len in 0.0f64..5000.0,
            zoom in 0.05f64..4.0,
        ) {
            let y1 = y0 + len;
            let got = l.visible(y0, y1, zoom);
            let expected: Vec<u32> = (0..l.row_count())
                .filter(|&r| y0 < y1 && l.row_top(r, zoom) < y1 && l.row_bottom(r, zoom) > y0)
                .flat_map(|r| {
                    let (left, right) = l.row_pages(r);
                    [Some(left as u32), right.map(|p| p as u32)].into_iter().flatten()
                })
                .collect();
            prop_assert_eq!(got.collect::<Vec<_>>(), expected);
        }
    }
}
