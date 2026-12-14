//! UTF-8 gap buffer for `FileReview`'s baseline with amortized O(1) edits and lazy `&str`.

use crate::text::count_newlines;
use std::cell::UnsafeCell;
use std::fmt;
use std::ops::Range;

#[derive(Default)]
struct GapBuf(Vec<u8>, usize, usize); // buf, gs, ge
#[derive(Default)]
pub(super) struct GapText(UnsafeCell<GapBuf>);

impl From<String> for GapText {
    fn from(s: String) -> Self {
        let buf = s.into_bytes();
        let n = buf.len();
        Self(UnsafeCell::new(GapBuf(buf, n, n)))
    }
}
impl Clone for GapText {
    fn clone(&self) -> Self {
        Self::from(self.to_owned_string())
    }
}
impl fmt::Debug for GapText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl GapText {
    #[inline]
    fn get(&self) -> &GapBuf {
        // SAFETY: `!Sync`; `&self` never moves the gap while a borrow from `get()` lives.
        unsafe { &*self.0.get() }
    }
    #[inline]
    pub fn len(&self) -> usize {
        let b = self.get();
        b.0.len() - (b.2 - b.1)
    }
    #[inline]
    pub fn is_char_boundary(&self, i: usize) -> bool {
        let b = self.get();
        let n = b.0.len() - (b.2 - b.1);
        ret_if!(i == 0 || i == n || i == b.1 => true);
        i < n && (b.0[if i < b.1 { i } else { b.2 + i - b.1 }] as i8) >= -0x40
    }
    fn slices(&self, r: Range<usize>) -> Option<(&[u8], &[u8])> {
        let b = self.get();
        let g = b.2 - b.1;
        ret_if!(r.start > r.end || r.end > b.0.len() - g => None);
        Some(if r.end <= b.1 {
            (&b.0[r.start..r.end], &[][..])
        } else if r.start >= b.1 {
            (&[][..], &b.0[r.start + g..r.end + g])
        } else {
            (&b.0[r.start..b.1], &b.0[b.2..r.end + g])
        })
    }
    fn str_slices(&self, r: Range<usize>) -> Option<(&str, &str)> {
        ret_if!(!self.is_char_boundary(r.start) || !self.is_char_boundary(r.end) => None);
        let (a, b) = self.slices(r)?;
        // SAFETY: `r.start`, `gs`, and `r.end` are valid UTF-8 char boundaries.
        Some(unsafe {
            (
                std::str::from_utf8_unchecked(a),
                std::str::from_utf8_unchecked(b),
            )
        })
    }
    pub fn as_str(&self) -> &str {
        // SAFETY: `!Sync`; leaves `ge == buf.len()`, so repeat calls never mutate.
        unsafe {
            let p = self.0.get();
            let tail = (&*p).0.len() - (&*p).2;
            if tail > 0 {
                let b = &mut *p;
                b.0.copy_within(b.2.., b.1);
                (b.1, b.2) = (b.1 + tail, b.0.len());
            }
            let b = &*p;
            std::str::from_utf8_unchecked(&b.0[..b.1])
        }
    }
    pub fn to_owned_string(&self) -> String {
        let b = self.get();
        let mut out = Vec::with_capacity(self.len());
        out.extend_from_slice(&b.0[..b.1]);
        out.extend_from_slice(&b.0[b.2..]);
        // SAFETY: both halves are valid UTF-8.
        unsafe { String::from_utf8_unchecked(out) }
    }
    pub fn replace_range(&mut self, r: Range<usize>, text: &str) {
        assert!(
            r.start <= r.end
                && r.end <= self.len()
                && self.is_char_boundary(r.start)
                && self.is_char_boundary(r.end)
        );
        let b = self.0.get_mut();
        let mv = |b: &mut GapBuf, pos: usize| {
            ret_if!(pos == b.1);
            if b.1 == b.2 {
                (b.1, b.2) = (pos, pos);
            } else if pos < b.1 {
                let n = b.1 - pos;
                b.0.copy_within(pos..b.1, b.2 - n);
                (b.1, b.2) = (pos, b.2 - n);
            } else {
                let n = pos - b.1;
                b.0.copy_within(b.2..b.2 + n, b.1);
                (b.1, b.2) = (pos, b.2 + n);
            }
        };
        if r.start <= b.1 && b.1 <= r.end {
            (b.1, b.2) = (r.start, b.2 + r.end - b.1);
        } else if r.end < b.1 {
            mv(b, r.end);
            b.1 = r.start;
        } else {
            mv(b, r.start);
            b.2 += r.len();
        }
        ret_if!(text.is_empty());
        let gap = b.2 - b.1;
        if gap < text.len() {
            let grow = (text.len() - gap).max(((b.0.len() - gap) / 64).clamp(64, 65_536));
            let old = b.0.len();
            b.0.resize(old + grow, 0);
            b.0.copy_within(b.2..old, b.2 + grow);
            b.2 += grow;
        }
        let bytes = text.as_bytes();
        b.0[b.1..b.1 + bytes.len()].copy_from_slice(bytes);
        b.1 += bytes.len();
    }
    pub fn try_count_newlines(&self, r: Range<usize>) -> Option<usize> {
        let (a, b) = self.str_slices(r)?;
        Some(count_newlines(a.as_bytes()) + count_newlines(b.as_bytes()))
    }
    pub fn count_newlines(&self, r: Range<usize>) -> usize {
        let (a, b) = self.slices(r).expect("in bounds");
        count_newlines(a) + count_newlines(b)
    }
    pub fn range_eq(&self, r: Range<usize>, target: &str) -> bool {
        self.str_slices(r).is_some_and(|(a, b)| {
            let t = target.as_bytes();
            a.len() + b.len() == t.len()
                && t[..a.len()] == *a.as_bytes()
                && t[a.len()..] == *b.as_bytes()
        })
    }
    pub fn try_push_range(&self, r: Range<usize>, out: &mut String) -> bool {
        let (a, b) = some_or!(self.str_slices(r) => false);
        out.push_str(a);
        out.push_str(b);
        true
    }
    pub fn push_range(&self, r: Range<usize>, out: &mut String) {
        assert!(self.try_push_range(r, out), "invalid baseline range");
    }
    pub fn push_bytes(&self, r: Range<usize>, out: &mut Vec<u8>) {
        let (a, b) = self.slices(r).expect("in bounds");
        out.extend_from_slice(a);
        out.extend_from_slice(b);
    }
    pub fn range_to_string(&self, r: Range<usize>) -> String {
        let mut out = String::with_capacity(r.len());
        self.push_range(r, &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::GapText;

    #[test]
    fn gap_text_ops() {
        let (mut g, mut s) = (
            GapText::from("hello world".to_owned()),
            "hello world".to_owned(),
        );
        for (i, ch) in " beautiful".chars().enumerate() {
            let t = ch.to_string();
            g.replace_range(5 + i..5 + i, &t);
            s.replace_range(5 + i..5 + i, &t);
            assert_eq!((g.len(), g.to_owned_string()), (s.len(), s.clone()));
        }
        for (r, t) in [(14..15, ""), (14..15, ""), (10..17, "!")] {
            g.replace_range(r.clone(), t);
            s.replace_range(r, t);
        }
        assert_eq!(g.as_str(), s);
        let mut g = GapText::from("αβγ\nδεζ\n".to_owned());
        g.replace_range(4..4, "∑");
        let exp = "αβ∑γ\nδεζ\n";
        assert!((0..=exp.len() + 2).all(|i| g.is_char_boundary(i) == exp.is_char_boundary(i)));
        assert!(g.range_eq(2..10, &exp[2..10]) && !g.range_eq(1..10, "x"));
        assert_eq!(
            (g.try_count_newlines(2..17), g.try_count_newlines(1..17)),
            (Some(2), None)
        );
        assert_eq!(
            (g.range_to_string(2..10), g.as_str(), g.as_str()),
            (exp[2..10].into(), exp, exp)
        );
    }
}
