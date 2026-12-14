//! Bitmap sizes, tiling, and rasterising pages, thumbnails, and crops with poppler/cairo.

use crate::{CropReq, PageKey, Rendered, RenderedCrop, ThumbReq, Thumbnail};
use std::sync::{Mutex, MutexGuard, PoisonError};

const TILE_THRESHOLD_BYTES: usize = 16 << 20;
const TILE_BYTES: usize = 4 << 20;
const MAX_TILE_WIDTH: i32 = 4096;
const SQUARE_TILE: i32 = 1024;
const MAX_SURFACE_DIM: i32 = 32_767;
const MAX_CROP_DIM: i32 = 4096;
const THIN_STROKE_SCALE: f64 = 2.6;
const SMALL_THUMB_MAX_WIDTH: i32 = 200;

/// [`PageKey::scale_q`] steps per unit of render scale.
pub const SCALE_STEPS: u16 = 1024;

static SURFACE_POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
fn pool() -> MutexGuard<'static, Vec<Vec<u8>>> {
    SURFACE_POOL.lock().unwrap_or_else(PoisonError::into_inner)
}
pub(crate) fn clear_surface_pool() {
    pool().clear();
}

struct PooledBuf(Vec<u8>);
impl AsRef<[u8]> for PooledBuf {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
impl AsMut<[u8]> for PooledBuf {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}
impl Drop for PooledBuf {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.0);
        let cap = buf.capacity();
        if !(256 << 10..=36 << 20).contains(&cap) {
            return;
        }
        let mut p = pool();
        let mut total: usize = p.iter().map(Vec::capacity).sum();
        while !p.is_empty() && (p.len() >= 8 || total + cap > (48 << 20)) {
            total -= p.remove(0).capacity();
        }
        if total + cap <= (48 << 20) {
            p.push(buf);
        }
    }
}

fn cerr(e: impl std::fmt::Display) -> String {
    format!("cairo: {e}")
}

fn alloc_surface(
    fmt: cairo::Format,
    w: i32,
    h: i32,
    fill: u8,
) -> Result<cairo::ImageSurface, String> {
    let (Ok(wu), Ok(hu)) = (u32::try_from(w), usize::try_from(h)) else {
        return Err(cerr(cairo::Error::InvalidSize));
    };
    let st = fmt.stride_for_width(wu).map_err(cerr)?;
    let len = (st as usize)
        .checked_mul(hu)
        .ok_or_else(|| cerr(cairo::Error::InvalidSize))?;
    let mut p = pool();
    let hi = len.saturating_mul(2);
    let reused = p
        .iter()
        .position(|v| v.capacity() >= len && v.capacity() <= hi)
        .map(|i| p.swap_remove(i));
    drop(p);
    let buf = match reused {
        Some(mut v) => {
            v.clear();
            v.resize(len, fill);
            v
        }
        None => vec![fill; len],
    };
    cairo::ImageSurface::create_for_data(PooledBuf(buf), fmt, w, h, st).map_err(cerr)
}

pub fn scale_q(zoom: f64, device_scale: f64) -> u16 {
    let q = (zoom * device_scale * f64::from(SCALE_STEPS)).round();
    if q.is_nan() {
        SCALE_STEPS
    } else {
        q.clamp(1.0, f64::from(u16::MAX)) as u16
    }
}
pub fn scale_of(scale_q: u16) -> f64 {
    f64::from(scale_q) / f64::from(SCALE_STEPS)
}
pub fn page_pixels(sz: (f64, f64), sq: u16) -> (i32, i32) {
    let s = scale_of(sq);
    let px = |bp: f64| (bp * s).ceil().clamp(1.0, f64::from(i32::MAX)) as i32;
    (px(sz.0), px(sz.1))
}

