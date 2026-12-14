//! Continuous vertical page layout (single or two-page spreads), centred horizontally.

use std::ops::Range;

const MIN_FIT_ZOOM: f64 = 0.05;

crate::pub_enums! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub enum SpreadMode { #[default] Single, Facing, FacingCover }
}
crate::pub_structs! {
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Anchor { pub page: u32, pub frac: f64, pub x: f64 }
    #[derive(Clone, Debug)]
    pub struct PageLayout {
        sizes: Vec<(f64, f64)>, gap: f64, spread: SpreadMode, row_y: Vec<f64>,
        max_single: f64, max_pair: f64, has_pair: bool, max_height: f64,
    }
}

macro_rules! lay_get {
    ($($v:vis fn $f:ident(&$s:ident $(, $a:ident : $at:ty)*) -> $r:ty { $($b:tt)* })*) => {
        $($v fn $f(&$s $(, $a: $at)*) -> $r { $($b)* })*
    };
}

impl PageLayout {
    pub fn new(sizes: Vec<(f64, f64)>, gap: f64) -> Self {
        Self::with_spread(sizes, gap, SpreadMode::Single)
    }
    pub fn with_spread(sizes: Vec<(f64, f64)>, gap: f64, spread: SpreadMode) -> Self {
        let mut l = Self {
            sizes,
            gap: gap.max(0.0),
            spread,
            row_y: Vec::new(),
            max_single: 0.0,
            max_pair: 0.0,
            has_pair: false,
            max_height: 0.0,
        };
        l.rebuild_rows();
        l
    }
    pub fn set_spread(&mut self, s: SpreadMode) {
        if self.spread != s {
            self.spread = s;
            self.rebuild_rows();
        }
    }
    lay_get! {
        pub fn spread(&self) -> SpreadMode { self.spread }
        pub fn page_count(&self) -> u32 { self.sizes.len() as u32 }
        pub fn page_size(&self, p: u32) -> Option<(f64, f64)> { self.sizes.get(p as usize).copied() }
        pub fn sizes(&self) -> &[(f64, f64)] { &self.sizes }
        fn clamp_page(&self, p: u32) -> Option<usize> { (!self.sizes.is_empty()).then(|| (p as usize).min(self.sizes.len() - 1)) }
        fn row_height(&self, r: usize) -> f64 { self.row_y[r + 1] - self.row_y[r] }
        fn row_top(&self, r: usize, z: f64) -> f64 { self.gap * (r as f64 + 1.0) + self.row_y[r] * z }
        fn row_bottom(&self, r: usize, z: f64) -> f64 { self.gap * (r as f64 + 1.0) + self.row_y[r + 1] * z }
    }
    pub fn spread_pages(&self, page: u32) -> Range<u32> {
        let Some(i) = self.clamp_page(page) else {
            return 0..0;
        };
        let (l, r) = self.row_pages(self.row_of(i));
        l as u32..r.unwrap_or(l) as u32 + 1
    }
    fn rebuild_rows(&mut self) {
        let rows = self.row_count();
        self.row_y.clear();
        self.row_y.reserve(rows + 1);
        self.row_y.push(0.0);
        let (mut tot, mut ms, mut mp, mut hp, mut mh) = (0.0, 0.0f64, 0.0f64, false, 0.0f64);
        for r in 0..rows {
            let (l, ri) = self.row_pages(r);
            let (lw, lh) = self.sizes[l];
            let rh = if let Some(j) = ri {
                hp = true;
                mp = mp.max(lw + self.sizes[j].0);
                lh.max(self.sizes[j].1)
            } else {
                ms = ms.max(lw);
                lh
            };
            mh = mh.max(rh);
            tot += rh;
            self.row_y.push(tot);
        }
        (
            self.max_single,
            self.max_pair,
            self.has_pair,
            self.max_height,
        ) = (ms, mp, hp, mh);
    }
    pub fn content_size(&self, zoom: f64) -> (f64, f64) {
        let rows = self.row_count();
        let sw = self.max_single * zoom + 2.0 * self.gap;
        let w = if self.has_pair {
            sw.max(self.max_pair * zoom + 3.0 * self.gap)
        } else {
            sw
        };
        (w, self.row_y[rows] * zoom + (rows as f64 + 1.0) * self.gap)
    }
    pub fn page_rect(&self, page: u32, zoom: f64, view_width: f64) -> (f64, f64, f64, f64) {
        let Some(i) = self.clamp_page(page) else {
            return (0.0, 0.0, 0.0, 0.0);
        };
        let r = self.row_of(i);
        let (left, right) = self.row_pages(r);
        let (w, h) = (self.sizes[i].0 * zoom, self.sizes[i].1 * zoom);
        let span = view_width.max(self.content_size(zoom).0);
        let x = match right {
            None => (span - w) / 2.0,
            Some(ri) => {
                let lw = self.sizes[left].0 * zoom;
                let rx = (span - (lw + self.gap + self.sizes[ri].0 * zoom)) / 2.0;
                if i == left { rx } else { rx + lw + self.gap }
            }
        };
        (x, self.row_top(r, zoom), w, h)
    }
    pub fn visible(&self, y0: f64, y1: f64, zoom: f64) -> Range<u32> {
        let rows = self.row_count();
        if rows == 0 {
            return 0..0;
        }
        let first = bsearch(rows, |r| self.row_bottom(r, zoom) <= y0);
        let end = if y1 > y0 {
            bsearch(rows, |r| self.row_top(r, zoom) < y1).max(first)
        } else {
            first
        };
        let at = |r| {
            if r < rows {
                self.row_pages(r).0
            } else {
                self.sizes.len()
            }
        };
        at(first) as u32..at(end) as u32
    }
    pub fn to_view(&self, page: u32, x_bp: f64, y_bp: f64, zoom: f64, vw: f64) -> (f64, f64) {
        let (x, y, _, _) = self.page_rect(page, zoom, vw);
        (x + x_bp * zoom, y + y_bp * zoom)
    }
    pub fn to_page(&self, x: f64, y: f64, zoom: f64, vw: f64) -> Option<(u32, f64, f64)> {
        let rows = self.row_count();
        if rows == 0 || zoom <= 0.0 {
            return None;
        }
        let r = bsearch(rows, |r| self.row_bottom(r, zoom) < y);
        if r == rows {
            return None;
        }
        let (l, ri) = self.row_pages(r);
        [Some(l), ri].into_iter().flatten().find_map(|i| {
            let (px, py, pw, ph) = self.page_rect(i as u32, zoom, vw);
            (y >= py && y <= py + ph && x >= px && x <= px + pw)
                .then(|| (i as u32, (x - px) / zoom, (y - py) / zoom))
        })
    }
    pub fn anchor_at(&self, y: f64, x: f64, zoom: f64) -> Anchor {
        let rows = self.row_count();
        if rows == 0 {
            return Anchor {
                page: 0,
                frac: 0.0,
                x,
            };
        }
        let r = bsearch(rows, |r| self.row_bottom(r, zoom) <= y).min(rows - 1);
        let h = self.row_height(r) * zoom;
        let frac = if h > 0.0 {
            (y - self.row_top(r, zoom)) / h
        } else {
            0.0
        };
        Anchor {
            page: self.row_pages(r).0 as u32,
            frac,
            x,
        }
    }
    pub fn y_for_anchor(&self, a: Anchor, zoom: f64) -> f64 {
        let Some(i) = self.clamp_page(a.page) else {
            return 0.0;
        };
        let r = self.row_of(i);
        (self.row_top(r, zoom) + a.frac * self.row_height(r) * zoom)
            .clamp(0.0, self.content_size(zoom).1)
    }
    pub fn fit_width_zoom(&self, vw: f64) -> f64 {
        if self.sizes.is_empty() {
            return 1.0;
        }
        let mut z = f64::INFINITY;
        if self.max_single > 0.0 {
            z = z.min((vw - 2.0 * self.gap) / self.max_single);
        }
        if self.has_pair && self.max_pair > 0.0 {
            z = z.min((vw - 3.0 * self.gap) / self.max_pair);
        }
        if z.is_finite() {
            z.max(MIN_FIT_ZOOM)
        } else {
            1.0
        }
    }
    pub fn fit_page_zoom(&self, vw: f64, vh: f64) -> f64 {
        let w = self.fit_width_zoom(vw);
        if self.max_height <= 0.0 {
            w
        } else {
            ((vh - 2.0 * self.gap) / self.max_height)
                .min(w)
                .max(MIN_FIT_ZOOM)
        }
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
    fn row_of(&self, p: usize) -> usize {
        match self.spread {
            SpreadMode::Single => p,
            SpreadMode::Facing => p / 2,
            SpreadMode::FacingCover => p.div_ceil(2),
        }
    }
    fn row_pages(&self, r: usize) -> (usize, Option<usize>) {
        let n = self.sizes.len();
        match self.spread {
            SpreadMode::Single => (r, None),
            SpreadMode::Facing => (r * 2, (r * 2 + 1 < n).then_some(r * 2 + 1)),
            SpreadMode::FacingCover if r == 0 => (0, None),
            SpreadMode::FacingCover => (r * 2 - 1, (r * 2 < n).then_some(r * 2)),
        }
    }
}

fn bsearch(n: usize, pred: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let m = lo + (hi - lo) / 2;
        if pred(m) { lo = m + 1 } else { hi = m }
    }
    lo
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const LETTER: (f64, f64) = (612.0, 792.0);
    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1.0)
    }

    #[test]
    fn layout_geometry_anchors_fit_and_spreads() {
        let l = PageLayout::new(vec![LETTER; 3], 10.0);
        let mix = PageLayout::new(vec![LETTER, (792., 612.)], 0.0);
        let v = PageLayout::new(vec![LETTER; 5], 10.0);
        let long = PageLayout::new(vec![LETTER; 10], 10.0);
        let fit = PageLayout::new(vec![LETTER, (500., 900.)], 12.0);
        let e = PageLayout::new(Vec::new(), 8.0);
        let mut sp = PageLayout::with_spread(vec![LETTER; 5], 10.0, SpreadMode::Facing);
        macro_rules! eq { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        eq! {
            (l.page_count(), l.content_size(1.), l.page_rect(0, 1., 1000.)) => (3, (632., 2416.), (194., 10., 612., 792.));
            (l.page_rect(1, 1., 1000.).1, l.page_rect(0, 1., 300.).0, l.page_rect(7, 1., 1000.)) => (812., 10., l.page_rect(2, 1., 1000.));
            (mix.content_size(1.), mix.page_size(1), mix.page_size(2)) => ((792., 1404.), Some((792., 612.)), None);
            v.visible(0., 5., 1.) => 0..0; v.visible(0., 11., 1.) => 0..1; v.visible(0., 900., 1.) => 0..2;
            v.visible(803., 811., 1.) => 1..1; v.visible(805., 2000., 1.) => 1..3; v.visible(-100., 1e9, 1.) => 0..5;
            v.visible(500., 400., 1.) => 0..0;
            (v.to_page(300., 5., 1., 1000.), v.to_page(194., 10., 1., 1000.)) => (None, Some((0, 0., 0.)));
            (fit.fit_width_zoom(1.), fit.fit_page_zoom(800., 1.)) => (MIN_FIT_ZOOM, MIN_FIT_ZOOM);
            (e.page_count(), e.visible(0., 100., 1.), e.to_page(10., 10., 1., 100.)) => (0, 0..0, None);
            (sp.spread(), sp.spread_pages(0), sp.spread_pages(4)) => (SpreadMode::Facing, 0..2, 4..5);
            (sp.page_rect(0, 1., 1400.).0, sp.page_rect(1, 1., 1400.).0) => (83., 705.);
        }
        let a = long.anchor_at(long.page_rect(8, 1., 0.).1 + 396., 12., 1.);
        assert!(
            a.page == 8
                && close(a.frac, 0.5)
                && a.x == 12.0
                && l.y_for_anchor(a, 1.) == l.page_rect(2, 1., 0.).1 + 396.
        );
        assert!(
            close(fit.fit_width_zoom(800.), 776. / 612.)
                && close(fit.fit_page_zoom(800., 600.), 576. / 900.)
        );
        assert!(
            sp.to_page(700., 200., 1., 1400.).is_none()
                && close(sp.content_size(sp.fit_width_zoom(1400.)).0, 1400.)
        );
        sp.set_spread(SpreadMode::FacingCover);
        assert_eq!(
            (
                sp.spread_pages(0),
                sp.spread_pages(1),
                sp.visible(820., 900., 1.)
            ),
            (0..1, 1..3, 1..3)
        );
    }

    proptest! {
        #[test]
        fn view_page_anchor_and_visible_properties(
            sizes in prop::collection::vec((50.0f64..2000.0, 50.0f64..2000.0), 1..40),
            gap in prop_oneof![Just(0.0), 1.0f64..40.0],
            mode in prop_oneof![Just(SpreadMode::Single), Just(SpreadMode::Facing), Just(SpreadMode::FacingCover)],
            page in 0u32..40, fx in 0.0f64..=1.0, fy in 0.0f64..1.0,
            zoom in 0.05f64..4.0, vw in 0.0f64..5000.0, y0 in -100.0f64..60000.0, len in 0.0f64..5000.0,
        ) {
            let l = PageLayout::with_spread(sizes, gap, mode);
            let page = page % l.page_count();
            let (w, h) = l.page_size(page).unwrap();
            let (xb, yb) = (fx * w, fy * h);
            let (x, y) = l.to_view(page, xb, yb, zoom, vw);
            let (p, bx, by) = l.to_page(x, y, zoom, vw).unwrap();
            if l.gap > 0.0 || (fx > 0.0 && fy > 0.0) {
                prop_assert!(p == page && (bx - xb).abs() < 1e-6 && (by - yb).abs() < 1e-6);
            } else {
                let b = l.to_view(p, bx, by, zoom, vw);
                prop_assert!((b.0 - x).abs() < 1e-6 && (b.1 - y).abs() < 1e-6);
            }
            let sy = fy * l.content_size(zoom).1;
            let a = l.anchor_at(sy, 7.0, zoom);
            prop_assert!(a.page < l.page_count() && (l.y_for_anchor(a, zoom) - sy).abs() <= 1e-6 * sy.max(1.0));
            let y1 = y0 + len;
            let exp: Vec<u32> = (0..l.row_count()).filter(|&r| y0 < y1 && l.row_top(r, zoom) < y1 && l.row_bottom(r, zoom) > y0)
                .flat_map(|r| { let (a, b) = l.row_pages(r); [Some(a as u32), b.map(|p| p as u32)].into_iter().flatten() }).collect();
            prop_assert_eq!(l.visible(y0, y1, zoom).collect::<Vec<_>>(), exp);
        }
    }
}
