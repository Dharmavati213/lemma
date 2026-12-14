//! Line diff shared by `FileReview::recompute`, `minimal_edits`, and `unified_diff`.

use crate::text::{
    common_prefix_bytes, common_suffix_bytes, count_newlines, line_start_of, to_u32,
};
use crate::{Side, WordSpan};
use similar::{Algorithm, ChangeTag, DiffOp, DiffTag, InlineChangeOptions, TextDiff};
use std::ops::Range;
use std::time::{Duration, Instant};

pub(crate) const WORD_TIMEOUT: Duration = Duration::from_millis(8);
const MAX_WORD_LINES: usize = 200;
const MAX_WORD_BYTES: usize = 64 * 1024;
const MAX_WORD_SHARE: f64 = 0.5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LineHunk {
    pub old_lines: Range<u32>,
    pub new_lines: Range<u32>,
    pub old_bytes: Range<usize>,
    pub new_bytes: Range<usize>,
    pub words: Vec<WordSpan>,
    pub(crate) ops: Range<usize>,
}

fn split_lines(mid: &str, mut pos: usize) -> (Vec<&str>, Vec<usize>) {
    let lines: Vec<&str> = mid.split_inclusive('\n').collect();
    let mut st = Vec::with_capacity(lines.len() + 1);
    for l in &lines {
        st.push(pos);
        pos += l.len();
    }
    st.push(pos);
    (lines, st)
}

pub(crate) struct LineDiff<'a> {
    prefix: usize,
    old_st: Vec<usize>,
    new_st: Vec<usize>,
    diff: TextDiff<'a, 'a, str>,
}

impl<'a> LineDiff<'a> {
    pub fn new(old: &'a str, new: &'a str) -> Self {
        let (ob, nb) = (old.as_bytes(), new.as_bytes());
        let pre = line_start_of(ob, common_prefix_bytes(ob, nb));
        let mut suf = common_suffix_bytes(&ob[pre..], &nb[pre..]);
        let ls = |t: &[u8], i: usize| i == pre || t[i - 1] == b'\n';
        if suf > 0 && !(ls(ob, ob.len() - suf) && ls(nb, nb.len() - suf)) {
            let tail = &ob[ob.len() - suf..];
            suf = tail
                .iter()
                .position(|&c| c == b'\n')
                .map_or(0, |r| suf - r - 1);
        }
        let (ol, old_st) = split_lines(&old[pre..old.len() - suf], pre);
        let (nl, new_st) = split_lines(&new[pre..new.len() - suf], pre);
        let diff = TextDiff::configure()
            .algorithm(Algorithm::Myers)
            .diff_slices(&ol, &nl);
        Self {
            prefix: count_newlines(&ob[..pre]),
            old_st,
            new_st,
            diff,
        }
    }

    pub fn hunks(&self, words: bool) -> Vec<LineHunk> {
        let (ops, mut out, mut i) = (self.diff.ops(), vec![], 0);
        let abs = |r: &Range<usize>| to_u32(self.prefix + r.start)..to_u32(self.prefix + r.end);
        while i < ops.len() {
            if ops[i].tag() == DiffTag::Equal {
                i += 1;
                continue;
            }
            let j = ops[i..]
                .iter()
                .position(|o| o.tag() == DiffTag::Equal)
                .map_or(ops.len(), |n| i + n);
            let old = ops[i].old_range().start..ops[j - 1].old_range().end;
            let new = ops[i].new_range().start..ops[j - 1].new_range().end;
            out.push(LineHunk {
                old_lines: abs(&old),
                new_lines: abs(&new),
                old_bytes: self.old_st[old.start]..self.old_st[old.end],
                new_bytes: self.new_st[new.start]..self.new_st[new.end],
                words: vec![],
                ops: i..j,
            });
            i = j;
        }
        if words {
            self.refine_words(&mut out, Instant::now() + WORD_TIMEOUT, |_, _| None);
        }
        out
    }

    pub fn refine_words(
        &self,
        hunks: &mut [LineHunk],
        dl: Instant,
        mut known: impl FnMut(usize, &LineHunk) -> Option<Vec<WordSpan>>,
    ) -> Vec<bool> {
        let ops = self.diff.ops();
        let mut exact = Vec::with_capacity(hunks.len());
        for (i, h) in hunks.iter_mut().enumerate() {
            if let Some(words) = known(i, h) {
                h.words = words;
                exact.push(true);
                continue;
            }
            let grp = &ops[h.ops.clone()];
            let (o0, n0, mut ran) = (grp[0].old_range().start, grp[0].new_range().start, false);
            for op in grp.iter().filter(|op| op.tag() == DiffTag::Replace) {
                ran |= self.word_spans(op, o0, n0, dl, &mut h.words);
            }
            exact.push(!ran || Instant::now() < dl);
        }
        exact
    }

