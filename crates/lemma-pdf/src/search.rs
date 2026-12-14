//! Unicode-folded page text search (ligatures, `ß` = `ss`, diacritics, line/page hyphenation).

use crate::{
    SearchMatch, SearchOptions,
    text::{merge_boxes, text_layout},
};
use glib::translate::{IntoGlib, ToGlibPtr};
use poppler::ffi;
use std::ffi::CString;

pub(crate) struct Query {
    raw: String,
    options: SearchOptions,
    fold: Fold,
    needle: Vec<char>,
}

impl Query {
    pub(crate) fn new(raw: String, options: SearchOptions) -> Self {
        let fold = Fold::new(&raw, options);
        let needle = if raw.trim().is_empty() {
            Vec::new()
        } else {
            fold.query(&raw)
        };
        Self {
            raw,
            options,
            fold,
            needle,
        }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.needle.is_empty()
    }
    pub(crate) fn find(
        &self,
        page: &poppler::Page,
        next: Option<&poppler::Page>,
    ) -> Vec<SearchMatch> {
        if self.needle.is_empty() {
            return Vec::new();
        }
        let chars: Vec<char> = page.text().map(|t| t.chars().collect()).unwrap_or_default();
        if chars.is_empty() {
            return Vec::new();
        }
        let hay = self.fold.text(&chars);
        let mut spans: Vec<_> = occurrences(&hay.0, &self.needle)
            .map(|(s, e)| (hay.1[s], hay.1[e - 1]))
            .filter(|&(a, b)| !self.options.whole_words || whole_word(&chars, a, b))
            .collect();
        if let Some(next) = next
            && let Some(sp) = find_across(&chars, next, &self.fold, &self.needle, self.options)
        {
            spans.push(sp);
        }
        if spans.is_empty() {
            return Vec::new();
        }
        let boxes = text_layout(page);
        if boxes.len() != chars.len() {
            tracing::warn!("text layout does not match page text; falling back to poppler");
            return poppler_find(page, &self.raw, self.options);
        }
        spans
            .into_iter()
            .map(|(a, b)| merge_boxes(&chars, &boxes, a, b, |i| joins_lines(&chars, i)))
            .filter(|m| !m.is_empty())
            .collect()
    }
}

fn find_across(
    chars: &[char],
    next: &poppler::Page,
    fold: &Fold,
    needle: &[char],
    options: SearchOptions,
) -> Option<(usize, usize)> {
    let last = lines(chars)
        .into_iter()
        .rev()
        .take(3)
        .find(|l| chars[l.clone()].iter().any(|c| c.is_alphabetic()))?;
    let hyp = last.end.checked_sub(1)?;
    if !is_hyphen(chars[hyp]) || !chars[..hyp].last().is_some_and(|c| c.is_alphabetic()) {
        return None;
    }
    let nchars: Vec<char> = next.text()?.chars().collect();
    for head in lines(&nchars)
        .into_iter()
        .filter(|l| nchars[l.clone()].iter().any(|c| c.is_alphabetic()))
        .take(2)
    {
        let mut joined = chars[last.start..hyp].to_vec();
        let joint = joined.len();
        joined.extend_from_slice(&nchars[head]);
        let hay = fold.text(&joined);
        if let Some((f, l)) = occurrences(&hay.0, needle)
            .map(|(s, e)| (hay.1[s], hay.1[e - 1]))
            .find(|&(a, b)| a < joint && b >= joint)
        {
            return (!options.whole_words || whole_word(&joined, f, l))
                .then_some((last.start + f, hyp - 1));
        }
    }
    None
}

fn lines(chars: &[char]) -> Vec<std::ops::Range<usize>> {
    let (mut out, mut s) = (Vec::new(), 0);
    for (i, &c) in chars.iter().enumerate() {
        if c == '\n' {
            out.push(s..i);
            s = i + 1;
        }
    }
    if s < chars.len() {
        out.push(s..chars.len());
    }
    out
}

fn is_hyphen(c: char) -> bool {
    matches!(c, '-' | '\u{2010}' | '\u{ad}')
}
fn joins_lines(c: &[char], i: usize) -> bool {
    is_hyphen(c[i])
        && c.get(i + 1) == Some(&'\n')
        && i.checked_sub(1).is_some_and(|p| c[p].is_alphabetic())
}
fn whole_word(c: &[char], a: usize, b: usize) -> bool {
    let w = |i: Option<usize>| {
        i.and_then(|i| c.get(i))
            .is_some_and(|ch| ch.is_alphanumeric())
    };
    !w(a.checked_sub(1)) && !w(b.checked_add(1))
}

