//! Page text extraction, character hit-testing, selection geometry, content margins, and PDF
//! metadata / academic identifier detection.

use std::{ptr, slice};

use glib::translate::ToGlibPtr;
use poppler::ffi;

/// A character box `(x1, y1, x2, y2)` in bp, top-left origin.
pub(crate) type CharBox = (f64, f64, f64, f64);

/// Vertical padding (bp) around a line's bounding box when hit-testing characters.
const HIT_Y_PAD_BP: f64 = 2.5;
/// Maximum horizontal distance (bp) from a character box when hit-testing between letters or at
/// line edges.
const HIT_X_TOLERANCE_BP: f64 = 12.0;

/// One visual line of extracted page text.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLine {
    /// Start character index in [`PageText::chars`] (inclusive).
    pub start: usize,
    /// End character index in [`PageText::chars`] (exclusive, excluding the trailing `\n`).
    pub end: usize,
    /// `(x1, y1, x2, y2)` bounding box in bp, top-left origin.
    pub bbox: (f64, f64, f64, f64),
}

/// Extracted text and character layout for a single PDF page.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PageText {
    /// Every character returned by `poppler_page_get_text`.
    pub chars: Vec<char>,
    /// One `(x1, y1, x2, y2)` box (bp, top-left origin) per character in `chars`, or empty when
    /// poppler's layout array did not match `chars.len()`.
    pub boxes: Vec<(f64, f64, f64, f64)>,
    /// Visual lines split on `\n`, in reading order.
    pub lines: Vec<TextLine>,
}

impl PageText {
    /// Builds a [`PageText`] from extracted characters and per-character boxes, computing visual
    /// line bounds. If `boxes.len() != chars.len()`, `boxes` is cleared so downstream geometry
    /// queries never panic on mismatched indices.
    pub fn from_parts(chars: Vec<char>, mut boxes: Vec<(f64, f64, f64, f64)>) -> Self {
        if boxes.len() != chars.len() {
            if !boxes.is_empty() {
                tracing::warn!(
                    "page text layout length ({}) does not match char count ({}); dropping boxes",
                    boxes.len(),
                    chars.len()
                );
                boxes.clear();
            }
        } else {
            for b in &mut boxes {
                *b = normalize_box(*b);
            }
        }
        let lines = build_lines(&chars, &boxes);
        Self {
            chars,
            boxes,
            lines,
        }
    }

    /// True when per-character bounding boxes are present and aligned with [`Self::chars`].
    pub fn has_boxes(&self) -> bool {
        !self.chars.is_empty() && self.boxes.len() == self.chars.len()
    }

    /// Index into [`Self::lines`] of the line containing `char_idx`, if any.
    pub fn line_index_at(&self, char_idx: usize) -> Option<usize> {
        let pos = self.lines.partition_point(|l| l.end <= char_idx);
        let line = self.lines.get(pos)?;
        (char_idx >= line.start && char_idx < line.end).then_some(pos)
    }

