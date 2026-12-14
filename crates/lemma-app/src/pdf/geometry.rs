//! Pure geometry and dark-mode colour helpers for `PdfView`.

use gtk::{graphene, prelude::*};
use lemma_pdf::dark::{HUE_180, INK as DARK_INK, PAPER as DARK_PAPER};
use lemma_pdf::{PageLayout, page_pixels, scale_of, tile_grid, tile_rect, tile_size};
use std::ops::Range;

pub const MIN_ZOOM: f64 = 0.1;
pub const MAX_ZOOM: f64 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}
impl Rect {
    methods! {
        pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self = Self { x, y, width, height };
        pub fn intersects(&self, o: &Rect) -> bool = self.x < o.x + o.width && o.x < self.x + self.width && self.y < o.y + o.height && o.y < self.y + self.height;
        pub fn contains(&self, o: &Rect) -> bool = o.x >= self.x && o.y >= self.y && o.x + o.width <= self.x + self.width && o.y + o.height <= self.y + self.height;
    }
}

methods! {
    pub fn clamp_zoom(z: f64) -> f64 = if z.is_finite() { z.clamp(MIN_ZOOM, MAX_ZOOM) } else { 1.0 };
    pub fn probe_fraction(sy: f64, vh: f64, ch: f64) -> f64 = if ch <= vh { 0.0 } else { (sy / (ch - vh)).clamp(0.0, 1.0) };
    fn px_scale(sb: (f64, f64), sq: u16, pr: Rect) -> f64 = if sb.0 > 0.0 { pr.width / sb.0 / scale_of(sq) } else { 0.0 };
    fn scaled_rect(pr: Rect, (x, y, w, h): (i32, i32, i32, i32), k: f64) -> Rect = Rect::new(pr.x + f64::from(x) * k, pr.y + f64::from(y) * k, f64::from(w) * k, f64::from(h) * k);
    pub fn tile_view_rect(sb: (f64, f64), sq: u16, tile: (u16, u16), pr: Rect) -> Rect = scaled_rect(pr, tile_rect(sb, sq, tile), px_scale(sb, sq, pr));
    pub fn snap_to_pixels(r: Rect, ds: f64) -> Rect = {
        let s = |v: f64| (v * ds).round() / ds;
        let (x0, y0, x1, y1) = (s(r.x), s(r.y), s(r.x + r.width), s(r.y + r.height));
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    };
    fn tile_edges(sb: (f64, f64), sq: u16, pr: Rect) -> Option<((u16, u16), (f64, f64))> = {
        let (grid, (tw, th)) = (tile_grid(sb, sq)?, tile_size(sb, sq)?);
        let k = px_scale(sb, sq, pr);
        let e = (f64::from(tw) * k, f64::from(th) * k);
        (e.0.is_finite() && e.0 > 0.0 && e.1.is_finite() && e.1 > 0.0).then_some((grid, e))
    };
    fn tile_span(from: f64, to: f64, orig: f64, edge: f64, n: u16) -> Range<u16> = {
        let (a, b) = (((from - orig) / edge).floor().max(0.0), ((to - orig) / edge).ceil().min(f64::from(n)));
        if b > a { a as u16..b as u16 } else { 0..0 }
    };
    pub fn anchored_scroll(l: &PageLayout, old: f64, new: f64, vw: f64, sc: (f64, f64), ptr: (f64, f64)) -> (f64, f64) = {
        if l.page_count() == 0 || old <= 0.0 { return sc; }
        let (dx, dy) = (sc.0 + ptr.0, sc.1 + ptr.1);
        let page = l.anchor_at(dy, dx, old).page;
        let (px, py, _, _) = l.page_rect(page, old, vw);
        let (nx, ny) = l.to_view(page, (dx - px) / old, (dy - py) / old, new, vw);
        (nx - ptr.0, ny - ptr.1)
    };
    pub fn bitmap_view_rect(sb: (f64, f64), sq: u16, tile: Option<(u16, u16)>, pr: Rect, ds: f64) -> Rect = {
        let exact = sb.0 > 0.0 && ds > 0.0 && (scale_of(sq) - pr.width / sb.0 * ds).abs() * sb.0.max(sb.1) <= 1.0;
        if !exact { return tile.map_or(pr, |t| tile_view_rect(sb, sq, t, pr)); }
        let r = tile.map_or_else(|| { let (w, h) = page_pixels(sb, sq); (0, 0, w, h) }, |t| tile_rect(sb, sq, t));
        scaled_rect(pr, r, 1.0 / ds)
    };
    fn color_transform(dark: bool) -> ([f32; 16], [f32; 4]) = {
        let c = DARK_INK - DARK_PAPER;
        let (factor, offset) = if dark { (-c, DARK_INK) } else { (-1.0 / c, DARK_INK / c) };
        let mut m = [0.0; 16];
        for (i, row) in HUE_180.iter().enumerate() { for (j, &h) in row.iter().enumerate() { m[4 * j + i] = factor * h; } }
        m[15] = 1.0;
        (m, [offset, offset, offset, 0.0])
    };
    pub fn push_color_transform(snap: &gtk::Snapshot, dark: bool) = {
        let (m, off) = color_transform(dark);
        snap.push_color_matrix(&graphene::Matrix::from_float(m), &graphene::Vec4::from_float(off));
    };
}

