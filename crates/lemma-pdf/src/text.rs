//! Page text extraction, hit-testing, selection geometry, content margins, and metadata/identifiers.

use glib::translate::ToGlibPtr;
use poppler::ffi;
use std::{ptr, slice};

pub(crate) type CharBox = (f64, f64, f64, f64);
const HIT_Y_PAD_BP: f64 = 2.5;
const HIT_X_TOL_BP: f64 = 12.0;

crate::pub_structs! {
    #[derive(Clone, Debug, PartialEq)]
    pub struct TextLine { pub start: usize, pub end: usize, pub bbox: (f64, f64, f64, f64) }
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct PageText { pub chars: Vec<char>, pub boxes: Vec<(f64, f64, f64, f64)>, pub lines: Vec<TextLine> }
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct PdfMetadata { pub title: Option<String>, pub author: Option<String>, pub subject: Option<String>, pub identifiers: Vec<String> }
}

/// Merges character boxes across lines in `first..=last`, skipping indices where `skip(i)` is true.
pub(crate) fn merge_boxes(
    chars: &[char],
    boxes: &[CharBox],
    first: usize,
    last: usize,
    skip: impl Fn(usize) -> bool,
) -> Vec<CharBox> {
    let (mut out, mut cur) = (Vec::new(), None::<CharBox>);
    let flush = |cur: &mut Option<CharBox>, out: &mut Vec<CharBox>| {
        if let Some((x1, y1, x2, y2)) = cur.take()
            && x2 > x1
            && y2 > y1
        {
            out.push((x1, y1, x2 - x1, y2 - y1));
        }
    };
    for i in first..=last.min(chars.len().saturating_sub(1)) {
        if chars[i] == '\n' {
            flush(&mut cur, &mut out);
        } else if !skip(i) {
            cur = Some(cur.map_or(boxes[i], |acc| union_box(acc, boxes[i])));
        }
    }
    flush(&mut cur, &mut out);
    out
}

impl PageText {
    pub fn from_parts(chars: Vec<char>, mut boxes: Vec<(f64, f64, f64, f64)>) -> Self {
        if boxes.len() != chars.len() {
            if !boxes.is_empty() {
                tracing::warn!(
                    "layout len ({}) != chars ({}); dropping boxes",
                    boxes.len(),
                    chars.len()
                );
                boxes.clear();
            }
        } else {
            boxes
                .iter_mut()
                .for_each(|b| *b = (b.0.min(b.2), b.1.min(b.3), b.0.max(b.2), b.1.max(b.3)));
        }
        let lines = build_lines(&chars, &boxes);
        Self {
            chars,
            boxes,
            lines,
        }
    }
    pub fn has_boxes(&self) -> bool {
        !self.chars.is_empty() && self.boxes.len() == self.chars.len()
    }
    pub fn line_index_at(&self, ci: usize) -> Option<usize> {
        let pos = self.lines.partition_point(|l| l.end <= ci);
        self.lines
            .get(pos)
            .filter(|l| ci >= l.start && ci < l.end)
            .map(|_| pos)
    }