    /// Finds the character index under `(x_bp, y_bp)` (bp, top-left origin).
    ///
    /// Checks lines whose bounding box contains `y_bp` within ±2.5 bp and `x_bp` within ±12 bp;
    /// prefers an exact character hit, falling back to the horizontally nearest character on that
    /// line within 12 bp so clicking or hovering between letters works naturally.
    pub fn hit_char(&self, x_bp: f64, y_bp: f64) -> Option<usize> {
        if !self.has_boxes() || !x_bp.is_finite() || !y_bp.is_finite() {
            return None;
        }

        // Collect candidate lines matching vertically (±2.5 bp) and horizontally (±12 bp).
        // Checking horizontal bounds too keeps two-column layouts separated cleanly.
        let mut candidates: Vec<(usize, f64, f64, f64)> = Vec::new();
        for (li, line) in self.lines.iter().enumerate() {
            let (lx1, ly1, lx2, ly2) = line.bbox;
            if lx2 <= lx1 || ly2 <= ly1 {
                continue;
            }
            if y_bp < ly1 - HIT_Y_PAD_BP || y_bp > ly2 + HIT_Y_PAD_BP {
                continue;
            }
            if x_bp < lx1 - HIT_X_TOLERANCE_BP || x_bp > lx2 + HIT_X_TOLERANCE_BP {
                continue;
            }
            let dx = interval_dist(x_bp, lx1, lx2);
            let dy = interval_dist(y_bp, ly1, ly2);
            let y_center_dist = (y_bp - 0.5 * (ly1 + ly2)).abs();
            candidates.push((li, dx, dy, y_center_dist));
        }

        if candidates.is_empty() {
            return None;
        }

        // Prefer lines that contain x_bp horizontally, then closest vertically.
        candidates.sort_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then_with(|| a.2.total_cmp(&b.2))
                .then_with(|| a.3.total_cmp(&b.3))
        });

        for &(li, _, _, _) in &candidates {
            let line = &self.lines[li];
            let mut exact: Option<(usize, f64)> = None;
            let mut nearest: Option<(usize, f64, f64)> = None;

            for i in line.start..line.end {
                let (bx1, by1, bx2, by2) = self.boxes[i];
                if bx2 <= bx1 && by2 <= by1 {
                    continue;
                }
                let dx = interval_dist(x_bp, bx1, bx2);
                let dy = interval_dist(y_bp, by1, by2);
                let center_dx = (x_bp - 0.5 * (bx1 + bx2)).abs();
                if dx == 0.0 && dy <= HIT_Y_PAD_BP {
                    let score = dy + 0.01 * center_dx;
                    if exact.is_none_or(|(_, best)| score < best) {
                        exact = Some((i, score));
                    }
                }
                if dx <= HIT_X_TOLERANCE_BP {
                    let better = match nearest {
                        None => true,
                        Some((_, best_dx, best_center)) => {
                            dx < best_dx || (dx == best_dx && center_dx < best_center)
                        }
                    };
                    if better {
                        nearest = Some((i, dx, center_dx));
                    }
                }
            }

            if let Some((idx, _)) = exact {
                return Some(idx);
            }
            if let Some((idx, _, _)) = nearest {
                return Some(idx);
            }
        }

        None
    }

    /// Returns one `(x, y, width, height)` rectangle (bp, top-left origin) per visual line
    /// covering the inclusive character range `a.min(b)..=a.max(b)`.
    pub fn selection_rects(&self, a: usize, b: usize) -> Vec<(f64, f64, f64, f64)> {
        if !self.has_boxes() {
            return Vec::new();
        }
        let max_idx = self.chars.len() - 1;
        let first = a.min(b);
        if first > max_idx {
            return Vec::new();
        }
        let last = a.max(b).min(max_idx);

        let mut out = Vec::new();
        let mut current: Option<CharBox> = None;
        let flush = |cur: &mut Option<CharBox>, out: &mut Vec<(f64, f64, f64, f64)>| {
            if let Some((x1, y1, x2, y2)) = cur.take()
                && x2 > x1
                && y2 > y1
            {
                out.push((x1, y1, x2 - x1, y2 - y1));
            }
        };

        for i in first..=last {
            if self.chars[i] == '\n' {
                flush(&mut current, &mut out);
                continue;
            }
            let b = self.boxes[i];
            if b.2 <= b.0 || b.3 <= b.1 {
                continue;
            }
            current = Some(match current {
                None => b,
                Some(acc) => union_box(acc, b),
            });
        }
        flush(&mut current, &mut out);
        out
    }

    /// Extracts clean text for the inclusive character range `a.min(b)..=a.max(b)`, joining
    /// hyphenated line breaks (`foo-\nbar` -> `foobar`), converting ordinary line breaks to
    /// spaces, and preserving paragraph breaks as blank lines (`\n\n`).
    pub fn selected_text(&self, a: usize, b: usize) -> String {
        if self.chars.is_empty() {
            return String::new();
        }
        let max_idx = self.chars.len() - 1;
        let first = a.min(b);
        if first > max_idx {
            return String::new();
        }
        let last = a.max(b).min(max_idx);

        let median_lh = median_line_height(&self.lines);
        let mut out = String::with_capacity(last - first + 1);
        let mut i = first;

        while i <= last {
            let c = self.chars[i];

            // Join hyphenated word breaks across consecutive lines within the same paragraph.
            if is_hyphen(c)
                && i > first
                && self.chars[i - 1].is_alphabetic()
                && i < last
                && self.chars[i + 1] == '\n'
                && i + 2 <= last
                && self.chars[i + 2].is_alphabetic()
                && !self.is_paragraph_break_at(i + 1, median_lh)
            {
                i += 2;
                continue;
            }

            if c == '\n' {
                // Collapse consecutive blank lines (and spaces between them) into a paragraph break.
                let mut next = i + 1;
                let mut extra_newlines = 0usize;
                while next <= last {
                    let nc = self.chars[next];
                    if nc == '\n' {
                        extra_newlines += 1;
                        next += 1;
                    } else if nc == ' ' || nc == '\t' {
                        next += 1;
                    } else {
                        break;
                    }
                }
                let is_para = extra_newlines > 0 || self.is_paragraph_break_at(i, median_lh);
                if is_para {
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    if !out.is_empty() && !out.ends_with("\n\n") {
                        if out.ends_with('\n') {
                            out.push('\n');
                        } else {
                            out.push_str("\n\n");
                        }
                    }
                } else if !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
                i = if extra_newlines > 0 { next } else { i + 1 };
                continue;
            }

            out.push(c);
            i += 1;
        }

        out
    }

    /// Inclusive `(start, end)` character span of the word containing `idx`.
    pub fn word_span_at(&self, idx: usize) -> (usize, usize) {
        if self.chars.is_empty() {
            return (0, 0);
        }
        let idx = idx.min(self.chars.len() - 1);
        let c = self.chars[idx];
        if c == '\n' {
            return (idx, idx);
        }
        if is_word_char(c) {
            let mut start = idx;
            while start > 0 && is_word_char(self.chars[start - 1]) {
                start -= 1;
            }
            let mut end = idx;
            while end + 1 < self.chars.len() && is_word_char(self.chars[end + 1]) {
                end += 1;
            }
            (start, end)
        } else if c.is_whitespace() {
            let mut start = idx;
            while start > 0
                && self.chars[start - 1].is_whitespace()
                && self.chars[start - 1] != '\n'
            {
                start -= 1;
            }
            let mut end = idx;
            while end + 1 < self.chars.len()
                && self.chars[end + 1].is_whitespace()
                && self.chars[end + 1] != '\n'
            {
                end += 1;
            }
            (start, end)
        } else {
            (idx, idx)
        }
    }

    /// Inclusive `(start, end)` character span of the visual line containing `idx`.
    pub fn line_span_at(&self, idx: usize) -> (usize, usize) {
        if self.chars.is_empty() {
            return (0, 0);
        }
        let idx = idx.min(self.chars.len() - 1);
        if let Some(li) = self.line_index_at(idx) {
            let l = &self.lines[li];
            return (l.start, l.end.saturating_sub(1).max(l.start));
        }
        // If `idx` is on a `\n`, attach to the line immediately before it when present.
        if idx > 0
            && let Some(li) = self.line_index_at(idx - 1)
        {
            let l = &self.lines[li];
            return (l.start, l.end.saturating_sub(1).max(l.start));
        }
        (idx, idx)
    }

    /// Union `(x1, y1, x2, y2)` (bp, top-left origin) of all visible non-whitespace character
    /// boxes clamped to `(0, 0, page_size.0, page_size.1)`.
    pub fn content_bbox(&self, page_size: (f64, f64)) -> Option<(f64, f64, f64, f64)> {
        let (pw, ph) = page_size;
        if !self.has_boxes() || pw <= 0.0 || ph <= 0.0 {
            return None;
        }
        let mut acc: Option<CharBox> = None;
        for (&c, &(bx1, by1, bx2, by2)) in self.chars.iter().zip(&self.boxes) {
            if c.is_whitespace() {
                continue;
            }
            if bx2 <= bx1 || by2 <= by1 {
                continue;
            }
            if bx2 <= 0.0 || by2 <= 0.0 || bx1 >= pw || by1 >= ph {
                continue;
            }
            let clamped = (
                bx1.clamp(0.0, pw),
                by1.clamp(0.0, ph),
                bx2.clamp(0.0, pw),
                by2.clamp(0.0, ph),
            );
            if clamped.2 <= clamped.0 || clamped.3 <= clamped.1 {
                continue;
            }
            acc = Some(match acc {
                None => clamped,
                Some(a) => union_box(a, clamped),
            });
        }
        acc.filter(|&(x1, y1, x2, y2)| x2 > x1 && y2 > y1)
    }

    /// True when the `\n` at `nl_idx` separates two vertically spaced paragraphs (based on line
    /// geometry when character boxes are available).
    fn is_paragraph_break_at(&self, nl_idx: usize, median_lh: f64) -> bool {
        if !self.has_boxes() || nl_idx == 0 {
            return false;
        }
        let Some(prev_li) = self.line_index_at(nl_idx - 1) else {
            return false;
        };
        let Some(next_line) = self.lines.get(prev_li + 1) else {
            return false;
        };
        let prev_line = &self.lines[prev_li];
        if prev_line.bbox.3 <= prev_line.bbox.1 || next_line.bbox.3 <= next_line.bbox.1 {
            return false;
        }
        let gap = next_line.bbox.1 - prev_line.bbox.3;
        // Normal single-spaced leading leaves ~2–4 bp between glyph boxes; a paragraph skip is
        // noticeably larger. Ignore negative gaps (column jumps).
        gap > (0.75 * median_lh).max(8.0)
    }
}