fn occurrences<'a>(
    hay: &'a [char],
    needle: &'a [char],
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let mut at = 0;
    std::iter::from_fn(move || {
        while at + needle.len() <= hay.len() {
            if hay[at..at + needle.len()] == *needle {
                let s = at;
                at += needle.len();
                return Some((s, at));
            }
            at += 1;
        }
        None
    })
}

struct Fold {
    cs: bool,
    no_marks: bool,
}
type Folded = (Vec<char>, Vec<usize>);

impl Fold {
    fn new(query: &str, options: SearchOptions) -> Self {
        let marked = !query.is_ascii()
            && glib::normalize(query, glib::NormalizeMode::All)
                .chars()
                .any(is_mark);
        Self {
            cs: options.case_sensitive,
            no_marks: !marked,
        }
    }
    fn query(&self, query: &str) -> Vec<char> {
        let (mut out, mut sc) = (
            (
                Vec::with_capacity(query.len()),
                Vec::with_capacity(query.len()),
            ),
            String::new(),
        );
        query
            .chars()
            .enumerate()
            .for_each(|(i, c)| self.push(c, i, &mut out, &mut sc));
        out.0
    }
    fn text(&self, chars: &[char]) -> Folded {
        let (mut out, mut sc, mut i) = (
            (
                Vec::with_capacity(chars.len()),
                Vec::with_capacity(chars.len()),
            ),
            String::new(),
            0,
        );
        while i < chars.len() {
            if joins_lines(chars, i) {
                i += 2;
                continue;
            }
            self.push(
                if chars[i] == '\n' { ' ' } else { chars[i] },
                i,
                &mut out,
                &mut sc,
            );
            i += 1;
        }
        out
    }
    fn emit(&self, d: char, from: usize, out: &mut Folded) {
        if self.cs || d.is_ascii() {
            out.0.push(if self.cs { d } else { d.to_ascii_lowercase() });
            out.1.push(from);
        } else {
            let mut u = [0u8; 4];
            for f in glib::casefold(d.encode_utf8(&mut u)).chars() {
                out.0.push(f);
                out.1.push(from);
            }
        }
    }
    fn push(&self, c: char, from: usize, out: &mut Folded, scratch: &mut String) {
        if c.is_ascii() {
            out.0.push(if self.cs { c } else { c.to_ascii_lowercase() });
            out.1.push(from);
            return;
        }
        let mut decomp = [0u32; 18];
        // SAFETY: `decomp` is valid for 18 `u32` writes.
        let n = unsafe {
            glib::ffi::g_unichar_fully_decompose(
                u32::from(c),
                glib::ffi::GTRUE,
                decomp.as_mut_ptr(),
                18,
            )
        };
        if n <= decomp.len() {
            let (mut na, mut kept_na) = (0usize, 0usize);
            for &u in &decomp[..n] {
                if let Some(d) = char::from_u32(u)
                    && !d.is_ascii()
                {
                    na += 1;
                    kept_na += usize::from(!(self.no_marks && is_mark(d)));
                }
            }
            if kept_na == 0 || na <= 1 {
                for &u in &decomp[..n] {
                    if let Some(d) = char::from_u32(u)
                        && !(self.no_marks && is_mark(d))
                    {
                        self.emit(d, from, out);
                    }
                }
                return;
            }
        }
        let mut u = [0u8; 4];
        let dec = glib::normalize(c.encode_utf8(&mut u), glib::NormalizeMode::All);
        let kept: &str = if self.no_marks && dec.chars().any(is_mark) {
            scratch.clear();
            scratch.extend(dec.chars().filter(|&d| !is_mark(d)));
            scratch.as_str()
        } else {
            dec.as_str()
        };
        if !self.cs && !kept.is_ascii() {
            glib::casefold(kept).chars().for_each(|d| {
                out.0.push(d);
                out.1.push(from);
            });
        } else {
            kept.chars().for_each(|d| self.emit(d, from, out));
        }
    }
}

fn is_mark(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{483}'..='\u{489}' | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}' | '\u{20d0}'..='\u{20ff}' | '\u{fe20}'..='\u{fe2f}')
}