    pub fn hit_char(&self, x: f64, y: f64) -> Option<usize> {
        if !self.has_boxes() || !x.is_finite() || !y.is_finite() {
            return None;
        }
        let mut cands: Vec<_> = self
            .lines
            .iter()
            .enumerate()
            .filter_map(|(li, l)| {
                let (x1, y1, x2, y2) = l.bbox;
                let ok = x2 > x1
                    && y2 > y1
                    && y >= y1 - HIT_Y_PAD_BP
                    && y <= y2 + HIT_Y_PAD_BP
                    && x >= x1 - HIT_X_TOL_BP
                    && x <= x2 + HIT_X_TOL_BP;
                ok.then(|| {
                    (
                        li,
                        dist(x, x1, x2),
                        dist(y, y1, y2),
                        (y - 0.5 * (y1 + y2)).abs(),
                    )
                })
            })
            .collect();
        cands.sort_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then_with(|| a.2.total_cmp(&b.2))
                .then_with(|| a.3.total_cmp(&b.3))
        });
        for &(li, _, _, _) in &cands {
            let (mut exact, mut near) = (None::<(usize, f64)>, None::<(usize, f64, f64)>);
            for i in self.lines[li].start..self.lines[li].end {
                let (x1, y1, x2, y2) = self.boxes[i];
                if x2 <= x1 && y2 <= y1 {
                    continue;
                }
                let (dx, dy, cdx) = (
                    dist(x, x1, x2),
                    dist(y, y1, y2),
                    (x - 0.5 * (x1 + x2)).abs(),
                );
                if dx == 0.0 && dy <= HIT_Y_PAD_BP && exact.is_none_or(|(_, b)| dy + 0.01 * cdx < b)
                {
                    exact = Some((i, dy + 0.01 * cdx));
                }
                if dx <= HIT_X_TOL_BP
                    && near.is_none_or(|(_, bd, bc)| dx < bd || (dx == bd && cdx < bc))
                {
                    near = Some((i, dx, cdx));
                }
            }
            if let Some(i) = exact.map(|e| e.0).or_else(|| near.map(|n| n.0)) {
                return Some(i);
            }
        }
        None
    }

    pub fn selection_rects(&self, a: usize, b: usize) -> Vec<(f64, f64, f64, f64)> {
        if !self.has_boxes() {
            return Vec::new();
        }
        merge_boxes(&self.chars, &self.boxes, a.min(b), a.max(b), |i| {
            self.boxes[i].2 <= self.boxes[i].0 || self.boxes[i].3 <= self.boxes[i].1
        })
    }

    pub fn selected_text(&self, a: usize, b: usize) -> String {
        if self.chars.is_empty() {
            return String::new();
        }
        let (first, last) = (a.min(b), a.max(b).min(self.chars.len() - 1));
        let (med, mut out, mut i) = (
            median_line_height(&self.lines),
            String::with_capacity(last - first + 1),
            first,
        );
        while i <= last {
            let c = self.chars[i];
            if matches!(c, '-' | '\u{2010}' | '\u{ad}')
                && i > first
                && self.chars[i - 1].is_alphabetic()
                && i + 2 <= last
                && self.chars[i + 1] == '\n'
                && self.chars[i + 2].is_alphabetic()
                && !self.is_para_break(i + 1, med)
            {
                i += 2;
                continue;
            }
            if c == '\n' {
                let (mut next, mut extra) = (i + 1, 0usize);
                while next <= last && matches!(self.chars[next], '\n' | ' ' | '\t') {
                    extra += usize::from(self.chars[next] == '\n');
                    next += 1;
                }
                if extra > 0 || self.is_para_break(i, med) {
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    if !out.is_empty() && !out.ends_with("\n\n") {
                        out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
                    }
                } else if !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
                i = if extra > 0 { next } else { i + 1 };
                continue;
            }
            out.push(c);
            i += 1;
        }
        out
    }

    pub fn word_span_at(&self, idx: usize) -> (usize, usize) {
        if self.chars.is_empty() {
            return (0, 0);
        }
        let idx = idx.min(self.chars.len() - 1);
        let pred: fn(char) -> bool = match self.chars[idx] {
            c if c.is_alphanumeric() || c == '_' => |ch| ch.is_alphanumeric() || ch == '_',
            c if c.is_whitespace() && c != '\n' => |ch| ch.is_whitespace() && ch != '\n',
            _ => return (idx, idx),
        };
        let (mut s, mut e) = (idx, idx);
        while s > 0 && pred(self.chars[s - 1]) {
            s -= 1;
        }
        while e + 1 < self.chars.len() && pred(self.chars[e + 1]) {
            e += 1;
        }
        (s, e)
    }

    pub fn line_span_at(&self, idx: usize) -> (usize, usize) {
        if self.chars.is_empty() {
            return (0, 0);
        }
        let idx = idx.min(self.chars.len() - 1);
        self.line_index_at(idx)
            .or_else(|| idx.checked_sub(1).and_then(|p| self.line_index_at(p)))
            .map_or((idx, idx), |i| {
                let l = &self.lines[i];
                (l.start, l.end.saturating_sub(1).max(l.start))
            })
    }

    pub fn content_bbox(&self, (pw, ph): (f64, f64)) -> Option<(f64, f64, f64, f64)> {
        if !self.has_boxes() || pw <= 0.0 || ph <= 0.0 {
            return None;
        }
        self.chars
            .iter()
            .zip(&self.boxes)
            .filter_map(|(&c, &(x1, y1, x2, y2))| {
                let cl = (
                    x1.clamp(0., pw),
                    y1.clamp(0., ph),
                    x2.clamp(0., pw),
                    y2.clamp(0., ph),
                );
                (!c.is_whitespace() && x2 > x1 && y2 > y1 && cl.2 > cl.0 && cl.3 > cl.1)
                    .then_some(cl)
            })
            .reduce(union_box)
    }

    fn is_para_break(&self, nl: usize, med: f64) -> bool {
        let Some(pi) = (self.has_boxes() && nl > 0)
            .then(|| self.line_index_at(nl - 1))
            .flatten()
        else {
            return false;
        };
        let Some(next) = self.lines.get(pi + 1) else {
            return false;
        };
        let prev = &self.lines[pi];
        prev.bbox.3 > prev.bbox.1
            && next.bbox.3 > next.bbox.1
            && (next.bbox.1 - prev.bbox.3) > (0.75 * med).max(8.0)
    }
}

