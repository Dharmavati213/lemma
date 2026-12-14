//! PDF page rasterization, single-pass ink cropping, and alpha/colour classification.
const MAX_PIXELS: f64 = 16.0 * 1024.0 * 1024.0;
const CHROMA: u32 = 60;
const MIN_COLOURED: usize = 12;

crate::pub_types! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Pixels { Alpha(Vec<u8>), Bgra(Vec<u8>) }
    #[derive(Clone, Debug, PartialEq)]
    pub struct Image { pub width: u32, pub height: u32, pub px_per_pt: f64, pub pixels: Pixels }
}
impl Image {
    crate::getters! {
        byte_size(&self) -> usize => match &self.pixels { Pixels::Alpha(p) | Pixels::Bgra(p) => p.len() };
        stride(&self) -> usize => self.width as usize * if self.is_mask() { 1 } else { 4 };
        is_mask(&self) -> bool => matches!(self.pixels, Pixels::Alpha(_));
    }
}
fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

pub fn rasterize(pdf: Vec<u8>, px_per_pt: f64, margin_pt: f64) -> Result<Image, String> {
    let doc = poppler::Document::from_bytes(&glib::Bytes::from_owned(pdf), None).map_err(err)?;
    let page = doc.page(0).ok_or("the preview has no page")?;
    let (wp, hp) = page.size();
    let mut sc = px_per_pt.clamp(0.1, 16.0).min(16_384.0 / wp.max(hp));
    if wp * hp * sc * sc > MAX_PIXELS {
        sc = (MAX_PIXELS / (wp * hp)).sqrt();
    }
    let (w, h) = (
        (wp * sc).ceil().max(1.0) as usize,
        (hp * sc).ceil().max(1.0) as usize,
    );
    let mut surf =
        cairo::ImageSurface::create(cairo::Format::ARgb32, w as i32, h as i32).map_err(err)?;
    let cr = cairo::Context::new(&surf).map_err(err)?;
    cr.scale(sc, sc);
    page.render(&cr);
    cr.status().map_err(err)?;
    drop(cr);
    surf.flush();
    let (st, data) = (surf.stride() as usize, surf.data().map_err(err)?);
    let (mut x0, mut y0, mut x1, mut y1, mut col) = (w, h, 0, 0, 0);
    for y in 0..h {
        let (mut rx0, mut rx1) = (w, 0);
        for (x, p) in data[y * st..y * st + w * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
        {
            if u32::from_ne_bytes(*p) == 0 || p[3] == 0 {
                continue;
            }
            (rx0, rx1) = (rx0.min(x), x + 1);
            if col < MIN_COLOURED && p[3] >= 96 {
                let [b, g, r, a] = p.map(u32::from);
                col += usize::from((r.max(g).max(b) - r.min(g).min(b)) * 255 > CHROMA * a);
            }
        }
        if rx0 < w {
            (y0, y1, x0, x1) = (y0.min(y), y + 1, x0.min(rx0), x1.max(rx1));
        }
    }
    if y0 == h {
        return Err("the formula has no ink".into());
    }
    let m = (margin_pt * sc).round() as usize;
    let (x0, y0, x1, y1) = (
        x0.saturating_sub(m),
        y0.saturating_sub(m),
        (x1 + m).min(w),
        (y1 + m).min(h),
    );
    let (cw, ch, colored) = (x1 - x0, y1 - y0, col >= MIN_COLOURED);
    let mut out = Vec::with_capacity(cw * ch * if colored { 4 } else { 1 });
    for y in y0..y1 {
        let slice = &data[y * st + x0 * 4..y * st + x1 * 4];
        if colored {
            out.extend_from_slice(slice);
        } else {
            for p in slice.as_chunks::<4>().0 {
                let [b, g, r, a] = p.map(u32::from);
                out.push(a.saturating_sub((2126 * r + 7152 * g + 722 * b) / 10000) as u8);
            }
        }
    }
    let pixels = if colored {
        Pixels::Bgra(out)
    } else {
        Pixels::Alpha(out)
    };
    Ok(Image {
        width: cw as u32,
        height: ch as u32,
        px_per_pt: sc,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pdf(w: f64, h: f64, r: Option<(f64, f64, f64, f64, [f64; 3])>) -> Vec<u8> {
        let c = r.map_or(String::new(), |(x, y, rw, rh, [r, g, b])| {
            format!("{r} {g} {b} rg {x} {} {rw} {rh} re f\n", h - y - rh)
        });
        let objs = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Contents 4 0 R >>"),
            format!("<< /Length {} >>\nstream\n{c}endstream", c.len()),
        ];
        let (mut out, mut offs) = (String::from("%PDF-1.4\n"), Vec::new());
        for (i, b) in objs.iter().enumerate() {
            offs.push(out.len());
            out.push_str(&format!("{} 0 obj\n{b}\nendobj\n", i + 1));
        }
        let xref = out.len();
        out.push_str("xref\n0 5\n0000000000 65535 f \n");
        offs.iter()
            .for_each(|o| out.push_str(&format!("{o:010} 00000 n \n")));
        out.push_str(&format!(
            "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        ));
        out.into_bytes()
    }
    #[test]
    fn masks_grey_colour_errors_and_scaling() {
        let mk = |w, h, r, s, m| rasterize(pdf(w, h, r), s, m).unwrap();
        let i = mk(200., 100., Some((50., 20., 40., 10., [0.; 3])), 2., 1.);
        assert!(
            i.is_mask() && (i.width, i.height, i.stride(), i.byte_size()) == (84, 24, 84, 2016)
        );
        assert!(matches!(&i.pixels, Pixels::Alpha(p) if (p[0], p[12 * 84 + 40]) == (0, 255)));
        let g = mk(100., 100., Some((10., 10., 20., 20., [0.5; 3])), 1., 0.);
        assert!(
            matches!(&g.pixels, Pixels::Alpha(p) if (120..=136).contains(&p[10 * g.width as usize + 10]))
        );
        let r = mk(
            100.,
            100.,
            Some((10., 10., 20., 20., [0.8, 0.1, 0.1])),
            1.,
            0.,
        );
        assert!(
            !r.is_mask()
                && matches!(&r.pixels, Pixels::Bgra(p) if p.len() == 1600 && (24..=27).contains(&p[0]) && (p[2], p[3]) == (204, 255))
        );
        assert!(
            rasterize(pdf(50., 50., None), 1., 1.).is_err()
                && rasterize(b"x".into(), 1., 1.).is_err()
        );
        let b = mk(4000., 4000., Some((0., 0., 4000., 4000., [0.; 3])), 4., 0.);
        assert!(f64::from(b.width) * f64::from(b.height) <= MAX_PIXELS * 1.01 && b.px_per_pt < 4.0);
    }
}