/// Computes a robust union crop box `(left, top, right, bottom)` in normalized `0.0..=1.0` page
/// coordinates from per-page normalized content boxes.
///
/// When at least 5 pages have content, trims 1 extreme outlier on each edge so a single cover or
/// full-bleed page does not ruin the crop while preserving alternating odd/even book margins.
pub fn compute_content_margins(boxes: &[(f64, f64, f64, f64)]) -> Option<(f64, f64, f64, f64)> {
    let n = boxes.len();
    if n == 0 {
        return None;
    }
    let mut lefts: Vec<f64> = Vec::with_capacity(n);
    let mut tops: Vec<f64> = Vec::with_capacity(n);
    let mut rights: Vec<f64> = Vec::with_capacity(n);
    let mut bottoms: Vec<f64> = Vec::with_capacity(n);
    for &(l, t, r, b) in boxes {
        if l.is_finite() && t.is_finite() && r.is_finite() && b.is_finite() && r > l && b > t {
            lefts.push(l.clamp(0.0, 1.0));
            tops.push(t.clamp(0.0, 1.0));
            rights.push(r.clamp(0.0, 1.0));
            bottoms.push(b.clamp(0.0, 1.0));
        }
    }
    let valid = lefts.len();
    if valid == 0 {
        return None;
    }
    lefts.sort_by(f64::total_cmp);
    tops.sort_by(f64::total_cmp);
    rights.sort_by(f64::total_cmp);
    bottoms.sort_by(f64::total_cmp);

    let trim = if valid >= 5 { 1 } else { 0 };
    let left = lefts[trim];
    let top = tops[trim];
    let right = rights[valid - 1 - trim];
    let bottom = bottoms[valid - 1 - trim];
    (right > left && bottom > top).then_some((left, top, right, bottom))
}