pub fn compute_content_margins(boxes: &[(f64, f64, f64, f64)]) -> Option<(f64, f64, f64, f64)> {
    let mut cols: [Vec<f64>; 4] = std::array::from_fn(|_| Vec::with_capacity(boxes.len()));
    for &(l, t, r, b) in boxes {
        if [l, t, r, b].into_iter().all(f64::is_finite) && r > l && b > t {
            cols.iter_mut()
                .zip([l, t, r, b])
                .for_each(|(c, v)| c.push(v.clamp(0.0, 1.0)));
        }
    }
    let n = cols[0].len();
    if n == 0 {
        return None;
    }
    cols.iter_mut().for_each(|c| c.sort_by(f64::total_cmp));
    let tr = usize::from(n >= 5);
    let (l, t, r, b) = (
        cols[0][tr],
        cols[1][tr],
        cols[2][n - 1 - tr],
        cols[3][n - 1 - tr],
    );
    (r > l && b > t).then_some((l, t, r, b))
}

pub(crate) fn extract_page_text(page: &poppler::Page) -> PageText {
    let chars: Vec<char> = page.text().map(|t| t.chars().collect()).unwrap_or_default();
    if chars.is_empty() {
        PageText::default()
    } else {
        PageText::from_parts(chars, text_layout(page))
    }
}

pub(crate) fn text_layout(page: &poppler::Page) -> Vec<CharBox> {
    let (mut rects, mut n) = (ptr::null_mut::<ffi::PopplerRectangle>(), 0);
    // SAFETY: `page` is live; out-parameters are valid.
    if unsafe { ffi::poppler_page_get_text_layout(page.to_glib_none().0, &mut rects, &mut n) }
        == glib::ffi::GFALSE
        || rects.is_null()
    {
        return Vec::new();
    }
    // SAFETY: poppler returned `n` rectangles owned by us, freed immediately after copying.
    let boxes = unsafe { slice::from_raw_parts(rects, n as usize) }
        .iter()
        .map(|r| (r.x1, r.y1, r.x2, r.y2))
        .collect();
    unsafe { glib::ffi::g_free(rects.cast()) };
    boxes
}

pub(crate) fn extract_metadata(doc: &poppler::Document) -> PdfMetadata {
    let clean =
        |s: Option<glib::GString>| s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let (title, author, subject) = (
        clean(doc.title()),
        clean(doc.author()),
        clean(doc.subject()),
    );
    let mut scan = subject.clone().unwrap_or_default();
    scan.push('\n');
    for i in 0..doc.n_pages().clamp(0, 2) {
        if let Some(t) = doc.page(i).and_then(|p| p.text()) {
            scan.push_str(&t);
            scan.push('\n');
        }
    }
    PdfMetadata {
        title,
        author,
        subject,
        identifiers: detect_identifiers(&scan),
    }
}

