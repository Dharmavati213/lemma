//! Gap buffer for [`super::FileReview`]'s baseline text.
//!
//! Typing outside hunks folds every keystroke into the baseline. With a flat `String`, each
//! keystroke `memmove`s the tail of the file (up to megabytes for a large thesis). `GapText`
//! keeps a gap at the edit point so sequential typing, Backspace and Delete are amortized O(1),
//! and materializes a contiguous `&str` lazily when [`GapText::as_str`] is called (for
//! `baseline()`, `recompute()`, or diffing).

use crate::text::count_newlines;
use std::cell::UnsafeCell;
use std::fmt;
use std::ops::Range;

/// Backing storage for [`GapText`].
///
/// Invariant: `gap_start <= gap_end <= buf.len()`, and both `buf[..gap_start]` and
/// `buf[gap_end..]` are valid UTF-8 whose concatenation is the logical text.
struct GapBuf {
    buf: Vec<u8>,
    gap_start: usize,
    gap_end: usize,
}

impl GapBuf {
    fn from_string(s: String) -> Self {
        let buf = s.into_bytes();
        let len = buf.len();
        Self {
            buf,
            gap_start: len,
            gap_end: len,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.buf.len() - (self.gap_end - self.gap_start)
    }

    #[inline]
    fn gap_len(&self) -> usize {
        self.gap_end - self.gap_start
    }

    #[inline]
    fn left(&self) -> &[u8] {
        &self.buf[..self.gap_start]
    }

    #[inline]
    fn right(&self) -> &[u8] {
        &self.buf[self.gap_end..]
    }

    #[inline]
    fn is_char_boundary(&self, idx: usize) -> bool {
        let len = self.len();
        if idx == 0 || idx == len || idx == self.gap_start {
            return true;
        }
        if idx > len {
            return false;
        }
        let b = if idx < self.gap_start {
            self.buf[idx]
        } else {
            self.buf[self.gap_end + (idx - self.gap_start)]
        };
        // UTF-8 continuation bytes have top bits `10`, i.e. `(b as i8) < -0x40`.
        (b as i8) >= -0x40
    }

    /// Logical `range` as up to two byte slices (before and after the gap).
    fn slices_for_range(&self, range: Range<usize>) -> Option<(&[u8], &[u8])> {
        if range.start > range.end || range.end > self.len() {
            return None;
        }
        if range.end <= self.gap_start {
            Some((&self.buf[range.start..range.end], &[]))
        } else if range.start >= self.gap_start {
            let gap = self.gap_len();
            Some((&[], &self.buf[range.start + gap..range.end + gap]))
        } else {
            let gap = self.gap_len();
            Some((
                &self.buf[range.start..self.gap_start],
                &self.buf[self.gap_end..range.end + gap],
            ))
        }
    }

    /// Moves the gap to logical offset `pos` (must be a char boundary `<= self.len()`).
    fn move_gap(&mut self, pos: usize) {
        debug_assert!(pos <= self.len() && self.is_char_boundary(pos));
        if pos == self.gap_start {
            return;
        }
        if self.gap_start == self.gap_end {
            // Empty gap: splitting the contiguous buffer at `pos` moves zero bytes.
            self.gap_start = pos;
            self.gap_end = pos;
            return;
        }
        if pos < self.gap_start {
            let n = self.gap_start - pos;
            self.buf.copy_within(pos..self.gap_start, self.gap_end - n);
            self.gap_start = pos;
            self.gap_end -= n;
        } else {
            let n = pos - self.gap_start;
            self.buf
                .copy_within(self.gap_end..self.gap_end + n, self.gap_start);
            self.gap_start += n;
            self.gap_end += n;
        }
    }

    /// Moves the gap to the end so `buf[..gap_start]` holds the entire logical text.
    fn move_gap_to_end(&mut self) {
        let tail = self.buf.len() - self.gap_end;
        if tail > 0 {
            self.buf.copy_within(self.gap_end.., self.gap_start);
            self.gap_start += tail;
            self.gap_end = self.buf.len();
        }
    }

    /// Ensures the gap holds at least `needed` bytes.
    fn ensure_gap(&mut self, needed: usize) {
        let gap = self.gap_len();
        if gap >= needed {
            return;
        }
        let extra = needed - gap;
        let grow = extra.max((self.len() / 64).clamp(64, 65_536));
        let old_len = self.buf.len();
        self.buf.resize(old_len + grow, 0);
        self.buf
            .copy_within(self.gap_end..old_len, self.gap_end + grow);
        self.gap_end += grow;
    }

    fn replace_range(&mut self, range: Range<usize>, text: &str) {
        assert!(
            range.start <= range.end && range.end <= self.len(),
            "range {range:?} out of bounds for len {}",
            self.len()
        );
        assert!(
            self.is_char_boundary(range.start) && self.is_char_boundary(range.end),
            "range {range:?} not on char boundaries"
        );
        // Position the gap over `range` and absorb `range` into it with minimal copying.
        if range.start <= self.gap_start && self.gap_start <= range.end {
            self.gap_end += range.end - self.gap_start;
            self.gap_start = range.start;
        } else if range.end < self.gap_start {
            self.move_gap(range.end);
            self.gap_start = range.start;
        } else {
            self.move_gap(range.start);
            self.gap_end += range.len();
        }
        if !text.is_empty() {
            self.ensure_gap(text.len());
            let bytes = text.as_bytes();
            self.buf[self.gap_start..self.gap_start + bytes.len()].copy_from_slice(bytes);
            self.gap_start += bytes.len();
        }
    }
}

/// UTF-8 gap buffer with lazy contiguous materialization for [`as_str`](Self::as_str).
///
/// `GapText` is `Send` and `!Sync` (via `UnsafeCell`). No `&self` method ever returns a reference
/// into the backing storage while the gap is not at the end, and `as_str(&self)` always moves the
/// gap to the end before returning `&str`, so concurrent `&str` borrows from repeated `as_str()`
/// calls never alias a mutation.
pub(super) struct GapText {
    inner: UnsafeCell<GapBuf>,
}

impl From<String> for GapText {
    fn from(s: String) -> Self {
        Self {
            inner: UnsafeCell::new(GapBuf::from_string(s)),
        }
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
    /// Shared view of the inner buffer. Private and never escaped past any method boundary.
    #[inline]
    fn borrow(&self) -> &GapBuf {
        // SAFETY: `GapText` is `!Sync`, and no `&self` method mutates `GapBuf` while `borrow()`
        // is active (`as_str` only mutates when `gap_end < buf.len()` and completes before
        // returning).
        unsafe { &*self.inner.get() }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.borrow().len()
    }

    #[inline]
    pub fn is_char_boundary(&self, idx: usize) -> bool {
        self.borrow().is_char_boundary(idx)
    }

    /// Materializes the gap at the end (if needed) and returns the full contiguous text.
    pub fn as_str(&self) -> &str {
        // SAFETY: `GapText` is `!Sync`, so no other thread can access `self.inner` concurrently.
        // The only method that returns a reference into `GapBuf` is `as_str(&self)`, which always
        // leaves `gap_end == buf.len()`. Moving the gap off the end requires `&mut self`, which
        // guarantees all previous `&str` borrows have ended. Therefore, when `gap_end < buf.len()`
        // no shared reference into `GapBuf` or `buf` can exist, so mutating `(*ptr)` is exclusive
        // and sound; once `gap_end == buf.len()`, subsequent calls perform only shared reads.
        unsafe {
            let ptr = self.inner.get();
            if (*ptr).gap_end < (*ptr).buf.len() {
                (*ptr).move_gap_to_end();
            }
            let inner = &*ptr;
            debug_assert_eq!(inner.gap_end, inner.buf.len());
            std::str::from_utf8_unchecked(&inner.buf[..inner.gap_start])
        }
    }

    /// Copies the logical text into a contiguous `String` without moving the gap.
    pub fn to_owned_string(&self) -> String {
        let inner = self.borrow();
        let mut out = Vec::with_capacity(inner.len());
        out.extend_from_slice(inner.left());
        out.extend_from_slice(inner.right());
        // SAFETY: `left()` and `right()` are valid UTF-8 by `GapBuf`'s invariant.
        unsafe { String::from_utf8_unchecked(out) }
    }

    /// Replaces logical `range` with `text`. Amortized O(1) for sequential edits near the gap.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str) {
        self.inner.get_mut().replace_range(range, text);
    }