fn grid(sz: (f64, f64), sq: u16) -> (i32, i32, i32, i32, u16, u16) {
    let (w, h) = page_pixels(sz, sq);
    let dc = |a: i64, b: i64| (a + b - 1) / b;
    let (w64, h64) = (i64::from(w), i64::from(h));
    let tw = if w <= MAX_TILE_WIDTH {
        w64
    } else {
        dc(w64, dc(w64, i64::from(SQUARE_TILE)))
    };
    let mr = (TILE_BYTES as i64 / (4 * tw)).clamp(1, i64::from(MAX_SURFACE_DIM));
    let th = dc(h64, dc(h64, mr));
    let cnt = |p: i64, t: i64| u16::try_from(dc(p, t)).unwrap_or(u16::MAX);
    (w, h, tw as i32, th as i32, cnt(w64, tw), cnt(h64, th))
}
fn must_tile(sz: (f64, f64), sq: u16) -> bool {
    let (w, h) = page_pixels(sz, sq);
    (w as usize).saturating_mul(h as usize).saturating_mul(4) > TILE_THRESHOLD_BYTES
        || w > MAX_SURFACE_DIM
        || h > MAX_SURFACE_DIM
}
pub fn tile_grid(sz: (f64, f64), sq: u16) -> Option<(u16, u16)> {
    must_tile(sz, sq).then(|| {
        let g = grid(sz, sq);
        (g.4, g.5)
    })
}
pub fn tile_size(sz: (f64, f64), sq: u16) -> Option<(i32, i32)> {
    must_tile(sz, sq).then(|| {
        let g = grid(sz, sq);
        (g.2, g.3)
    })
}
pub fn tiles_covering(sz: (f64, f64), sq: u16, r: (i32, i32, i32, i32)) -> Option<Vec<(u16, u16)>> {
    if !must_tile(sz, sq) {
        return None;
    }
    let (_, _, tw, th, cn, rn) = grid(sz, sq);
    let span = |from: i32, len: i32, tile: i32, cnt: u16| {
        let (f, t, end) = (i64::from(from.max(0)), i64::from(tile), i64::from(cnt) - 1);
        (f / t).min(end) as u16..=((f + i64::from(len.max(1)) - 1) / t).min(end) as u16
    };
    let (cols, rows) = (span(r.0, r.2, tw, cn), span(r.1, r.3, th, rn));
    Some(
        rows.flat_map(|r| cols.clone().map(move |c| (c, r)))
            .collect(),
    )
}
pub fn tile_rect(sz: (f64, f64), sq: u16, t: (u16, u16)) -> (i32, i32, i32, i32) {
    let (w, h, tw, th, _, _) = grid(sz, sq);
    let x = (i64::from(t.0) * i64::from(tw)).min(i64::from(w)) as i32;
    let y = (i64::from(t.1) * i64::from(th)).min(i64::from(h)) as i32;
    (x, y, (w - x).min(tw), (h - y).min(th))
}

fn draw(
    page: &poppler::Page,
    (w, h): (i32, i32),
    fmt: cairo::Format,
    white: bool,
    tf: &dyn Fn(&cairo::Context),
    pass: u8,
) -> Result<cairo::ImageSurface, String> {
    let surf = alloc_surface(fmt, w, h, if white { 0xFF } else { 0 })?;
    let cr = cairo::Context::new(&surf).map_err(cerr)?;
    tf(&cr);
    if pass == 1 {
        page.render_for_printing(&cr);
    } else {
        if pass == 2 {
            cr.set_hairline(true);
        }
        page.render(&cr);
    }
    cr.status().map_err(cerr)?;
    Ok(surf)
}

#[inline(always)]
fn alpha_at(b: &[u8], o: usize) -> u8 {
    (u32::from_ne_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) >> 24) as u8
}

/// Tight inclusive bbox of 2D non-axis-aligned lost ink (`unadj > screen` with H+V neighbors).
fn lost_ink_bbox(
    scr: &[u8],
    ss: usize,
    unadj: &[u8],
    us: usize,
    w: usize,
    h: usize,
) -> Option<(usize, usize, usize, usize)> {
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
    let more = |x: usize, y: usize| {
        let ua = unadj[y * us + x];
        ua != 0 && ua > alpha_at(scr, y * ss + x * 4)
    };
    for y in 0..h {
        let (row, mut x) = (&unadj[y * us..y * us + w], 0);
        while x < w {
            if x + 8 <= w && u64::from_ne_bytes(row[x..x + 8].try_into().unwrap()) == 0 {
                x += 8;
                continue;
            }
            let end = (x + 8).min(w);
            for (dx, &ua) in row[x..end].iter().enumerate() {
                let cx = x + dx;
                if ua != 0
                    && ua > alpha_at(scr, y * ss + cx * 4)
                    && ((cx > 0 && more(cx - 1, y)) || (cx + 1 < w && more(cx + 1, y)))
                    && ((y > 0 && more(cx, y - 1)) || (y + 1 < h && more(cx, y + 1)))
                {
                    (x0, x1, y0, y1) = (x0.min(cx), x1.max(cx), y0.min(y), y1.max(y));
                }
            }
            x = end;
        }
    }
    (x0 <= x1).then_some((x0, y0, x1, y1))
}

