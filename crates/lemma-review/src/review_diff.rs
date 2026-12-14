//! Bounded unified diff of a review's hunks for `get_review_state`.

use crate::Hunk;
use crate::diff::{LineDiff, LineHunk};
use crate::edits::{group_len, write_group};
use crate::text::line_span;
use std::ops::{Range, RangeInclusive};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffLimit {
    pub changes: usize,
    pub bytes: usize,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftOut {
    pub changes: usize,
    pub lines: RangeInclusive<u32>,
}

pub fn review_diff(
    path: &str,
    base: &str,
    cur: &str,
    hunks: &[Hunk],
    limit: DiffLimit,
) -> (String, Option<LeftOut>) {
    ret_if!(hunks.is_empty() || base == cur => (String::new(), None));
    let line_hunks: Vec<LineHunk> = if hunks_fit(base, cur, hunks) {
        hunks
            .iter()
            .map(|h| LineHunk {
                old_lines: h.base_lines.clone(),
                new_lines: h.cur_lines.clone(),
                old_bytes: h.base_bytes.clone(),
                new_bytes: h.cur_bytes.clone(),
                words: vec![],
                ops: 0..0,
            })
            .collect()
    } else {
        LineDiff::new(base, cur).hunks(false)
    };
    let mut out = format!("--- a/{path}\n+++ b/{path}\n");
    let (mut written, mut cut, mut rest, mut buf) = (0, false, &line_hunks[..], String::new());
    let left_out = |out: String, rest: &[LineHunk], written: usize| {
        let first = rest[0].new_lines.start + 1;
        let last = rest
            .iter()
            .map(|h| h.new_lines.end.max(h.new_lines.start + 1))
            .max()
            .unwrap_or(first);
        let text = if written == 0 { String::new() } else { out };
        (
            text,
            Some(LeftOut {
                changes: rest.len(),
                lines: first..=last,
            }),
        )
    };
    while !rest.is_empty() {
        ret_if!(cut || written >= limit.changes || out.len() >= limit.bytes => left_out(out, rest, written));
        let whole = group_len(rest);
        let mut n = whole.min(limit.changes - written);
        loop {
            buf.clear();
            let lim = rest
                .get(n)
                .map_or(base.len(), |nx| nx.old_bytes.start.min(base.len()));
            write_group(&mut buf, &rest[..n], base, cur, lim);
            if out.len() + buf.len() <= limit.bytes {
                break;
            }
            ret_if!(n == 1 => left_out(out, rest, written));
            n /= 2;
        }
        out.push_str(&buf);
        written += n;
        cut = n < whole;
        rest = &rest[n..];
    }
    (out, None)
}

fn hunks_fit(base: &str, cur: &str, hunks: &[Hunk]) -> bool {
    let ok = |s: &str, r: &Range<usize>| {
        let b = s.as_bytes();
        r.start <= r.end
            && r.end <= b.len()
            && s.is_char_boundary(r.start)
            && s.is_char_boundary(r.end)
            && (r.start == 0 || b[r.start - 1] == b'\n')
            && (r.end == b.len() || r.end == 0 || b[r.end - 1] == b'\n')
    };
    let (mut pb, mut pc, mut pl) = (0, 0, 0);
    for h in hunks {
        let bad = !ok(base, &h.base_bytes)
            || !ok(cur, &h.cur_bytes)
            || h.base_bytes.start < pb
            || h.cur_bytes.start < pc
            || h.base_lines.start < pl
            || base[h.base_bytes.clone()] != h.old_text
            || line_span(h.base_lines.start, &base[h.base_bytes.clone()]) != h.base_lines
            || line_span(h.cur_lines.start, &cur[h.cur_bytes.clone()]) != h.cur_lines;
        ret_if!(bad => false);
        (pb, pc, pl) = (h.base_bytes.end, h.cur_bytes.end, h.base_lines.end);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileReview, unified_diff};
    use lemma_core::{Origin, TextEdit};

    const MAX: usize = usize::MAX;
    fn lim(changes: usize, bytes: usize) -> DiffLimit {
        DiffLimit { changes, bytes }
    }
    fn lo(changes: usize, lines: RangeInclusive<u32>) -> Option<LeftOut> {
        Some(LeftOut { changes, lines })
    }
    fn rev(base: &str, edits: &[(&str, &str)]) -> (FileReview, String) {
        let (mut r, mut t) = (FileReview::new(base.into()), base.to_owned());
        for (o, n) in edits {
            let at = t.find(o).unwrap();
            let e = TextEdit {
                range: at..at + o.len(),
                text: (*n).into(),
            };
            r.on_edit(&e, Origin::Agent { call: 1 });
            t.replace_range(e.range, &e.text);
        }
        r.recompute(&t);
        (r, t)
    }
    fn lines(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    #[test]
    fn matches_unified_and_limits() {
        let b = lines(60);
        for e in [
            &[("line 3\n", "line three\n"), ("line 40\n", "line forty\n")][..],
            &[
                ("line 10\n", "x\n"),
                ("line 14\n", "y\n"),
                ("line 20\n", "z\n"),
            ],
            &[("line 30\n", "line 30\nnew\nnewer\n")],
            &[("line 59\nline 60\n", "")],
            &[("line 1\n", ""), ("line 33\n", "")],
        ] {
            let (r, t) = rev(&b, e);
            assert_eq!(
                review_diff("a.tex", &b, &t, r.hunks(), lim(MAX, MAX)),
                (unified_diff("a.tex", &b, &t), None)
            );
        }
        let (r, t) = rev("a\nb\nc", &[("c", "C")]);
        let d = review_diff("b.tex", "a\nb\nc", &t, r.hunks(), lim(MAX, MAX)).0;
        assert!(
            d == unified_diff("b.tex", "a\nb\nc", &t)
                && d.ends_with("+C\n\\ No newline at end of file\n")
        );

        let b100 = lines(100);
        let owned: Vec<_> = (0..10)
            .map(|i| {
                (
                    format!("line {}\n", 10 * i + 5),
                    format!("line {}!\n", 10 * i + 5),
                )
            })
            .collect();
        let pairs: Vec<_> = owned
            .iter()
            .map(|(x, y)| (x.as_str(), y.as_str()))
            .collect();
        let (r, t) = rev(&b100, &pairs);
        let full = unified_diff("c.tex", &b100, &t);
        let (d, l) = review_diff("c.tex", &b100, &t, r.hunks(), lim(4, MAX));
        assert!(full.starts_with(&d) && d.matches("@@ -").count() == 4 && l == lo(6, 45..=95));
        let (d, l) = review_diff("c.tex", &b100, &t, r.hunks(), lim(MAX, 300));
        assert!(
            full.starts_with(&d)
                && d.len() <= 300
                && d.matches("@@ -").count() == 3
                && l.map(|x| x.changes) == Some(7)
        );

        let b20 = lines(20);
        let (r, t) = rev(
            &b20,
            &[
                ("line 2\n", "line 2!\n"),
                ("line 5\n", "line 5!\n"),
                ("line 8\n", "line 8!\n"),
                ("line 11\n", "line 11!\n"),
            ],
        );
        let (d, l) = review_diff("d.tex", &b20, &t, r.hunks(), lim(3, MAX));
        assert!(d.contains("@@ -1,10 +1,10 @@") && !d.contains("line 11!") && l == lo(1, 11..=11));
        let (d, l) = review_diff("d.tex", &b20, &t, r.hunks(), lim(MAX, 90));
        assert!(
            d.contains("+line 2!\n") && !d.contains("line 5!") && l.map(|x| x.changes) == Some(3)
        );

        let long: String = (0..40).map(|i| format!("a new line {i}\n")).collect();
        let grown = format!("line 15\n{long}");
        let (r, t) = rev(
            &b20,
            &[("line 3\n", "line 3!\n"), ("line 15\n", grown.as_str())],
        );
        let (d, l) = review_diff("e.tex", &b20, &t, r.hunks(), lim(MAX, 200));
        assert!(d.contains("+line 3!\n") && !d.contains("a new line") && l == lo(1, 16..=55));
        let mut created = FileReview::new(String::new());
        created.on_edit(
            &TextEdit::insert(0, long.as_str()),
            Origin::Agent { call: 1 },
        );
        created.recompute(&long);
        assert_eq!(
            review_diff("f.tex", "", &long, created.hunks(), lim(MAX, 200)),
            (String::new(), lo(1, 1..=40))
        );
        let s20 = lines(20);
        assert_eq!(
            review_diff("c.tex", &b100, &s20, r.hunks(), lim(MAX, MAX)).0,
            unified_diff("c.tex", &b100, &s20)
        );
    }
}