/// Extracts [`PageText`] (characters, per-character boxes, and visual lines) from `page`.
pub(crate) fn extract_page_text(page: &poppler::Page) -> PageText {
    let chars: Vec<char> = page.text().map(|t| t.chars().collect()).unwrap_or_default();
    if chars.is_empty() {
        return PageText::default();
    }
    let boxes = text_layout(page);
    PageText::from_parts(chars, boxes)
}

/// The box `(x1, y1, x2, y2)` (bp, top-left origin) of every character of `page.text()`.
pub(crate) fn text_layout(page: &poppler::Page) -> Vec<CharBox> {
    let mut rects: *mut ffi::PopplerRectangle = ptr::null_mut();
    let mut n = 0;
    // SAFETY: `page` is a live PopplerPage; the out-parameters are valid to write to.
    let ok =
        unsafe { ffi::poppler_page_get_text_layout(page.to_glib_none().0, &mut rects, &mut n) };
    if ok == glib::ffi::GFALSE || rects.is_null() {
        return Vec::new();
    }
    // SAFETY: on success poppler returns an array of `n` rectangles, which we own.
    let boxes = unsafe { slice::from_raw_parts(rects, n as usize) }
        .iter()
        .map(|r| (r.x1, r.y1, r.x2, r.y2))
        .collect();
    // SAFETY: `rects` was allocated by poppler with g_malloc and is not used afterwards.
    unsafe { glib::ffi::g_free(rects.cast()) };
    boxes
}