fn restore_strokes_rect(
    scr: &mut [u8],
    ss: usize,
    unadj: &[u8],
    us: usize,
    hl: &[u8],
    hs: usize,
    (rx0, ry0, rx1, ry1): (usize, usize, usize, usize),
) {
    let (rw, rh) = (rx1 - rx0, ry1 - ry0);
    if rw == 0 || rh == 0 {
        return;
    }
    let words = rw.div_ceil(64);
    let (mut stack, mut heap) = ([0u64; 64], Vec::new());
    let prev: &mut [u64] = if words <= 64 {
        &mut stack[..words]
    } else {
        heap.resize(words, 0);
        &mut heap
    };
    let h_more = |s: &[u8], lx: usize, ly: usize| {
        let ha = alpha_at(hl, ly * hs + lx * 4);
        ha != 0 && ha > alpha_at(s, (ry0 + ly) * ss + (rx0 + lx) * 4)
    };
    for ly in 0..rh {
        let (y, mut left, mut cur) = (ry0 + ly, false, h_more(scr, 0, ly));
        for lx in 0..rw {
            let next = lx + 1 < rw && h_more(scr, lx + 1, ly);
            let (wi, bit) = (lx >> 6, 1u64 << (lx & 63));
            let above = (prev[wi] & bit) != 0;
            if cur {
                prev[wi] |= bit;
            } else {
                prev[wi] &= !bit;
            }
            if cur {
                let so = y * ss + (rx0 + lx) * 4;
                if unadj[y * us + rx0 + lx] > alpha_at(scr, so)
                    && (left || next)
                    && (above || (ly + 1 < rh && h_more(scr, lx, ly + 1)))
                {
                    let ho = ly * hs + lx * 4;
                    scr[so..so + 4].copy_from_slice(&hl[ho..ho + 4]);
                }
            }
            (left, cur) = (cur, next);
        }
    }
}

fn render_bitmap(
    page: &poppler::Page,
    (w, h): (i32, i32),
    scale: f64,
    restore: bool,
    dark: bool,
    tf: &dyn Fn(&cairo::Context),
) -> Result<(i32, cairo::ImageSurfaceDataOwned), String> {
    let thin = restore && scale < THIN_STROKE_SCALE;
    let mut surf = draw(page, (w, h), cairo::Format::ARgb32, !thin, tf, 0)?;
    let ss = surf.stride() as usize;
    if thin {
        let mut unadj = draw(page, (w, h), cairo::Format::A8, false, tf, 1)?;
        let (us, u_data) = (unadj.stride() as usize, unadj.data().map_err(cerr)?);
        let bbox = lost_ink_bbox(
            &surf.data().map_err(cerr)?,
            ss,
            &u_data,
            us,
            w as usize,
            h as usize,
        );
        if let Some((x0, y0, x1, y1)) = bbox {
            let r = (
                x0.saturating_sub(1),
                y0.saturating_sub(1),
                (x1 + 2).min(w as usize),
                (y1 + 2).min(h as usize),
            );
            let tf2 = |cr: &cairo::Context| {
                cr.translate(-(r.0 as f64), -(r.1 as f64));
                tf(cr);
            };
            let mut hl = draw(
                page,
                ((r.2 - r.0) as i32, (r.3 - r.1) as i32),
                cairo::Format::ARgb32,
                false,
                &tf2,
                2,
            )?;
            let hs = hl.stride() as usize;
            let (mut sd, hd) = (surf.data().map_err(cerr)?, hl.data().map_err(cerr)?);
            restore_strokes_rect(&mut sd, ss, &u_data, us, &hd, hs, r);
        }
        crate::dark::composite_paper(&mut surf.data().map_err(cerr)?, dark);
    } else if dark {
        crate::dark::darken_bgra(&mut surf.data().map_err(cerr)?);
    }
    let st = surf.stride();
    Ok((st, surf.take_data().map_err(cerr)?))
}

