//! Dark mode for page bitmaps: CSS `invert(1) hue-rotate(180deg)` mapped into [`PAPER`]..[`INK`].

use std::sync::OnceLock;

pub const PAPER: f32 = 0.16;
pub const INK: f32 = 0.92;
pub const HUE_180: [[f32; 3]; 3] = [
    [-0.574, 1.430, 0.144],
    [0.426, 0.430, 0.144],
    [0.426, 1.430, -0.856],
];

/// Maps straight RGB in `0..=1` into dark mode.
pub fn darken_rgb(rgb: [f32; 3]) -> [f32; 3] {
    let c = INK - PAPER;
    HUE_180.map(|r| (INK - c * (r[0] * rgb[0] + r[1] * rgb[1] + r[2] * rgb[2])).clamp(0.0, 1.0))
}

const ALPHA_MASK: u32 = u32::from_ne_bytes([0, 0, 0, 255]);
const PAPER_PX: [u8; 4] = [41, 41, 41, 255];
const BASE: i32 = (INK * 255.0 * 256.0 + 0.5) as i32 + 128;

type Lut = [[[i32; 256]; 3]; 3];
fn lut() -> &'static Lut {
    static T: OnceLock<Lut> = OnceLock::new();
    T.get_or_init(|| {
        let (c, mut t) = (INK - PAPER, [[[0i32; 256]; 3]; 3]);
        for (ci, row) in HUE_180.iter().enumerate() {
            for (j, &h) in row.iter().enumerate() {
                for (v, e) in t[ci][j].iter_mut().enumerate() {
                    *e = (c * h * v as f32 * 256.0).round() as i32;
                }
            }
        }
        t
    })
}

#[inline(always)]
fn opaque(t: &Lut, b: u8, g: u8, r: u8) -> [u8; 4] {
    let ch = |c: usize| {
        let s = t[c][0][usize::from(r)] + t[c][1][usize::from(g)] + t[c][2][usize::from(b)];
        ((BASE - s) >> 8).clamp(0, 255) as u8
    };
    [ch(2), ch(1), ch(0), 255]
}

#[cold]
#[inline(never)]
fn darken_translucent(px: &mut [u8; 4]) {
    let [b, g, r, a] = *px;
    if a == 0 {
        px[..3].fill(0);
        return;
    }
    let alpha = f32::from(a) / 255.0;
    let s = |v: u8| (f32::from(v) / 255.0 / alpha).min(1.0);
    let out = darken_rgb([s(r), s(g), s(b)]);
    let p = |v: f32| (v * alpha * 255.0).round() as u8;
    *px = [p(out[2]), p(out[1]), p(out[0]), a];
}