/// Document-level PDF metadata and detected academic identifiers (arXiv IDs, DOIs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PdfMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub identifiers: Vec<String>,
}

/// Extracts document metadata from Poppler and scans the subject and first 2 pages for academic
/// identifiers (arXiv IDs and DOIs).
pub(crate) fn extract_metadata(doc: &poppler::Document) -> PdfMetadata {
    let clean = |s: Option<glib::GString>| -> Option<String> {
        let trimmed = s?.trim().to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    };
    let title = clean(doc.title());
    let author = clean(doc.author());
    let subject = clean(doc.subject());

    let mut scan = String::new();
    if let Some(ref subj) = subject {
        scan.push_str(subj);
        scan.push('\n');
    }
    let pages = doc.n_pages().clamp(0, 2);
    for i in 0..pages {
        if let Some(page) = doc.page(i)
            && let Some(t) = page.text()
        {
            scan.push_str(&t);
            scan.push('\n');
        }
    }
    let identifiers = detect_identifiers(&scan);

    PdfMetadata {
        title,
        author,
        subject,
        identifiers,
    }
}

/// Detects academic identifiers (arXiv IDs and DOIs) in `text`, deduplicated in first-seen order
/// with trailing punctuation stripped.
///
/// Recognizes:
/// - New-style arXiv IDs: `arXiv:2301.01234`, `arXiv:2301.01234v2`
/// - Old-style arXiv IDs: `arXiv:math/0211159`, `arXiv:math.AG/0211159v1`
/// - arXiv URLs: `https://arxiv.org/abs/2301.01234`
/// - DOIs: `10.1007/BF02684778`, `doi:10.1090/...`, `https://doi.org/10.1090/...`
pub fn detect_identifiers(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |id: String| {
        if !out.contains(&id) {
            out.push(id);
        }
    };

    let mut i = 0;
    while i < bytes.len() {
        // 1. `arXiv:...` (case-insensitive)
        if bytes.len() - i >= 6
            && bytes[i..i + 6].eq_ignore_ascii_case(b"arxiv:")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 6;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if let Some((id, end)) = parse_arxiv_body(text, j) {
                push_unique(format!("arXiv:{id}"));
                i = end;
                continue;
            }
        }

        // 2. `arxiv.org/abs/<id>` or `arxiv.org/pdf/<id>`
        if bytes.len() - i >= 14
            && bytes[i..i + 10].eq_ignore_ascii_case(b"arxiv.org/")
            && (bytes[i + 10..i + 14].eq_ignore_ascii_case(b"abs/")
                || bytes[i + 10..i + 14].eq_ignore_ascii_case(b"pdf/"))
        {
            let j = i + 14;
            if let Some((id, end)) = parse_arxiv_body(text, j) {
                let id = id.strip_suffix(".pdf").unwrap_or(id);
                if !id.is_empty() {
                    push_unique(format!("arXiv:{id}"));
                    i = end;
                    continue;
                }
            }
        }

        // 3. DOI starting with `10.NNNN.../` (handles bare, `doi:10...`, `https://doi.org/10...`).
        if bytes.len() - i >= 8
            && bytes[i] == b'1'
            && bytes[i + 1] == b'0'
            && bytes[i + 2] == b'.'
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && let Some((doi, end)) = parse_doi(text, i)
        {
            push_unique(doi.to_string());
            i = end;
            continue;
        }

        i += 1;
    }

    out
}