pub(crate) fn render(page: &poppler::Page, key: PageKey) -> Result<Option<Rendered>, String> {
    let sz = page.size();
    let (x, y, width, height) = match key.tile {
        None => {
            let (w, h) = page_pixels(sz, key.scale_q);
            (0, 0, w, h)
        }
        Some(t) => tile_rect(sz, key.scale_q, t),
    };
    if width == 0 || height == 0 {
        return Ok(None);
    }
    let s = scale_of(key.scale_q);
    let tf = |cr: &cairo::Context| {
        cr.translate(-f64::from(x), -f64::from(y));
        cr.scale(s, s);
    };
    let (stride, data) = render_bitmap(page, (width, height), s, true, key.dark, &tf)?;
    Ok(Some(Rendered {
        key,
        width,
        height,
        stride,
        data,
    }))
}

pub(crate) fn height_for_width(sz: (f64, f64), width: u16) -> i32 {
    if sz.0 <= 0.0 {
        1
    } else {
        (sz.1 * f64::from(width) / sz.0)
            .round()
            .clamp(1.0, f64::from(MAX_SURFACE_DIM)) as i32
    }
}

pub(crate) fn render_thumbnail(page: &poppler::Page, req: ThumbReq) -> Result<Thumbnail, String> {
    let sz = page.size();
    let (width, height) = (
        i32::from(req.width.max(1)),
        height_for_width(sz, req.width.max(1)),
    );
    let (stride, data) = if sz.0 > 0.0 && sz.1 > 0.0 {
        let (sx, sy) = (f64::from(width) / sz.0, f64::from(height) / sz.1);
        render_bitmap(
            page,
            (width, height),
            sx.min(sy),
            width > SMALL_THUMB_MAX_WIDTH,
            req.dark,
            &|cr| cr.scale(sx, sy),
        )?
    } else {
        let mut blank =
            cairo::ImageSurface::create(cairo::Format::ARgb32, width, height).map_err(cerr)?;
        crate::dark::composite_paper(&mut blank.data().map_err(cerr)?, req.dark);
        let st = blank.stride();
        (st, blank.take_data().map_err(cerr)?)
    };
    Ok(Thumbnail {
        req,
        width,
        height,
        stride,
        data,
    })
}

