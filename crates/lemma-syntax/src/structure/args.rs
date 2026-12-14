//! Byte-level helpers for reading TeX arguments directly from source text.
use crate::lex::{is_letter, utf8_len};
use memchr::{memchr, memchr_iter};
use std::{borrow::Cow, ops::Range};

type Span = Range<usize>;

#[derive(Default)]
pub(crate) struct LineCounter<'a>(&'a [u8], usize, u32);
impl<'a> LineCounter<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Self(b, 0, 0)
    }
    pub(crate) fn line_at(&mut self, pos: usize) -> u32 {
        let p = pos.min(self.0.len());
        let (a, b) = if p >= self.1 {
            (self.1, p)
        } else {
            (p, self.1)
        };
        let d = memchr_iter(b'\n', &self.0[a..b])
            .count()
            .min(u32::MAX as usize) as u32;
        self.2 = if p >= self.1 { self.2 + d } else { self.2 - d };
        self.1 = p;
        self.2
    }
}

#[inline]
pub(crate) fn at(b: &[u8], i: usize) -> u8 {
    b.get(i).copied().unwrap_or(0)
}
#[inline]
pub(crate) fn line_end(b: &[u8], i: usize) -> usize {
    memchr(b'\n', &b[i.min(b.len())..]).map_or(b.len(), |o| i + o)
}
#[inline]
pub(crate) fn skip_space(b: &[u8], mut i: usize) -> usize {
    let mut nl = false;
    while i < b.len() {
        match b[i] {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' if nl => return i,
            b'\n' => (nl, i) = (true, i + 1),
            b'%' => (nl, i) = (false, line_end(b, i) + 1),
            _ => break,
        }
    }
    i.min(b.len())
}
#[inline]
pub(crate) fn skip_blanks(b: &[u8], mut i: usize) -> usize {
    while matches!(at(b, i), b' ' | b'\t') {
        i += 1;
    }
    i
}
fn blank_after(b: &[u8], mut j: usize) -> bool {
    j += 1;
    while matches!(at(b, j), b' ' | b'\t' | b'\r') {
        j += 1;
    }
    at(b, j) == b'\n'
}
fn scan_group(b: &[u8], i: usize, long: bool, raw: bool) -> (Option<(Span, usize)>, usize) {
    let close = match at(b, i) {
        b'{' => b'}',
        b'[' if !raw => b']',
        b'(' if !raw => b')',
        _ => return (None, 0),
    };
    let (mut depth, mut j) = (0u32, i + 1);
    while j < b.len() {
        match b[j] {
            b'\\' if !raw => j += 1,
            b'%' if !raw => j = line_end(b, j) - 1,
            b'\n' if !long && blank_after(b, j) => return (None, j - i),
            b'{' => depth += 1,
            b'}' if depth > 0 => depth -= 1,
            b'}' if close != b'}' => return (None, j - i),
            c if c == close && depth == 0 => return (Some((i + 1..j, j + 1)), j - i),
            _ => {}
        }
        j += 1;
    }
    (None, b.len() - i)
}
pub(crate) fn group(b: &[u8], i: usize, long: bool) -> Option<(Span, usize)> {
    scan_group(b, i, long, false).0
}
pub(crate) fn delim(b: &[u8], i: usize, open: u8) -> Option<(Span, usize)> {
    let j = skip_space(b, i);
    (at(b, j) == open).then(|| group(b, j, false)).flatten()
}

#[derive(Default)]
pub(crate) struct GroupCache(usize, Option<TextIndex>);
const OPEN: u32 = u32::MAX;

impl GroupCache {
    pub(crate) fn scan(
        &mut self,
        b: &[u8],
        i: usize,
        long: bool,
        raw: bool,
    ) -> Option<(Span, usize)> {
        let c = at(b, i);
        if c != b'{' && (raw || !matches!(c, b'[' | b'(')) {
            return None;
        }
        if let Some(ans) = self.1.as_ref().and_then(|idx| idx.answer(i, long, raw)) {
            return ans;
        }
        let (res, n) = scan_group(b, i, long, raw);
        self.0 += n;
        if self.1.is_none() && self.0 > 4 * b.len() + (64 << 10) {
            self.1 = Some(TextIndex([build_idx(b, false), build_idx(b, true)]));
        }
        res
    }
}