/// Parses an arXiv identifier body starting at byte index `start`: either new-style
/// `YYMM.NNNN[N][vN]` or old-style `archive[.CLASS]/YYMMNNN[vN]`.
fn parse_arxiv_body(text: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return None;
    }

    // New-style: 4 digits, '.', 4 or 5 digits, optional 'v' + digits.
    if bytes.len() - start >= 9
        && bytes[start..start + 4].iter().all(u8::is_ascii_digit)
        && bytes[start + 4] == b'.'
    {
        let mut j = start + 5;
        let digits_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        let n_digits = j - digits_start;
        if n_digits == 4 || n_digits == 5 {
            j = consume_arxiv_version(bytes, j);
            if j == bytes.len() || !bytes[j].is_ascii_alphanumeric() {
                let raw = strip_trailing_punct(&text[start..j]);
                if !raw.is_empty() {
                    return Some((raw, j));
                }
            }
        }
    }

    // Old-style: archive (letters/hyphens), optional '.' + class (letters/hyphens), '/', 7 digits, optional 'v' + digits.
    if bytes[start].is_ascii_alphabetic() {
        let mut j = start;
        while j < bytes.len()
            && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'-' || bytes[j] == b'.')
        {
            j += 1;
        }
        if j > start
            && j + 8 <= bytes.len()
            && bytes[j] == b'/'
            && bytes[j + 1..j + 8].iter().all(u8::is_ascii_digit)
        {
            let mut end = j + 8;
            end = consume_arxiv_version(bytes, end);
            if end == bytes.len() || !bytes[end].is_ascii_alphanumeric() {
                let raw = strip_trailing_punct(&text[start..end]);
                if !raw.is_empty() {
                    return Some((raw, end));
                }
            }
        }
    }

    None
}

fn consume_arxiv_version(bytes: &[u8], pos: usize) -> usize {
    if pos + 1 < bytes.len()
        && (bytes[pos] == b'v' || bytes[pos] == b'V')
        && bytes[pos + 1].is_ascii_digit()
    {
        let mut j = pos + 2;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        j
    } else {
        pos
    }
}

/// Parses a DOI starting at `10.` (byte index `start`): `10.<4+ digits>[.<digits>]/<suffix>`.
fn parse_doi(text: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    let mut j = start + 3; // past "10."
    let reg_start = j;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j - reg_start < 4 || j - reg_start > 9 {
        return None;
    }
    // Optional sub-registrant segments like `10.1007.1/...`.
    while j + 1 < bytes.len() && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
        j += 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
    }
    if j >= bytes.len() || bytes[j] != b'/' {
        return None;
    }
    j += 1; // past '/'
    let suffix_start = j;
    while j < bytes.len() && is_doi_suffix_byte(bytes[j]) {
        j += 1;
    }
    if j == suffix_start {
        return None;
    }
    let cleaned = strip_trailing_punct(&text[start..j]);
    // Must still have a non-empty suffix after '/'.
    let slash = cleaned.find('/')?;
    if slash + 1 >= cleaned.len() {
        return None;
    }
    Some((cleaned, j))
}

fn is_doi_suffix_byte(b: u8) -> bool {
    !b.is_ascii_whitespace()
        && b.is_ascii_graphic()
        && !matches!(
            b,
            b'<' | b'>' | b'"' | b'\'' | b'{' | b'}' | b'|' | b'\\' | b'^' | b'`'
        )
}

/// Strips trailing sentence punctuation (`.`, `,`, `;`, `:`, `]`, `}`, and unbalanced `)`).
fn strip_trailing_punct(mut s: &str) -> &str {
    loop {
        if let Some(rest) = s.strip_suffix(['.', ',', ';', ':', ']', '}']) {
            s = rest;
            continue;
        }
        if let Some(rest) = s.strip_suffix(')') {
            let opens = s.bytes().filter(|&b| b == b'(').count();
            let closes = s.bytes().filter(|&b| b == b')').count();
            if closes > opens {
                s = rest;
                continue;
            }
        }
        break;
    }
    s
}