fn poppler_find(page: &poppler::Page, query: &str, options: SearchOptions) -> Vec<SearchMatch> {
    let Ok(text) = CString::new(query) else {
        return Vec::new();
    };
    let mut flags = poppler::FindFlags::MULTILINE | poppler::FindFlags::IGNORE_DIACRITICS;
    if options.case_sensitive {
        flags |= poppler::FindFlags::CASE_SENSITIVE;
    }
    let ((_, ph), mut matches, mut cur) = (page.size(), Vec::new(), Vec::new());
    // SAFETY: `page` is live, `text` is NUL-terminated; GList and each rectangle are freed once.
    unsafe {
        let list = ffi::poppler_page_find_text_with_options(
            page.to_glib_none().0,
            text.as_ptr(),
            flags.into_glib(),
        );
        let mut node = list;
        while !node.is_null() {
            let rect = (*node).data as *mut ffi::PopplerRectangle;
            if !rect.is_null() {
                let r = &*rect;
                let (x0, x1, y0, y1) = (
                    r.x1.min(r.x2),
                    r.x1.max(r.x2),
                    r.y1.min(r.y2),
                    r.y1.max(r.y2),
                );
                cur.push((x0, ph - y1, x1 - x0, y1 - y0));
                if ffi::poppler_rectangle_find_get_match_continued(rect) == glib::ffi::GFALSE {
                    matches.push(std::mem::take(&mut cur));
                }
                ffi::poppler_rectangle_free(rect);
            }
            node = (*node).next;
        }
        glib::ffi::g_list_free(list);
    }
    if !cur.is_empty() {
        matches.push(cur);
    }
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folded(q: &str, text: &str, opts: SearchOptions) -> Vec<String> {
        let (fold, chars): (Fold, Vec<char>) = (Fold::new(q, opts), text.chars().collect());
        let (needle, hay) = (fold.query(q), fold.text(&chars));
        occurrences(&hay.0, &needle)
            .map(|(s, e)| chars[hay.1[s]..=hay.1[e - 1]].iter().collect())
            .collect()
    }

    #[test]
    fn folding_hyphens_rects_and_reference() {
        let any = SearchOptions::default();
        let exact = SearchOptions {
            case_sensitive: true,
            whole_words: false,
        };
        let text = "Die Straße, die STRASSE und die Strasse. Gauß. ﬁnd the ﬂow.";
        macro_rules! chk { ($($q:expr, $t:expr, $o:expr => $w:expr;)*) => { $(let w: &[&str] = $w; assert_eq!(folded($q, $t, $o), w, "{}", $q);)* }; }
        chk! {
            "strasse", text, any => &["Straße", "STRASSE", "Strasse"]; "Straße", text, any => &["Straße", "STRASSE", "Strasse"];
            "GAUSS", text, any => &["Gauß"]; "find", text, any => &["ﬁnd"]; "flow", text, any => &["ﬂow"];
            "Straße", text, exact => &["Straße"]; "Strasse", text, exact => &["Strasse"];
            "cafe", "café cafe", any => &["café", "cafe"]; "café", "café cafe", any => &["café"];
            "contravariant", "a contra-\nvariant b", any => &["contra-\nvariant"]; "sit amet", "dolor sit\namet", any => &["sit\namet"];
            "1-2", "pages 1-\n2", any => &[]; "well-known", "a well-known b", any => &["well-known"];
        }
        let chars: Vec<char> = "ab-\ncd".chars().collect();
        let boxes = [
            (0., 0., 5., 10.),
            (5., 0., 10., 10.),
            (10., 0., 13., 10.),
            (13., 0., 13., 10.),
            (0., 12., 5., 22.),
            (5., 12., 10., 22.),
        ];
        assert_eq!(
            merge_boxes(&chars, &boxes, 1, 4, |i| joins_lines(&chars, i)),
            [(5., 0., 5., 10.), (0., 12., 5., 10.)]
        );

        let reference = |c: char, cs: bool, id: bool| -> Vec<char> {
            if c.is_ascii() {
                return vec![if cs { c } else { c.to_ascii_lowercase() }];
            }
            let kept: String = glib::normalize(c.to_string(), glib::NormalizeMode::All)
                .chars()
                .filter(|&d| !(id && is_mark(d)))
                .collect();
            if cs {
                kept.chars().collect()
            } else {
                glib::casefold(&kept).chars().collect()
            }
        };
        let mut sc = String::new();
        for (cs, id) in [(false, false), (false, true), (true, false), (true, true)] {
            let fold = Fold { cs, no_marks: id };
            for range in [
                0x0000u32..=0x052F,
                0x1E00..=0x22FF,
                0xFB00..=0xFDFF,
                0xFE20..=0xFE2F,
            ] {
                for c in range.filter_map(char::from_u32) {
                    let mut out = (Vec::new(), Vec::new());
                    fold.push(c, 0, &mut out, &mut sc);
                    assert_eq!(out.0, reference(c, cs, id), "U+{:04X}", u32::from(c));
                    assert_eq!(out.1.len(), out.0.len());
                }
            }
        }
    }
}