/// Visible pages from `center` outward, then up to 2 directional prefetch pages.
pub fn render_order_dir(visible: Range<u32>, center: u32, count: u32, dir: i8) -> Vec<u32> {
    let vis = visible.start.min(count)..visible.end.min(count);
    if vis.is_empty() {
        return Vec::new();
    }
    let c = center.clamp(vis.start, vis.end - 1);
    let mut order = vec![c];
    for d in 1.. {
        let (a, b) = (
            c.checked_add(d).filter(|p| *p < vis.end),
            c.checked_sub(d).filter(|p| *p >= vis.start),
        );
        if a.is_none() && b.is_none() {
            break;
        }
        order.extend(a);
        order.extend(b);
    }
    let (n1, n2) = (
        (vis.end < count).then_some(vis.end),
        (vis.end + 1 < count).then_some(vis.end + 1),
    );
    let (p1, p2) = (vis.start.checked_sub(1), vis.start.checked_sub(2));
    let pref = match dir.signum() {
        1 => [n1, n2.or(p1)],
        -1 => [p1, p2.or(n1)],
        _ => [n1, p1],
    };
    order.extend(pref.into_iter().flatten().filter(|p| !vis.contains(p)));
    order.dedup();
    order
}

pub fn visible_tiles(sb: (f64, f64), sq: u16, pr: Rect, vp: Rect) -> Vec<(u16, u16)> {
    let Some(((cols, rows), (ex, ey))) = tile_edges(sb, sq, pr) else {
        return Vec::new();
    };
    let (cs, rs, (cx, cy)) = (
        tile_span(vp.x, vp.x + vp.width, pr.x, ex, cols),
        tile_span(vp.y, vp.y + vp.height, pr.y, ey, rows),
        (vp.x + vp.width / 2.0, vp.y + vp.height / 2.0),
    );
    let mut ts: Vec<_> = rs
        .flat_map(|r| cs.clone().map(move |c| (c, r)))
        .filter_map(|t| {
            let r = tile_view_rect(sb, sq, t, pr);
            r.intersects(&vp).then(|| {
                (
                    t,
                    (r.x + r.width / 2.0 - cx).powi(2) + (r.y + r.height / 2.0 - cy).powi(2),
                )
            })
        })
        .collect();
    ts.sort_by(|a, b| a.1.total_cmp(&b.1));
    ts.into_iter().map(|(t, _)| t).collect()
}

pub fn tiles_below(sb: (f64, f64), sq: u16, pr: Rect, vp: Rect) -> Vec<(u16, u16)> {
    let Some(((cols, rows), (ex, ey))) = tile_edges(sb, sq, pr) else {
        return Vec::new();
    };
    let row = ((vp.y + vp.height - pr.y) / ey).ceil().max(0.0);
    if row >= f64::from(rows) {
        return Vec::new();
    }
    tile_span(vp.x, vp.x + vp.width, pr.x, ex, cols)
        .map(|c| (c, row as u16))
        .filter(|&t| {
            let r = tile_view_rect(sb, sq, t, pr);
            r.x < vp.x + vp.width && vp.x < r.x + r.width
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_pdf::{SCALE_STEPS, scale_q};
    const A4: (f64, f64) = (595.276, 841.89);
    #[test]
    fn geometry_and_colors() {
        assert_eq!(render_order_dir(3..6, 4, 10, 0), vec![4, 5, 3, 6, 2]);
        assert_eq!(render_order_dir(3..5, 4, 10, 1), vec![4, 3, 5, 6]);
        assert_eq!(render_order_dir(3..5, 4, 10, -1), vec![4, 3, 2, 1]);
        assert!(render_order_dir(4..4, 4, 10, 0).is_empty());
        let (l, sc, ptr) = (
            PageLayout::new(vec![A4; 20], 12.0),
            (40.0, 5000.0),
            (10.0, 20.0),
        );
        let (p, xb, yb) = l.to_page(sc.0 + ptr.0, sc.1 + ptr.1, 0.8, 500.0).unwrap();
        let ns = anchored_scroll(&l, 0.8, 1.2, 500.0, sc, ptr);
        let (p2, x2, y2) = l.to_page(ns.0 + ptr.0, ns.1 + ptr.1, 1.2, 500.0).unwrap();
        assert!(p2 == p && (x2 - xb).abs() < 1e-6 && (y2 - yb).abs() < 1e-6);
        assert_eq!(
            (probe_fraction(1200.0, 600.0, 3000.0), clamp_zoom(f64::NAN)),
            (0.5, 1.0)
        );
        let b = Rect::new(100.0, 50.0, A4.0 * 2.0, A4.1 * 2.0);
        assert_eq!(
            visible_tiles(A4, 4 * SCALE_STEPS, b, Rect::new(100.0, 50.0, 300.0, 300.0)),
            vec![(0, 0), (0, 1)]
        );
        assert_eq!(
            tiles_below(A4, 4 * SCALE_STEPS, b, Rect::new(0.0, 0.0, 1400.0, 500.0)),
            vec![(0, 3)]
        );
        let q = scale_q(1.4853, 2.0);
        let r = bitmap_view_rect(
            A4,
            q,
            None,
            Rect::new(37.0, 12.0, A4.0 * 1.4853, A4.1 * 1.4853),
            2.0,
        );
        let (pw, ph) = page_pixels(A4, q);
        assert_eq!(
            (r.width * 2.0, r.height * 2.0),
            (f64::from(pw), f64::from(ph))
        );
        let apply = |(m, off): &([f32; 16], [f32; 4]), c: [f32; 4]| -> [f32; 4] {
            std::array::from_fn(|i| (0..4).map(|j| m[4 * j + i] * c[j]).sum::<f32>() + off[i])
        };
        let back = apply(
            &color_transform(false),
            apply(&color_transform(true), [0.8, 0.1, 0.1, 1.0]),
        );
        assert!((back[0] - 0.8).abs() < 2e-3 && (back[3] - 1.0).abs() < 2e-3);
    }
}