fn build_lines(chars: &[char], boxes: &[CharBox]) -> Vec<TextLine> {
    let has_boxes = boxes.len() == chars.len();
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, &c) in chars.iter().enumerate() {
        if c == '\n' {
            if start < i {
                lines.push(TextLine {
                    start,
                    end: i,
                    bbox: line_bbox(boxes, has_boxes, start, i),
                });
            }
            start = i + 1;
        }
    }
    if start < chars.len() {
        lines.push(TextLine {
            start,
            end: chars.len(),
            bbox: line_bbox(boxes, has_boxes, start, chars.len()),
        });
    }
    lines
}

fn line_bbox(boxes: &[CharBox], has_boxes: bool, start: usize, end: usize) -> CharBox {
    if !has_boxes {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let mut acc: Option<CharBox> = None;
    for &b in &boxes[start..end] {
        if b.2 > b.0 && b.3 > b.1 {
            acc = Some(match acc {
                None => b,
                Some(a) => union_box(a, b),
            });
        }
    }
    acc.unwrap_or((0.0, 0.0, 0.0, 0.0))
}

pub(crate) fn median_line_height(lines: &[TextLine]) -> f64 {
    let mut heights: Vec<f64> = lines
        .iter()
        .map(|l| l.bbox.3 - l.bbox.1)
        .filter(|&h| h > 1.0 && h.is_finite())
        .collect();
    if heights.is_empty() {
        return 12.0;
    }
    heights.sort_by(f64::total_cmp);
    heights[heights.len() / 2]
}

fn normalize_box((x1, y1, x2, y2): CharBox) -> CharBox {
    (x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2))
}