#[inline(always)]
fn darken_px(t: &Lut, px: &mut [u8; 4]) {
    if px[3] == 255 {
        *px = opaque(t, px[0], px[1], px[2]);
    } else {
        darken_translucent(px);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_darken_rgb8(
    b: std::arch::x86_64::__m256i,
    g: std::arch::x86_64::__m256i,
    r: std::arch::x86_64::__m256i,
) -> std::arch::x86_64::__m256i {
    use std::arch::x86_64::*;
    const C: f32 = (INK - PAPER) * 256.0;
    let (zero, ff) = (_mm256_setzero_si256(), _mm256_set1_epi32(255));
    let (alpha, base) = (
        _mm256_set1_epi32(0xFF00_0000u32 as i32),
        _mm256_set1_epi32(BASE),
    );
    let (bf, gf, rf) = (
        _mm256_cvtepi32_ps(b),
        _mm256_cvtepi32_ps(g),
        _mm256_cvtepi32_ps(r),
    );
    let term = |v, h: f32| _mm256_cvtps_epi32(_mm256_mul_ps(v, _mm256_set1_ps(C * h)));
    let (r0, r1, g0) = (
        term(rf, HUE_180[0][0]),
        term(rf, HUE_180[1][0]),
        term(gf, HUE_180[0][1]),
    );
    let (g1, b0) = (term(gf, HUE_180[1][1]), term(bf, HUE_180[0][2]));
    // -0.001 breaks the sole exact -.5 half-to-even tie at v=196 to match f32::round().
    let b2 = _mm256_cvtps_epi32(_mm256_add_ps(
        _mm256_mul_ps(bf, _mm256_set1_ps(C * HUE_180[2][2])),
        _mm256_set1_ps(-0.001),
    ));
    let ch = |x, y, z| {
        let s = _mm256_sub_epi32(base, _mm256_add_epi32(_mm256_add_epi32(x, y), z));
        _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(s, 8), zero), ff)
    };
    let (bo, go, ro) = (ch(r1, g0, b2), ch(r1, g1, b0), ch(r0, g0, b0));
    let lo = _mm256_or_si256(bo, _mm256_slli_epi32(go, 8));
    _mm256_or_si256(lo, _mm256_or_si256(_mm256_slli_epi32(ro, 16), alpha))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn darken_bgra_avx2(data: &mut [u8]) {
    use std::arch::x86_64::*;
    let (octs, rem) = data.as_chunks_mut::<4>().0.as_chunks_mut::<8>();
    let (ones, ff) = (_mm256_set1_epi32(-1), _mm256_set1_epi32(255));
    let (alpha, paper) = (
        _mm256_set1_epi32(0xFF00_0000u32 as i32),
        _mm256_set1_epi32(i32::from_ne_bytes(PAPER_PX)),
    );
    let mut t: Option<&Lut> = None;
    for o in octs {
        let ptr = o.as_mut_ptr().cast::<__m256i>();
        let v = unsafe { _mm256_loadu_si256(ptr) };
        if _mm256_testc_si256(v, ones) != 0 {
            unsafe { _mm256_storeu_si256(ptr, paper) };
        } else if _mm256_testc_si256(v, alpha) != 0 {
            let b = _mm256_and_si256(v, ff);
            let g = _mm256_and_si256(_mm256_srli_epi32(v, 8), ff);
            let r = _mm256_and_si256(_mm256_srli_epi32(v, 16), ff);
            unsafe { _mm256_storeu_si256(ptr, avx2_darken_rgb8(b, g, r)) };
        } else {
            let tbl = *t.get_or_insert_with(lut);
            o.iter_mut().for_each(|px| darken_px(tbl, px));
        }
    }
    if !rem.is_empty() {
        let tbl = *t.get_or_insert_with(lut);
        rem.iter_mut().for_each(|px| darken_px(tbl, px));
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn composite_paper_avx2(data: &mut [u8], dark: bool) {
    use std::arch::x86_64::*;
    let (octs, rem) = data.as_chunks_mut::<4>().0.as_chunks_mut::<8>();
    let (ff, alpha) = (
        _mm256_set1_epi32(255),
        _mm256_set1_epi32(0xFF00_0000u32 as i32),
    );
    let bg = _mm256_set1_epi32(i32::from_ne_bytes(if dark { PAPER_PX } else { [255; 4] }));
    for o in octs {
        let ptr = o.as_mut_ptr().cast::<__m256i>();
        let v = unsafe { _mm256_loadu_si256(ptr) };
        if _mm256_testz_si256(v, v) != 0 {
            unsafe { _mm256_storeu_si256(ptr, bg) };
            continue;
        }
        let inv = _mm256_sub_epi32(ff, _mm256_srli_epi32(v, 24));
        let add = |c| _mm256_min_epi32(_mm256_add_epi32(c, inv), ff);
        let b = add(_mm256_and_si256(v, ff));
        let g = add(_mm256_and_si256(_mm256_srli_epi32(v, 8), ff));
        let r = add(_mm256_and_si256(_mm256_srli_epi32(v, 16), ff));
        let out = if dark {
            unsafe { avx2_darken_rgb8(b, g, r) }
        } else {
            let lo = _mm256_or_si256(b, _mm256_slli_epi32(g, 8));
            _mm256_or_si256(lo, _mm256_or_si256(_mm256_slli_epi32(r, 16), alpha))
        };
        unsafe { _mm256_storeu_si256(ptr, out) };
    }
    if !rem.is_empty() {
        composite_paper_scalar(rem, dark);
    }
}

fn composite_paper_scalar(pxs: &mut [[u8; 4]], dark: bool) {
    let (t, bg) = (lut(), if dark { PAPER_PX } else { [255; 4] });
    for px in pxs {
        if u32::from_ne_bytes(*px) == 0 {
            *px = bg;
            continue;
        }
        let inv = 255 - px[3];
        let (b, g, r) = (
            px[0].saturating_add(inv),
            px[1].saturating_add(inv),
            px[2].saturating_add(inv),
        );
        *px = if dark {
            opaque(t, b, g, r)
        } else {
            [b, g, r, 255]
        };
    }
}

/// Applies dark mode in place to BGRA premultiplied pixels; alpha is unchanged.
pub fn darken_bgra(data: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        let n = if data.len() >= (6 << 20) {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
        } else {
            1
        };
        if n > 1 {
            let chunk = ((data.len() / n) + 31) & !31;
            std::thread::scope(|s| {
                for part in data.chunks_mut(chunk) {
                    // SAFETY: AVX2 verified at runtime; chunk is a multiple of 32 bytes.
                    s.spawn(|| unsafe { darken_bgra_avx2(part) });
                }
            });
        } else {
            // SAFETY: AVX2 verified at runtime.
            unsafe { darken_bgra_avx2(data) };
        }
        return;
    }
    let t = lut();
    let (quads, rem) = data.as_chunks_mut::<4>().0.as_chunks_mut::<4>();
    for q in quads {
        let a = u32::from_ne_bytes(q[0])
            & u32::from_ne_bytes(q[1])
            & u32::from_ne_bytes(q[2])
            & u32::from_ne_bytes(q[3]);
        if a == u32::MAX {
            *q = [PAPER_PX; 4];
        } else if (a & ALPHA_MASK) == ALPHA_MASK {
            q.iter_mut()
                .for_each(|px| *px = opaque(t, px[0], px[1], px[2]));
        } else {
            q.iter_mut().for_each(|px| darken_px(t, px));
        }
    }
    rem.iter_mut().for_each(|px| darken_px(t, px));
}

/// Fused single-pass `DestOver` white paper composite + optional dark-mode transform on transparent ARGB32.
pub(crate) fn composite_paper(data: &mut [u8], dark: bool) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 verified at runtime.
        unsafe { composite_paper_avx2(data, dark) };
        return;
    }
    composite_paper_scalar(data.as_chunks_mut::<4>().0, dark);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paper_ink_hues_translucent_and_float_match() {
        let lvl = |v: f32| (v * 255.0).round() as u8;
        let mut d = vec![255, 255, 255, 255, 0, 0, 0, 255, 0, 0, 0, 0];
        darken_bgra(&mut d);
        assert_eq!(
            (&d[..4], &d[4..8], &d[8..]),
            (
                &[lvl(PAPER), lvl(PAPER), lvl(PAPER), 255][..],
                &[lvl(INK), lvl(INK), lvl(INK), 255][..],
                &[0, 0, 0, 0][..]
            )
        );
        let mut h = [26, 26, 204, 255, 204, 26, 26, 255];
        darken_bgra(&mut h);
        assert!(h[2] > h[1] && h[2] > h[0] && h[4] > h[5] && h[4] > h[6]);
        let mut semi = [128, 128, 128, 128];
        darken_bgra(&mut semi);
        assert!(
            semi[..3]
                .iter()
                .all(|v| v.abs_diff((PAPER * 128.0).round() as u8) <= 1)
                && semi[3] == 128
        );
        let mut worst = 0;
        for r in (0..=255u8).step_by(15) {
            for g in (0..=255u8).step_by(17) {
                for b in (0..=255u8).step_by(51) {
                    let mut px = [b, g, r, 255];
                    darken_bgra(&mut px);
                    let w = darken_rgb([r, g, b].map(|v| f32::from(v) / 255.0)).map(lvl);
                    for (got, want) in [px[2], px[1], px[0]].into_iter().zip(w) {
                        worst = worst.max(got.abs_diff(want));
                    }
                    assert_eq!(px[3], 255);
                }
            }
        }
        assert!(worst <= 1);
    }
}