pub(crate) fn render_crop(
    page: &poppler::Page,
    req: CropReq,
) -> Result<Option<RenderedCrop>, String> {
    let ((pw, ph), (x, y, w, h)) = (page.size(), req.region_bp);
    if ![x, y, w, h, req.scale].into_iter().all(f64::is_finite)
        || req.scale <= 0.0
        || pw <= 0.0
        || ph <= 0.0
        || w <= 0.0
        || h <= 0.0
    {
        return Ok(None);
    }
    let (rx, ry, md) = (x.clamp(0.0, pw), y.clamp(0.0, ph), f64::from(MAX_CROP_DIM));
    let (rw, rh) = ((x + w).clamp(rx, pw) - rx, (y + h).clamp(ry, ph) - ry);
    if rw <= 0.0 || rh <= 0.0 {
        return Ok(None);
    }
    let s = req.scale.min(md / rw).min(md / rh);
    let (width, height) = (
        (rw * s).ceil().clamp(1.0, md) as i32,
        (rh * s).ceil().clamp(1.0, md) as i32,
    );
    let tf = |cr: &cairo::Context| {
        cr.scale(s, s);
        cr.translate(-rx, -ry);
    };
    let (stride, data) = render_bitmap(page, (width, height), s, true, req.dark, &tf)?;
    Ok(Some(RenderedCrop {
        req,
        width,
        height,
        stride,
        data,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LETTER: (f64, f64) = (612.0, 792.0);
    const LINES: &str =
        "0.4 w [3 3] 0 d 20 50.03 m 180 50.03 l S\n[] 0 d 3 w 20 150 m 180 150 l S\n";
    const TURNED: &str = "q 0.4 w 0.7071 0.7071 -0.7071 0.7071 100 100 cm 0 0 m 40 0 l S Q\n";
    fn at(s: f64) -> u16 {
        scale_q(s, 1.0)
    }
    fn green(d: &[u8], st: i32, x: usize, y: usize) -> u8 {
        (u32::from_ne_bytes(d[y * st as usize + x * 4..][..4].try_into().unwrap()) >> 8) as u8
    }
    fn page_at(doc: &poppler::Document, s: f64) -> Rendered {
        let k = PageKey {
            generation: 1,
            page: 0,
            scale_q: at(s),
            tile: None,
            dark: false,
        };
        render(&doc.page(0).unwrap(), k).unwrap().unwrap()
    }
    fn pdf(content: &str) -> poppler::Document {
        let objs = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> /Contents 4 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
        ];
        let (mut s, mut offs) = (String::from("%PDF-1.4\n"), Vec::new());
        for (i, b) in objs.iter().enumerate() {
            offs.push(s.len());
            s.push_str(&format!("{} 0 obj\n{b}\nendobj\n", i + 1));
        }
        let xref = s.len();
        s.push_str("xref\n0 5\n0000000000 65535 f \n");
        offs.iter()
            .for_each(|o| s.push_str(&format!("{o:010} 00000 n \n")));
        s.push_str(&format!(
            "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        ));
        poppler::Document::from_bytes(&glib::Bytes::from_owned(s.into_bytes()), None).unwrap()
    }

    #[test]
    fn scale_pixels_tiling_and_strokes() {
        macro_rules! chk { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        chk! {
            scale_q(1., 2.) => 2048; scale_q(1.3, 1.) => 1331; scale_q(0., 1.) => 1;
            scale_q(1e9, 1.) => u16::MAX; scale_q(f64::NAN, 1.) => SCALE_STEPS; scale_of(1536) => 1.5;
            page_pixels(LETTER, at(2.)) => (1224, 1584); tile_grid(LETTER, at(2.)) => None;
            tile_grid(LETTER, at(3.)) => Some((1, 5)); tile_size(LETTER, at(3.)) => Some((1836, 476));
            tile_grid((10., 40_000.), at(1.)) => Some((1, 2)); tile_size((10., 40_000.), at(1.)) => Some((10, 20_000));
            tile_grid(LETTER, at(6.75)) => Some((5, 5)); tile_grid(LETTER, at(15.)) => Some((9, 12));
            tile_grid((3e9, 100.), at(1.)) => Some((u16::MAX, 1));
            tiles_covering(LETTER, at(2.), (0, 0, 10, 10)) => None;
            tiles_covering(LETTER, at(3.), (100, 400, 300, 200)) => Some(vec![(0, 0), (0, 1)]);
            tiles_covering(LETTER, at(15.), (3000, 980, 100, 20)) => Some(vec![(2, 0), (3, 0), (2, 1), (3, 1)]);
            height_for_width(LETTER, 153) => 198; height_for_width((0., 612.), 100) => 1;
            height_for_width((10., 1e9), 100) => MAX_SURFACE_DIM;
        }
        for z in [0.6123, 1.0, 1.4853, 7.9999] {
            for ds in [1.0, 1.25, 2.0] {
                assert!((scale_of(scale_q(z, ds)) - z * ds).abs() * 1024.0 <= 0.5);
            }
        }
        for q in (24..=128).map(|e| e * (SCALE_STEPS / 8)) {
            let ((w, h), (cols, rows), (tw, th)) = (
                page_pixels(LETTER, q),
                tile_grid(LETTER, q).unwrap(),
                tile_size(LETTER, q).unwrap(),
            );
            assert!(tw * th * 4 <= TILE_BYTES as i32 && tw <= MAX_TILE_WIDTH);
            assert!(i32::from(rows) * th >= h && i32::from(rows) * th - h < i32::from(rows));
            if w <= MAX_TILE_WIDTH {
                assert_eq!((cols, tw), (1, w));
            } else {
                assert!(tw <= SQUARE_TILE && i32::from(cols) * tw - w < i32::from(cols));
            }
        }
        for q in [3.0, 8.0, 15.0].map(at) {
            let ((w, h), (cols, rows)) = (page_pixels(LETTER, q), tile_grid(LETTER, q).unwrap());
            let area: i64 = (0..rows)
                .flat_map(|r| (0..cols).map(move |c| tile_rect(LETTER, q, (c, r))))
                .map(|(_, _, tw, th)| i64::from(tw) * i64::from(th))
                .sum();
            assert_eq!(area, i64::from(w) * i64::from(h));
        }
        let (doc_t, doc_l) = (pdf(&format!("{LINES}{TURNED}")), pdf(LINES));
        let (bmp, lb) = (page_at(&doc_t, 1.5), page_at(&doc_l, 1.5));
        let g = |r: &Rendered, x, y| green(&r.data, r.stride, x, y);
        assert!(
            [5, 20, 38]
                .into_iter()
                .all(|k| g(&bmp, 150 + k, 149 - k) < 64)
        );
        assert_eq!((g(&bmp, 172, 129), g(&bmp, 168, 129)), (255, 255));
        let th = render_thumbnail(
            &doc_t.page(0).unwrap(),
            ThumbReq {
                generation: 1,
                page: 0,
                width: 300,
                dark: false,
            },
        )
        .unwrap();
        assert!(
            green(&th.data, th.stride, 170, 129) < 64 && (35..39).all(|x| g(&lb, x, 224) == 255)
        );
        assert_eq!(
            (g(&lb, 31, 224), g(&lb, 41, 224), g(&lb, 31, 225)),
            (0, 0, 255)
        );
        for scale in [0.8, 1.5, 3.0] {
            let p = doc_l.page(0).unwrap();
            let (sz, s) = (page_pixels(p.size(), at(scale)), scale_of(at(scale)));
            let mut scr = draw(
                &p,
                sz,
                cairo::Format::ARgb32,
                false,
                &|cr| cr.scale(s, s),
                0,
            )
            .unwrap();
            crate::dark::composite_paper(&mut scr.data().unwrap(), false);
            let scr = scr.data().unwrap().to_vec();
            assert!(page_at(&doc_l, scale).data[..] == scr[..]);
            if scale < THIN_STROKE_SCALE {
                assert!(page_at(&doc_t, scale).data[scr.len() / 2..] == scr[scr.len() / 2..]);
            }
        }
        let px = |r: [[u8; 5]; 3]| -> Vec<u8> {
            r.as_flattened()
                .iter()
                .flat_map(|&a| (u32::from(a) << 24).to_ne_bytes())
                .collect()
        };
        let screen = px([[255, 0, 0, 0, 0], [0, 0, 20, 0, 0], [0, 0, 0, 0, 0]]);
        let unadj = [255, 0, 0, 60, 90, 0, 60, 120, 60, 0, 90, 60, 0, 0, 0u8];
        let hl = px([
            [90, 0, 40, 200, 230],
            [40, 200, 230, 200, 40],
            [230, 200, 40, 0, 0],
        ]);
        assert!(
            lost_ink_bbox(&screen, 20, &unadj, 5, 5, 3).is_some()
                && lost_ink_bbox(&screen, 20, &[0; 15], 5, 5, 3).is_none()
        );
        let mut res = screen.clone();
        restore_strokes_rect(&mut res, 20, &unadj, 5, &hl, 20, (0, 0, 5, 3));
        assert_eq!(
            res,
            px([
                [255, 0, 0, 200, 230],
                [0, 200, 230, 200, 0],
                [230, 200, 0, 0, 0]
            ])
        );
        let p = doc_l.page(0).unwrap();
        let cr = |region_bp, scale, dark| {
            render_crop(
                &p,
                CropReq {
                    id: 42,
                    generation: 1,
                    page: 0,
                    region_bp,
                    scale,
                    dark,
                },
            )
            .unwrap()
        };
        let (c, d) = (
            cr((40., 40., 80., 20.), 2., false).unwrap(),
            cr((40., 40., 80., 20.), 2., true).unwrap(),
        );
        assert_eq!(
            (
                c.width,
                c.height,
                green(&c.data, c.stride, 80, 2),
                green(&c.data, c.stride, 80, 20)
            ),
            (160, 40, 255, 0)
        );
        assert!(green(&d.data, d.stride, 80, 2) < 64 && green(&d.data, d.stride, 80, 20) > 190);
        assert!(
            cr((-10., -10., 50., 50.), 1., false).unwrap().width == 40
                && cr((250., 0., 50., 50.), 2., false).is_none()
        );
    }
}