fn union_box(a: CharBox, b: CharBox) -> CharBox {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

fn interval_dist(v: f64, lo: f64, hi: f64) -> f64 {
    if v < lo {
        lo - v
    } else if v > hi {
        v - hi
    } else {
        0.0
    }
}

fn is_hyphen(c: char) -> bool {
    matches!(c, '-' | '\u{2010}' | '\u{ad}')
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: lays out lines of monospace characters (width 6 bp, height 10 bp) at given `(x, y)`
    /// line origins.
    fn layout_lines(lines: &[(&str, f64, f64)]) -> PageText {
        let mut chars = Vec::new();
        let mut boxes = Vec::new();
        for (li, &(text, x0, y0)) in lines.iter().enumerate() {
            if li > 0 {
                chars.push('\n');
                boxes.push((0.0, 0.0, 0.0, 0.0));
            }
            for (ci, c) in text.chars().enumerate() {
                let x = x0 + ci as f64 * 6.0;
                chars.push(c);
                boxes.push((x, y0, x + 6.0, y0 + 10.0));
            }
        }
        PageText::from_parts(chars, boxes)
    }

    #[test]
    fn hit_char_exact_and_tolerance_and_two_columns() {
        let pt = layout_lines(&[
            ("Hello world", 72.0, 100.0),
            ("Right col", 320.0, 100.0),
            ("Second line", 72.0, 116.0),
        ]);
        // Exact hit on 'e' in "Hello" (x = 78..84, y = 100..110).
        assert_eq!(pt.hit_char(80.0, 105.0), Some(1));
        // Within vertical padding (+2.0 bp below line).
        assert_eq!(pt.hit_char(80.0, 112.0), Some(1));
        // Slightly left of line start (within 12 bp tolerance) snaps to 'H'.
        assert_eq!(pt.hit_char(65.0, 105.0), Some(0));
        // Too far left (> 12 bp) misses.
        assert_eq!(pt.hit_char(50.0, 105.0), None);
        // Right column hit stays in right column.
        let r_idx = pt.lines[1].start;
        assert_eq!(pt.hit_char(322.0, 105.0), Some(r_idx));
        // Gap between columns misses.
        assert_eq!(pt.hit_char(250.0, 105.0), None);
    }

    #[test]
    fn selection_rects_and_selected_text_join_hyphens_and_preserve_paragraphs() {
        let pt = layout_lines(&[
            ("A contra-", 72.0, 100.0),
            ("variant functor", 72.0, 113.0),
            ("Next paragraph.", 72.0, 136.0), // gap = 136 - 123 = 13 > 8 bp
        ]);
        // Selection spanning first two lines produces two rects.
        let rects = pt.selection_rects(2, pt.lines[1].start + 6);
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0], (84.0, 100.0, 42.0, 10.0));
        assert_eq!(rects[1], (72.0, 113.0, 42.0, 10.0));

        // Reversed endpoints produce the same text and rects.
        assert_eq!(pt.selection_rects(pt.lines[1].start + 6, 2), rects);

        let full = pt.selected_text(0, pt.chars.len() - 1);
        assert_eq!(full, "A contravariant functor\n\nNext paragraph.");
    }

    #[test]
    fn word_and_line_spans() {
        let pt = layout_lines(&[
            ("Theorem 8.3 (Yoneda)", 72.0, 100.0),
            ("Proof.", 72.0, 114.0),
        ]);
        assert_eq!(pt.word_span_at(3), (0, 6)); // "Theorem"
        assert_eq!(pt.word_span_at(8), (8, 8)); // "8"
        assert_eq!(pt.word_span_at(9), (9, 9)); // "."
        assert_eq!(pt.line_span_at(3), (0, 19));
        let l1 = pt.lines[1].start;
        assert_eq!(pt.line_span_at(l1 + 2), (l1, l1 + 5));
    }

    #[test]
    fn mismatched_boxes_do_not_panic() {
        let pt = PageText::from_parts("abc\ndef".chars().collect(), vec![(0.0, 0.0, 5.0, 10.0)]);
        assert!(!pt.has_boxes());
        assert_eq!(pt.lines.len(), 2);
        assert_eq!(pt.hit_char(2.0, 5.0), None);
        assert!(pt.selection_rects(0, 5).is_empty());
        assert_eq!(pt.selected_text(0, 6), "abc def");
        assert_eq!(pt.content_bbox((612.0, 792.0)), None);
    }

    #[test]
    fn content_bbox_and_robust_margins() {
        let pt = layout_lines(&[("   Hello   ", 72.0, 100.0), ("World", 72.0, 120.0)]);
        // Leading/trailing spaces are ignored; 'H' starts at 72 + 3*6 = 90, 'o' ends at 72 + 8*6 = 120.
        // 'W' starts at 72, 'd' ends at 72 + 5*6 = 102.
        assert_eq!(
            pt.content_bbox((612.0, 792.0)),
            Some((72.0, 100.0, 120.0, 130.0))
        );

        // 1 full-bleed cover page + 5 body pages (alternating odd/even margins):
        // robust margins ignore the cover page while covering both odd & even pages.
        let samples = vec![
            (0.01, 0.01, 0.99, 0.99), // outlier cover
            (0.12, 0.10, 0.85, 0.90), // odd
            (0.15, 0.10, 0.88, 0.90), // even
            (0.12, 0.10, 0.85, 0.90), // odd
            (0.15, 0.10, 0.88, 0.90), // even
            (0.12, 0.10, 0.85, 0.90), // odd
        ];
        assert_eq!(
            compute_content_margins(&samples),
            Some((0.12, 0.10, 0.88, 0.90))
        );
    }

    #[test]
    fn detects_arxiv_and_dois_deduplicated_without_trailing_punct() {
        let sample = "\
            Preprint arXiv:2301.01234v2, also see (arxiv:2301.01234v2).\n\
            Classic paper arXiv:math.AG/0211159; and arXiv:math/0211159.\n\
            Published at https://doi.org/10.1007/BF02684778, doi:10.1007/BF02684778.\n\
            Also (doi:10.1090/S0002-9947(99)02345-6) and https://arxiv.org/abs/2405.12345.\n\
            Not a DOI: 210.1007/foo or 10.12/short.\n";
        let ids = detect_identifiers(sample);
        assert_eq!(
            ids,
            vec![
                "arXiv:2301.01234v2",
                "arXiv:math.AG/0211159",
                "arXiv:math/0211159",
                "10.1007/BF02684778",
                "10.1090/S0002-9947(99)02345-6",
                "arXiv:2405.12345",
            ]
        );
    }
}