    /// Number of `'\n'` bytes in `range`, or `None` if `range` is out of bounds or not on char
    /// boundaries.
    pub fn try_count_newlines(&self, range: Range<usize>) -> Option<usize> {
        let inner = self.borrow();
        if !inner.is_char_boundary(range.start) || !inner.is_char_boundary(range.end) {
            return None;
        }
        let (a, b) = inner.slices_for_range(range)?;
        Some(count_newlines(a) + count_newlines(b))
    }

    /// Number of `'\n'` bytes in `range` (must be in bounds).
    pub fn count_newlines(&self, range: Range<usize>) -> usize {
        let inner = self.borrow();
        let (a, b) = inner
            .slices_for_range(range)
            .expect("baseline range in bounds");
        count_newlines(a) + count_newlines(b)
    }

    /// Whether logical `range` is in bounds and equals `target` byte-for-byte.
    pub fn bytes_eq(&self, range: Range<usize>, target: &[u8]) -> bool {
        let inner = self.borrow();
        let Some((a, b)) = inner.slices_for_range(range) else {
            return false;
        };
        a.len() + b.len() == target.len() && &target[..a.len()] == a && &target[a.len()..] == b
    }

    /// Whether logical `range` is in bounds on char boundaries and equals `target`.
    pub fn range_eq(&self, range: Range<usize>, target: &str) -> bool {
        let inner = self.borrow();
        if !inner.is_char_boundary(range.start) || !inner.is_char_boundary(range.end) {
            return false;
        }
        let Some((a, b)) = inner.slices_for_range(range) else {
            return false;
        };
        let target = target.as_bytes();
        a.len() + b.len() == target.len() && &target[..a.len()] == a && &target[a.len()..] == b
    }

