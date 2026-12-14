//! Byte-level text helpers shared by diff and review code.

use lemma_core::TextEdit;
use std::ops::Range;

pub(crate) fn count_newlines(b: &[u8]) -> usize {
    b.iter().filter(|&&c| c == b'\n').count()
}
pub(crate) fn newlines(s: &str) -> u32 {
    to_u32(count_newlines(s.as_bytes()))
}
pub(crate) fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}
pub(crate) fn offset(x: usize, d: isize) -> usize {
    x.saturating_add_signed(d)
}
pub(crate) fn signed(n: usize) -> isize {
    isize::try_from(n).unwrap_or(isize::MAX)
}
pub(crate) fn union(a: Range<usize>, b: Range<usize>) -> Range<usize> {
    a.start.min(b.start)..a.end.max(b.end)
}
pub(crate) fn line_span(first: u32, text: &str) -> Range<u32> {
    match text.as_bytes().split_last() {
        None => first..first,
        Some((_, init)) => first..first.saturating_add(to_u32(count_newlines(init)) + 1),
    }
}
pub(crate) fn shift_lines(r: &mut Range<u32>, d: i64) {
    ret_if!(d == 0);
    let f = |l: u32| u32::try_from((i64::from(l) + d).max(0)).unwrap_or(u32::MAX);
    *r = f(r.start)..f(r.end);
}
pub(crate) fn shift_bytes(r: &mut Range<usize>, d: isize) {
    if d != 0 {
        *r = offset(r.start, d)..offset(r.end, d);
    }
}
pub(crate) fn common_prefix_bytes(a: &[u8], b: &[u8]) -> usize {
    let (n, mut i) = (a.len().min(b.len()), 0);
    while i + 128 <= n && a[i..i + 128] == b[i..i + 128] {
        i += 128;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}
pub(crate) fn common_suffix_bytes(a: &[u8], b: &[u8]) -> usize {
    let (la, lb, n, mut i) = (a.len(), b.len(), a.len().min(b.len()), 0);
    while i + 128 <= n && a[la - i - 128..la - i] == b[lb - i - 128..lb - i] {
        i += 128;
    }
    while i < n && a[la - i - 1] == b[lb - i - 1] {
        i += 1;
    }
    i
}
pub(crate) fn common_prefix(a: &str, b: &str) -> usize {
    a.floor_char_boundary(common_prefix_bytes(a.as_bytes(), b.as_bytes()))
}
pub(crate) fn common_suffix(a: &str, b: &str) -> usize {
    a.len() - a.ceil_char_boundary(a.len() - common_suffix_bytes(a.as_bytes(), b.as_bytes()))
}
pub(crate) fn trimmed_edit(at: usize, old: &str, new: &str) -> Option<TextEdit> {
    ret_if!(old == new => None);
    let p = common_prefix(old, new);
    let q = common_suffix(&old[p..], &new[p..]);
    Some(TextEdit {
        range: at + p..at + old.len() - q,
        text: new[p..new.len() - q].into(),
    })
}
pub(crate) fn overlaps(x: &Range<usize>, y: &Range<usize>) -> bool {
    if x.is_empty() || y.is_empty() {
        x.start <= y.end && y.start <= x.end
    } else {
        x.start < y.end && y.start < x.end
    }
}
pub(crate) fn shift_range(r: &mut Range<usize>, a: usize, b: usize, len: usize) -> bool {
    ret_if!(r.start == r.end && a == b && a == r.start => true);
    if b <= r.start {
        shift_bytes(r, signed(len) - signed(b - a));
        true
    } else {
        a >= r.end
    }
}
pub(crate) fn line_start_of(b: &[u8], i: usize) -> usize {
    b[..i]
        .iter()
        .rposition(|&c| c == b'\n')
        .map_or(0, |k| k + 1)
}
pub(crate) fn line_end_of(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |k| i + k + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        for (f, s, e) in [
            (3, "", 3..3),
            (3, "x", 3..4),
            (3, "x\n", 3..4),
            (3, "x\ny", 3..5),
        ] {
            assert_eq!(line_span(f, s), e);
        }
        let (x, y) = ("x".repeat(300), "y".repeat(300));
        let (la, lb) = (format!("{x}a{y}"), format!("{x}b{y}"));
        assert_eq!((common_prefix("é", "è"), common_prefix("aé", "aè")), (0, 1));
        assert_eq!(
            (common_suffix("x∑", "y∏"), common_suffix("aÄb", "cÄb")),
            (0, 3)
        );
        assert_eq!(
            (common_prefix(&la, &lb), common_suffix(&la, &lb)),
            (300, 300)
        );
        assert_eq!(trimmed_edit(10, "abc", "abc"), None);
        for (at, o, n, r, t) in [
            (10, "\\alpha + x", "\\beta + x", 11..15, "bet"),
            (0, "aa", "aaa", 2..2, "a"),
            (0, "Ä", "Ą", 0..2, "Ą"),
        ] {
            let e = trimmed_edit(at, o, n).unwrap();
            assert_eq!((e.range, e.text.as_str()), (r, t));
        }
        let (mut r, mut p) = (10..20, 5..5);
        for (a, b, l, ok, e) in [
            (2, 4, 5, true, 13..23),
            (13, 13, 1, true, 14..24),
            (15, 15, 1, false, 14..24),
        ] {
            assert_eq!((shift_range(&mut r, a, b, l), r.clone()), (ok, e));
        }
        for (a, b, l, ok, e) in [
            (5, 5, 2, true, 5..5),
            (4, 4, 2, true, 7..7),
            (5, 8, 0, false, 7..7),
        ] {
            assert_eq!((shift_range(&mut p, a, b, l), p.clone()), (ok, e));
        }
        assert!(
            overlaps(&(0..5), &(4..9))
                && !overlaps(&(0..5), &(5..9))
                && overlaps(&(5..5), &(0..5))
                && !overlaps(&(6..6), &(0..5))
        );
    }
}