pub fn detect_identifiers(text: &str) -> Vec<String> {
    let (b, mut out, mut i) = (text.as_bytes(), Vec::<String>::new(), 0);
    let mut push = |id: String| {
        if !out.contains(&id) {
            out.push(id);
        }
    };
    while i < b.len() {
        let (rem, ws) = (b.len() - i, i == 0 || !b[i - 1].is_ascii_alphanumeric());
        if rem >= 6 && ws && b[i..i + 6].eq_ignore_ascii_case(b"arxiv:") {
            let mut j = i + 6;
            while b.get(j) == Some(&b' ') {
                j += 1;
            }
            if let Some((id, end)) = parse_arxiv(text, j) {
                push(format!("arXiv:{id}"));
                i = end;
                continue;
            }
        }
        if rem >= 14
            && b[i..i + 10].eq_ignore_ascii_case(b"arxiv.org/")
            && (b[i + 10..i + 14].eq_ignore_ascii_case(b"abs/")
                || b[i + 10..i + 14].eq_ignore_ascii_case(b"pdf/"))
            && let Some((id, end)) = parse_arxiv(text, i + 14)
        {
            let id = id.strip_suffix(".pdf").unwrap_or(id);
            if !id.is_empty() {
                push(format!("arXiv:{id}"));
                i = end;
                continue;
            }
        }
        if rem >= 8
            && ws
            && &b[i..i + 3] == b"10."
            && let Some((doi, end)) = parse_doi(text, i)
        {
            push(doi.into());
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

fn parse_arxiv(text: &str, start: usize) -> Option<(&str, usize)> {
    let b = text.as_bytes();
    if start >= b.len() {
        return None;
    }
    let finish = |mut end: usize| {
        if end + 1 < b.len() && matches!(b[end], b'v' | b'V') && b[end + 1].is_ascii_digit() {
            end += 2;
            while end < b.len() && b[end].is_ascii_digit() {
                end += 1;
            }
        }
        (!b.get(end).is_some_and(u8::is_ascii_alphanumeric))
            .then(|| strip_punct(&text[start..end]))
            .filter(|s| !s.is_empty())
            .map(|s| (s, end))
    };
    if b.len() - start >= 9
        && b[start..start + 4].iter().all(u8::is_ascii_digit)
        && b[start + 4] == b'.'
    {
        let mut j = start + 5;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if matches!(j - (start + 5), 4 | 5)
            && let Some(r) = finish(j)
        {
            return Some(r);
        }
    }
    if b[start].is_ascii_alphabetic() {
        let mut j = start;
        while j < b.len() && (b[j].is_ascii_alphabetic() || matches!(b[j], b'-' | b'.')) {
            j += 1;
        }
        if j > start
            && j + 8 <= b.len()
            && b[j] == b'/'
            && b[j + 1..j + 8].iter().all(u8::is_ascii_digit)
        {
            return finish(j + 8);
        }
    }
    None
}

fn parse_doi(text: &str, start: usize) -> Option<(&str, usize)> {
    let (b, mut j) = (text.as_bytes(), start + 3);
    while j < b.len() && b[j].is_ascii_digit() {
        j += 1;
    }
    if !(4..=9).contains(&(j - (start + 3))) {
        return None;
    }
    while b.get(j) == Some(&b'.') && b.get(j + 1).is_some_and(u8::is_ascii_digit) {
        j += 1;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
    }
    if b.get(j) != Some(&b'/') {
        return None;
    }
    let suf = j + 1;
    j = suf;
    while j < b.len() && b[j].is_ascii_graphic() && !b"<>\"'{}|\\^`".contains(&b[j]) {
        j += 1;
    }
    let c = (j > suf).then(|| strip_punct(&text[start..j]))?;
    (c.find('/')? + 1 < c.len()).then_some((c, j))
}

fn strip_punct(mut s: &str) -> &str {
    loop {
        if let Some(r) = s.strip_suffix(['.', ',', ';', ':', ']', '}']) {
            s = r;
        } else if let Some(r) = s.strip_suffix(')')
            && s.bytes().filter(|&b| b == b')').count() > s.bytes().filter(|&b| b == b'(').count()
        {
            s = r;
        } else {
            return s;
        }
    }
}

fn build_lines(chars: &[char], boxes: &[CharBox]) -> Vec<TextLine> {
    let (hb, mut lines, mut start) = (boxes.len() == chars.len(), Vec::new(), 0);
    let mut push = |s: usize, e: usize| {
        if s < e {
            let bbox = if hb {
                boxes[s..e]
                    .iter()
                    .copied()
                    .filter(|b| b.2 > b.0 && b.3 > b.1)
                    .reduce(union_box)
                    .unwrap_or_default()
            } else {
                (0., 0., 0., 0.)
            };
            lines.push(TextLine {
                start: s,
                end: e,
                bbox,
            });
        }
    };
    for (i, &c) in chars.iter().enumerate() {
        if c == '\n' {
            push(start, i);
            start = i + 1;
        }
    }
    push(start, chars.len());
    lines
}

pub(crate) fn median_line_height(lines: &[TextLine]) -> f64 {
    let mut h: Vec<f64> = lines
        .iter()
        .map(|l| l.bbox.3 - l.bbox.1)
        .filter(|&v| v > 1.0 && v.is_finite())
        .collect();
    if h.is_empty() {
        12.0
    } else {
        h.sort_by(f64::total_cmp);
        h[h.len() / 2]
    }
}
fn union_box(a: CharBox, b: CharBox) -> CharBox {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}
fn dist(v: f64, lo: f64, hi: f64) -> f64 {
    (lo - v).max(v - hi).max(0.0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn layout_lines(lines: &[(&str, f64, f64)]) -> PageText {
        let (mut chars, mut boxes) = (Vec::new(), Vec::new());
        for (li, &(t, x0, y0)) in lines.iter().enumerate() {
            if li > 0 {
                chars.push('\n');
                boxes.push((0., 0., 0., 0.));
            }
            for (ci, c) in t.chars().enumerate() {
                let x = x0 + ci as f64 * 6.0;
                chars.push(c);
                boxes.push((x, y0, x + 6.0, y0 + 10.0));
            }
        }
        PageText::from_parts(chars, boxes)
    }

    #[test]
    fn hit_selection_spans_margins_and_identifiers() {
        let pt = layout_lines(&[
            ("Hello world", 72., 100.),
            ("Right col", 320., 100.),
            ("Second line", 72., 116.),
        ]);
        macro_rules! eq { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        eq! {
            pt.hit_char(80., 105.) => Some(1); pt.hit_char(80., 112.) => Some(1); pt.hit_char(65., 105.) => Some(0);
            pt.hit_char(50., 105.) => None; pt.hit_char(322., 105.) => Some(pt.lines[1].start); pt.hit_char(250., 105.) => None;
        }
        let hyp = layout_lines(&[
            ("A contra-", 72., 100.),
            ("variant functor", 72., 113.),
            ("Next paragraph.", 72., 136.),
        ]);
        let wr = [(84., 100., 42., 10.), (72., 113., 42., 10.)];
        let thm = layout_lines(&[("Theorem 8.3 (Yoneda)", 72., 100.), ("Proof.", 72., 114.)]);
        let mis = PageText::from_parts("abc\ndef".chars().collect(), vec![(0., 0., 5., 10.)]);
        let bs = [
            (0.01, 0.01, 0.99, 0.99),
            (0.12, 0.10, 0.85, 0.90),
            (0.15, 0.10, 0.88, 0.90),
            (0.12, 0.10, 0.85, 0.90),
            (0.15, 0.10, 0.88, 0.90),
            (0.12, 0.10, 0.85, 0.90),
        ];
        eq! {
            hyp.selection_rects(2, hyp.lines[1].start + 6) => wr;
            hyp.selection_rects(hyp.lines[1].start + 6, 2) => wr;
            hyp.selected_text(0, hyp.chars.len() - 1) => "A contravariant functor\n\nNext paragraph.";
            (thm.word_span_at(3), thm.word_span_at(8), thm.word_span_at(9), thm.line_span_at(3)) => ((0, 6), (8, 8), (9, 9), (0, 19));
            thm.line_span_at(thm.lines[1].start + 2) => (thm.lines[1].start, thm.lines[1].start + 5);
            layout_lines(&[("   Hello   ", 72., 100.), ("World", 72., 120.)]).content_bbox((612., 792.)) => Some((72., 100., 120., 130.));
            compute_content_margins(&bs) => Some((0.12, 0.10, 0.88, 0.90));
        }
        assert!(
            !mis.has_boxes()
                && mis.lines.len() == 2
                && mis.hit_char(2., 5.).is_none()
                && mis.selected_text(0, 6) == "abc def"
        );
        let sample = "Preprint arXiv:2301.01234v2, (arxiv:2301.01234v2). arXiv:math.AG/0211159; arXiv:math/0211159. https://doi.org/10.1007/BF02684778, doi:10.1007/BF02684778. (doi:10.1090/S0002-9947(99)02345-6) https://arxiv.org/abs/2405.12345. 210.1007/foo 10.12/short.";
        let want: Vec<_> = "arXiv:2301.01234v2 arXiv:math.AG/0211159 arXiv:math/0211159 10.1007/BF02684778 10.1090/S0002-9947(99)02345-6 arXiv:2405.12345".split(' ').collect();
        assert_eq!(detect_identifiers(sample), want);
    }
}