type IdxTable = (Vec<(u32, u32)>, Vec<u32>);
struct TextIndex([IdxTable; 2]);
fn build_idx(b: &[u8], raw: bool) -> IdxTable {
    let (mut pairs, mut blanks) = (Vec::new(), Vec::new());
    let mut lv = vec![(OPEN, [vec![], vec![]])];
    let pos = |j: usize| j.min(OPEN as usize - 1) as u32;
    let flush = |pairs: &mut Vec<(u32, u32)>, (br, ks): (u32, [Vec<u32>; 2]), cl: u32| {
        pairs.extend(ks.into_iter().flatten().map(|o| (o, OPEN)));
        if br != OPEN {
            pairs.push((br, cl));
        }
    };
    let mut j = 0;
    while j < b.len() {
        match b[j] {
            b'\\' if !raw => j += 1,
            b'%' if !raw => j = line_end(b, j) - 1,
            b'\n' if blank_after(b, j) => blanks.push(pos(j)),
            b'{' => lv.push((pos(j), Default::default())),
            b'}' => {
                let top = lv.pop().unwrap();
                let root = top.0 == OPEN;
                flush(&mut pairs, top, pos(j));
                if root {
                    lv.push((OPEN, Default::default()));
                }
            }
            c @ (b'[' | b'(') if !raw => {
                lv.last_mut().unwrap().1[usize::from(c == b'(')].push(pos(j))
            }
            c @ (b']' | b')') if !raw => {
                let v = &mut lv.last_mut().unwrap().1[usize::from(c == b')')];
                pairs.extend(v.drain(..).map(|o| (o, pos(j))));
            }
            _ => {}
        }
        j += 1;
    }
    for top in lv {
        flush(&mut pairs, top, OPEN);
    }
    pairs.sort_unstable();
    (pairs, blanks)
}
impl TextIndex {
    fn answer(&self, i: usize, long: bool, raw: bool) -> Option<Option<(Span, usize)>> {
        let (list, bl) = &self.0[usize::from(raw)];
        let bl = if long && !raw { &[] } else { bl.as_slice() };
        let i32 = u32::try_from(i).ok()?;
        let c = list[list.binary_search_by_key(&i32, |&(o, _)| o).ok()?].1;
        let k = bl.partition_point(|&p| p <= i32);
        let ok = c != OPEN && !bl.get(k).is_some_and(|&p| p < c);
        Some(ok.then(|| (i + 1..c as usize, c as usize + 1)))
    }
}

