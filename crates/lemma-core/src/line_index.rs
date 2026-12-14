use crate::TextEdit;
use std::{fmt, ops::Range};

/// Byte offsets of line starts (`0..split` from start, `split..` from `len`).
#[derive(Clone)]
pub struct LineIndex {
    starts: Vec<usize>,
    len: usize,
    split: usize,
}
impl PartialEq for LineIndex {
    fn eq(&self, o: &Self) -> bool {
        self.len == o.len
            && self.starts.len() == o.starts.len()
            && (0..self.starts.len()).all(|i| self.start(i) == o.start(i))
    }
}
impl Eq for LineIndex {}
impl fmt::Debug for LineIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s: Vec<_> = (0..self.starts.len()).map(|i| self.start(i)).collect();
        f.debug_struct("LineIndex")
            .field("starts", &s)
            .field("len", &self.len)
            .finish()
    }
}
impl Default for LineIndex {
    fn default() -> Self {
        Self::new("")
    }
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut starts = Vec::with_capacity(1 + text.len() / 40);
        starts.push(0);
        starts.extend(memchr::memchr_iter(b'\n', text.as_bytes()).map(|i| i + 1));
        Self {
            split: starts.len(),
            starts,
            len: text.len(),
        }
    }
    fn start(&self, i: usize) -> usize {
        if i < self.split {
            self.starts[i]
        } else {
            self.len - self.starts[i]
        }
    }
    fn starting_by(&self, off: usize) -> usize {
        let (f, b) = self.starts.split_at(self.split);
        let n = f.partition_point(|&s| s <= off);
        if n < f.len() {
            n
        } else {
            n + b.partition_point(|&d| self.len - d <= off)
        }
    }
    crate::getters! {
        line_count(&self) -> u32 => self.starts.len() as u32;
        line_start(&self, line: u32) -> usize => self.start(line as usize);
        offset(&self, line: u32, col_byte: u32) -> usize => self.line_start(line) + col_byte as usize;
        line_of(&self, offset: usize) -> u32 => (self.starting_by(offset) - 1) as u32;
        text_len(&self) -> usize => self.len;
        position(&self, offset: usize) -> (u32, u32) => { let l = self.line_of(offset); (l, (offset - self.start(l as usize)) as u32) };
        line_range(&self, line: u32) -> Range<usize> => {
            let i = line as usize;
            self.start(i)..if i + 1 < self.starts.len() { self.start(i + 1) - 1 } else { self.len }
        };
    }
    pub fn apply(&mut self, e: &TextEdit) {
        let (a, b, len) = (e.range.start, e.range.end, self.len);
        debug_assert!(a <= b && b <= len, "edit {a}..{b} out of bounds for {len}");
        let (lo, hi) = (self.starting_by(a), self.starting_by(b));
        let flip = if hi < self.split {
            hi..self.split
        } else if self.split < lo {
            self.split..lo
        } else {
            0..0
        };
        self.starts[flip].iter_mut().for_each(|s| *s = len - *s);
        let mut iter = memchr::memchr_iter(b'\n', e.text.as_bytes()).map(|i| a + i + 1);
        self.split = match iter.next() {
            Some(first) => {
                let prev = self.starts.len();
                self.starts
                    .splice(lo..hi, std::iter::once(first).chain(iter));
                self.starts.len() + hi - prev
            }
            None => {
                if lo != hi {
                    self.starts.drain(lo..hi);
                }
                lo
            }
        };
        self.len = len - (b - a) + e.text.len();
    }
    pub fn line_delta(&self, e: &TextEdit) -> (u32, u32, u32) {
        let (f, l) = (self.line_of(e.range.start), self.line_of(e.range.end));
        (
            f,
            l - f + 1,
            memchr::memchr_iter(b'\n', e.text.as_bytes()).count() as u32 + 1,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::{prelude::*, sample::Index};

    #[test]
    fn basics_offsets_ranges_apply_and_delta() {
        macro_rules! chk { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        let (text, idx) = ("ab\ncdé\n\nx", LineIndex::new("ab\ncdé\n\nx"));
        let rep = |range, t: &str| TextEdit {
            range,
            text: t.into(),
        };
        let d = LineIndex::new("l0\nl1\nl2\nl3");
        chk! {
            LineIndex::new("").line_count() => 1; LineIndex::new("abc").line_count() => 1;
            LineIndex::new("abc\n").line_count() => 2; LineIndex::new("\n\n").line_count() => 3;
            LineIndex::default() => LineIndex::new(""); LineIndex::new("a\n").line_range(1) => 2..2;
            (0..4).map(|l| idx.line_start(l)).collect::<Vec<_>>() => [0, 3, 8, 9];
            (idx.offset(1, 2), idx.line_of(9), idx.text_len()) => (5, 3, text.len());
            (0..idx.line_count()).map(|l| &text[idx.line_range(l)]).collect::<Vec<_>>() => ["ab", "cdé", "", "x"];
            idx.position(0) => (0, 0); idx.position(2) => (0, 2); idx.position(3) => (1, 0);
            idx.position(7) => (1, 4); idx.position(8) => (2, 0); idx.position(10) => (3, 1); idx.position(99) => (3, 90);
            d.line_delta(&TextEdit::insert(4, "x")) => (1, 1, 1); d.line_delta(&TextEdit::insert(4, "\n")) => (1, 1, 2);
            d.line_delta(&TextEdit::insert(0, "a\nb\n")) => (0, 1, 3); d.line_delta(&TextEdit::delete(5..6)) => (1, 2, 1);
            d.line_delta(&TextEdit::delete(3..6)) => (1, 2, 1); d.line_delta(&rep(3..8, "joined")) => (1, 2, 1);
            d.line_delta(&TextEdit::insert(11, "\nl4")) => (3, 1, 2);
        }
        let (mut s, mut idx) = (
            String::from("one\ntwo\nthree"),
            LineIndex::new("one\ntwo\nthree"),
        );
        let es = [
            TextEdit::insert(3, "\nnew"),
            TextEdit::delete(0..4),
            TextEdit::insert(13, "\n"),
            TextEdit::delete(0..0),
            rep(2..7, "X\nY\nZ"),
        ];
        for e in es {
            e.apply(&mut s);
            idx.apply(&e);
            assert_eq!(idx, LineIndex::new(&s));
        }
    }
    fn text() -> impl Strategy<Value = String> {
        "([ab é∑]{0,3}\n?){0,12}"
    }
    fn cfg() -> ProptestConfig {
        ProptestConfig::with_cases(
            std::env::var("PROPTEST_CASES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000),
        )
    }
    proptest! {
        #![proptest_config(cfg())]
        #[test]
        fn apply_runs_and_position_properties(
            start in text(), ops in prop::collection::vec((any::<Index>(), any::<Index>(), text()), 1..20),
            run in prop::collection::vec((0usize..6, 0usize..4, text()), 1..24), down in any::<bool>(), pos_i in any::<Index>(),
        ) {
            let bounds = |t: &str| t.char_indices().map(|(k, _)| k).chain([t.len()]).collect::<Vec<_>>();
            let (mut s, mut idx) = (start.clone(), LineIndex::new(&start));
            let off = *pos_i.get(&bounds(&s));
            let (l, c) = idx.position(off);
            prop_assert!(idx.offset(l, c) == off && (idx.line_range(l).contains(&off) || idx.line_range(l).end == off));
            for (i, j, insert) in ops {
                let b = bounds(&s);
                let (x, y) = (*i.get(&b), *j.get(&b));
                let e = TextEdit { range: x.min(y)..x.max(y), text: insert };
                let old: Vec<String> = (0..idx.line_count()).map(|l| s[idx.line_range(l)].into()).collect();
                let (f, r, a) = idx.line_delta(&e);
                e.apply(&mut s);
            idx.apply(&e);
                prop_assert_eq!(&idx, &LineIndex::new(&s));
                let new: Vec<String> = (0..idx.line_count()).map(|l| s[idx.line_range(l)].into()).collect();
                let (f, r, a) = (f as usize, r as usize, a as usize);
                prop_assert!(r >= 1 && a >= 1 && new.len() == old.len() - r + a && old[..f] == new[..f] && old[f + r..] == new[f + a..]);
            }
            let (mut s, mut idx, mut pos) = (start.clone(), LineIndex::new(&start), if down { start.len() } else { 0 });
            for (gap, len, insert) in run {
                let range = if down {
                    let b = s.floor_char_boundary(pos.saturating_sub(gap));
                    s.floor_char_boundary(b.saturating_sub(len))..b
                } else {
                    let a = s.floor_char_boundary(pos + gap);
                    a..s.floor_char_boundary(a + len)
                };
                let e = TextEdit { range, text: insert };
                pos = if down { e.range.start } else { e.range.start + e.text.len() };
                prop_assert_eq!(idx.line_delta(&e), LineIndex::new(&s).line_delta(&e));
                e.apply(&mut s);
            idx.apply(&e);
                let fresh = LineIndex::new(&s);
                prop_assert!(idx == fresh && (0..fresh.line_count()).all(|l| idx.line_range(l) == fresh.line_range(l)) && (0..=s.len() + 1).all(|o| idx.position(o) == fresh.position(o)));
            }
        }
    }
}