    /// Appends logical `range` to `out`; returns `false` if out of bounds or not on char
    /// boundaries.
    pub fn try_push_range(&self, range: Range<usize>, out: &mut String) -> bool {
        let inner = self.borrow();
        if !inner.is_char_boundary(range.start) || !inner.is_char_boundary(range.end) {
            return false;
        }
        let Some((a, b)) = inner.slices_for_range(range) else {
            return false;
        };
        // SAFETY: `range.start`, `gap_start`, and `range.end` are all char boundaries.
        out.push_str(unsafe { std::str::from_utf8_unchecked(a) });
        out.push_str(unsafe { std::str::from_utf8_unchecked(b) });
        true
    }

    /// Appends logical `range` to `out` (must be in bounds on char boundaries).
    pub fn push_range(&self, range: Range<usize>, out: &mut String) {
        assert!(
            self.try_push_range(range.clone(), out),
            "baseline range {range:?} invalid"
        );
    }

    /// Appends raw bytes of logical `range` to `out` (must be in bounds).
    pub fn push_bytes(&self, range: Range<usize>, out: &mut Vec<u8>) {
        let inner = self.borrow();
        let (a, b) = inner
            .slices_for_range(range)
            .expect("baseline range in bounds");
        out.extend_from_slice(a);
        out.extend_from_slice(b);
    }

    /// Copies logical `range` into a new `String` (must be in bounds on char boundaries).
    pub fn range_to_string(&self, range: Range<usize>) -> String {
        let mut out = String::with_capacity(range.len());
        self.push_range(range, &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::GapText;

    #[test]
    fn sequential_typing_backspace_and_delete() {
        let mut g = GapText::from("hello world".to_owned());
        let mut s = "hello world".to_owned();

        // Insert in the middle repeatedly.
        for (i, ch) in " beautiful".chars().enumerate() {
            let mut buf = [0u8; 4];
            let t = ch.encode_utf8(&mut buf);
            g.replace_range(5 + i..5 + i, t);
            s.replace_range(5 + i..5 + i, t);
            assert_eq!(g.len(), s.len());
            assert_eq!(g.to_owned_string(), s);
        }

        // Backspace at gap.
        g.replace_range(14..15, "");
        s.replace_range(14..15, "");
        assert_eq!(g.to_owned_string(), s);

        // Forward delete at gap.
        g.replace_range(14..15, "");
        s.replace_range(14..15, "");
        assert_eq!(g.to_owned_string(), s);

        // Delete straddling the gap.
        g.replace_range(10..17, "!");
        s.replace_range(10..17, "!");
        assert_eq!(g.as_str(), s);
    }

    #[test]
    fn utf8_boundaries_and_straddling_queries() {
        let mut g = GapText::from("αβγ\nδεζ\n".to_owned());
        // Move gap into the middle by inserting.
        g.replace_range(4..4, "∑");
        // Logical string is "αβ∑γ\nδεζ\n" (2+2+3+2+1+2+2+2+1 = 17 bytes).
        let expected = "αβ∑γ\nδεζ\n";
        assert_eq!(g.len(), expected.len());
        for i in 0..=expected.len() + 2 {
            assert_eq!(
                g.is_char_boundary(i),
                expected.is_char_boundary(i),
                "idx {i}"
            );
        }
        // Range straddling the gap.
        assert!(g.range_eq(2..10, &expected[2..10]));
        assert!(!g.range_eq(1..10, "x"));
        assert_eq!(g.try_count_newlines(2..17), Some(2));
        assert_eq!(g.try_count_newlines(1..17), None);
        assert_eq!(g.range_to_string(2..10), &expected[2..10]);

        // Repeated as_str() calls coexist without aliasing mutation.
        let s1 = g.as_str();
        let s2 = g.as_str();
        assert_eq!(s1, expected);
        assert_eq!(s2, expected);
        assert_eq!(format!("{g:?}"), format!("{expected:?}"));
    }
}