#[inline]
pub(crate) fn star(b: &[u8], i: usize) -> (bool, usize) {
    let j = skip_space(b, i);
    if at(b, j) == b'*' {
        (true, j + 1)
    } else {
        (false, i)
    }
}
#[inline]
pub(crate) fn control_sequence(b: &[u8], i: usize) -> Option<(Span, usize)> {
    if at(b, i) != b'\\' || i + 1 >= b.len() {
        return None;
    }
    let mut j = i + 1;
    if is_letter(b[j]) {
        j += 1;
        while j < b.len() && is_letter(b[j]) {
            j += 1;
        }
    } else {
        j = (j + utf8_len(b[j])).min(b.len());
    }
    Some((i + 1..j, j))
}
#[inline]
pub(crate) fn clean(s: &str) -> Cow<'_, str> {
    clean_inner(s, false)
}
#[inline]
pub(crate) fn clean_title(s: &str) -> String {
    clean_inner(s, true).into_owned()
}
fn clean_inner(s: &str, title: bool) -> Cow<'_, str> {
    let b = s.as_bytes();
    let (mut prev_sp, mut ok) = (true, true);
    for &c in b {
        if !(b' '..0x80).contains(&c) || c == b'%' || c == b'\\' || (c == b' ' && prev_sp) {
            ok = false;
            break;
        }
        prev_sp = c == b' ';
    }
    if b.is_empty() || (ok && !prev_sp) {
        return Cow::Borrowed(s);
    }
    let (mut out, mut i, mut ps) = (String::with_capacity(s.len()), 0, false);
    let sp = |out: &mut String, ps: &mut bool| {
        if std::mem::take(ps) && !out.is_empty() {
            out.push(' ');
        }
    };
    while i < b.len() {
        match b[i] {
            b'%' => i = skip_blanks(b, (line_end(b, i) + 1).min(b.len())),
            b'\\' => {
                let Some((nr, e)) = control_sequence(b, i) else {
                    sp(&mut out, &mut ps);
                    out.push('\\');
                    break;
                };
                if title && matches!(&s[nr.clone()], "label" | "index" | "footnote") {
                    let j = delim(b, e, b'[').map_or(e, |(_, k)| k);
                    if let Some((_, end)) = delim(b, j, b'{') {
                        i = end;
                        continue;
                    }
                } else if title && &s[nr.clone()] == "protect" {
                    i = e;
                    loop {
                        i = s.len() - s[i..].trim_start().len();
                        if at(b, i) != b'%' {
                            break;
                        }
                        i = (line_end(b, i) + 1).min(b.len());
                    }
                    continue;
                }
                sp(&mut out, &mut ps);
                if s[nr].chars().all(char::is_whitespace) {
                    out.push_str(["\\ ", "\\"][usize::from(title)]);
                    ps = title;
                } else {
                    out.push_str(&s[i..e]);
                }
                i = e;
            }
            _ => {
                let ch = s[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if ch.is_whitespace() {
                    ps = true;
                } else {
                    sp(&mut out, &mut ps);
                    out.push(ch);
                }
            }
        }
    }
    Cow::Owned(out)
}
pub(crate) fn split_list(s: &str) -> Vec<String> {
    clean(s)
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}
pub(crate) fn strip_outer_braces(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() < 2 || b[0] != b'{' || b[b.len() - 1] != b'}' {
        return s;
    }
    let mut d = 0i32;
    for (k, &c) in b.iter().enumerate() {
        d += i32::from(c == b'{') - i32::from(c == b'}');
        if d == 0 && k + 1 < b.len() {
            return s;
        }
    }
    if d == 0 { &s[1..s.len() - 1] } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_index_and_helpers() {
        let fixed = [
            "{a{b}\\}c%}\nd}x",
            "[a{]}b]{c}[a}b]",
            "{a\n\nb} {a\n  \nb} [x\n\n] (a{)}b) (c",
            "\\{x} \\\\{y} {%}\n}",
            "\\section{\\section{\\section{",
            "[[[]] ((()) {{{}}} [a{b]c}d] ([)] {[}]",
            "\\url{a%b}\n{\\}}",
        ];
        let mut texts: Vec<Vec<u8>> = fixed.iter().map(|s| s.as_bytes().to_vec()).collect();
        let (alpha, mut seed) = (b"{}[]()\\%\n x", 12345u64);
        for len in [8usize, 40, 200] {
            for _ in 0..100 {
                let mut v = Vec::with_capacity(len);
                for _ in 0..len {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    v.push(alpha[(seed >> 59) as usize % alpha.len()]);
                }
                texts.push(v);
            }
        }
        for b in &texts {
            let idx = TextIndex([build_idx(b, false), build_idx(b, true)]);
            for (i, &ch) in b.iter().enumerate().filter(|(_, c)| b"{[(".contains(c)) {
                for long in [false, true] {
                    if let Some(a) = idx.answer(i, long, false) {
                        assert_eq!(a, group(b, i, long));
                    }
                }
                if ch == b'{'
                    && let Some(a) = idx.answer(i, false, true)
                {
                    assert_eq!(a, scan_group(b, i, false, true).0);
                }
            }
        }
        let (text, mut cache) = (b"\\section{".repeat(20_000), GroupCache::default());
        let cached: Vec<_> = (0..text.len() / 9)
            .map(|k| cache.scan(&text, k * 9 + 8, false, false))
            .collect();
        assert!((0..200).all(|k| cached[k] == group(&text, k * 9 + 8, false)) && cache.1.is_some());
        assert!(matches!(clean("sec:intro"), Cow::Borrowed("sec:intro")));
        assert_eq!(
            (
                clean("  a\n  b % c\n   d\\% e  ").as_ref(),
                clean("a%\n  b").as_ref()
            ),
            ("a b d\\% e", "ab")
        );
        assert_eq!(
            clean_title("Intro\\label{sec:a} \\protect\\foo  x\n y\\footnote[2]{n}"),
            "Intro \\foo x y"
        );
        assert_eq!(
            (
                clean_title("  $\\mathcal{O}$-modules "),
                split_list(" a, b,% c\n d,,")
            ),
            (
                "$\\mathcal{O}$-modules".into(),
                vec!["a".into(), "b".into(), "d".into()]
            )
        );
        assert_eq!(
            (strip_outer_braces("{{x}}"), strip_outer_braces("{a}{b}")),
            ("{x}", "{a}{b}")
        );
        let mut lc = LineCounter::new(b"a\nb\nc\n");
        assert_eq!(
            (lc.line_at(4), lc.line_at(2), lc.line_at(0), lc.line_at(100)),
            (2, 1, 0, 3)
        );
    }
}