    fn word_spans(
        &self,
        op: &DiffOp,
        o0: usize,
        n0: usize,
        dl: Instant,
        out: &mut Vec<WordSpan>,
    ) -> bool {
        let big = |st: &[usize], r: Range<usize>| {
            r.len() > MAX_WORD_LINES || st[r.end] - st[r.start] > MAX_WORD_BYTES
        };
        ret_if!(big(&self.old_st, op.old_range()) || big(&self.new_st, op.new_range()) => false);
        let mut spans: Vec<Range<usize>> = vec![];
        for ch in self.diff.iter_inline_changes_with_options_deadline(
            op,
            InlineChangeOptions::new(),
            Some(dl),
        ) {
            let (side, line) = match (ch.tag(), ch.old_index(), ch.new_index()) {
                (ChangeTag::Delete, Some(i), _) => (Side::Old, i - o0),
                (ChangeTag::Insert, _, Some(i)) => (Side::New, i - n0),
                _ => continue,
            };
            spans.clear();
            let (mut chg, mut tot, mut at) = (0usize, 0usize, 0usize);
            for &(emph, val) in ch.values() {
                let (end, vis) = (
                    at + val.len(),
                    val.chars().filter(|c| !c.is_whitespace()).count(),
                );
                tot += vis;
                if emph && end > at {
                    chg += vis;
                    match spans.last_mut() {
                        Some(r) if r.end == at => r.end = end,
                        _ => spans.push(at..end),
                    }
                }
                at = end;
            }
            if chg as f64 <= MAX_WORD_SHARE * tot as f64 {
                for b in &spans {
                    out.push(WordSpan {
                        side,
                        line: to_u32(line),
                        bytes: to_u32(b.start)..to_u32(b.end),
                    });
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_diff_and_words() {
        type H<'a> = (Range<u32>, Range<u32>, &'a str, &'a str);
        let sum = |o: &'static str, n: &'static str| -> Vec<H<'static>> {
            LineDiff::new(o, n)
                .hunks(true)
                .into_iter()
                .map(|h| (h.old_lines, h.new_lines, &o[h.old_bytes], &n[h.new_bytes]))
                .collect()
        };
        for &(o, n, exp) in &[
            ("", "", &[][..]),
            ("a\nb", "a\nb", &[]),
            ("a\nc\n", "a\nb\nc\n", &[(1..1, 1..2, "", "b\n")]),
            ("b\nc\n", "a\nb\nc\n", &[(0..0, 0..1, "", "a\n")]),
            ("a\nb\nc\n", "a\nc\n", &[(1..2, 1..1, "b\n", "")]),
            ("", "x\ny\n", &[(0..0, 0..2, "", "x\ny\n")]),
            ("a\nb", "a\nb\n", &[(1..2, 1..2, "b", "b\n")]),
            ("a\nb\n", "a\nb", &[(1..2, 1..2, "b\n", "b")]),
            ("a\nb", "a\n", &[(1..2, 1..1, "b", "")]),
            (
                "a\rb\nc\n",
                "a\rB\nc\n",
                &[(0..1, 0..1, "a\rb\n", "a\rB\n")],
            ),
            ("xabc\n", "yabc\n", &[(0..1, 0..1, "xabc\n", "yabc\n")]),
            ("ab\nab\n", "ab\n", &[(1..2, 1..1, "ab\n", "")]),
            (
                "1\n2\n3\n4\n5\n",
                "1\nX\n3\n4\nY\n",
                &[(1..2, 1..2, "2\n", "X\n"), (4..5, 4..5, "5\n", "Y\n")],
            ),
        ] {
            assert_eq!(sum(o, n), exp);
        }
        let d = LineDiff::new(
            "a\nlet x = alpha + 1;\nb\n",
            "a\nlet x = beta + 1;\nb\nnew\n",
        );
        let (mut ok, mut late, mut known) = (d.hunks(false), d.hunks(false), d.hunks(false));
        let fut = Instant::now() + Duration::from_secs(60);
        assert_eq!(d.refine_words(&mut ok, fut, |_, _| None), [true, true]);
        let ws = |side, bytes| WordSpan {
            side,
            line: 0,
            bytes,
        };
        assert!(
            ok[0].words == [ws(Side::Old, 8..13), ws(Side::New, 8..12)] && ok[1].words.is_empty()
        );
        assert_eq!(
            d.refine_words(&mut late, Instant::now(), |_, _| None),
            [false, true]
        );
        let w = ok[0].words.clone();
        assert_eq!(
            d.refine_words(&mut known, Instant::now(), |i, _| (i == 0)
                .then(|| w.clone())),
            [true, true]
        );
        assert_eq!(known, ok);
    }
}
