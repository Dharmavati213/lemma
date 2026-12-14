//! Invariant checks for unit and integration tests.

use super::{FileReview, model, turns};
use crate::text::{count_newlines, line_span, to_u32};
use std::ops::Range;

impl FileReview {
    #[doc(hidden)]
    pub fn check_invariants(&self, current: &str) -> Result<(), String> {
        check_model(self, current)?;
        self.check_records()
    }
    #[doc(hidden)]
    pub fn check_every_change(&mut self) {
        self.checking = true;
    }
    pub(super) fn checks(&self) -> bool {
        cfg!(test) || self.checking
    }
    pub(super) fn check_records(&self) -> Result<(), String> {
        self.records.check_costs()?;
        let (mut i, mut grown) = (0, 0);
        for (r, content) in self.records.in_text_order() {
            while self
                .hunks
                .get(i)
                .is_some_and(|h| h.cur_bytes.end <= r.start)
            {
                grown += model::growth(&self.hunks[i]);
                i += 1;
            }
            ret_if!(!self.text_is_at(&r, content, i, grown) => Err(format!("record at {r:?} ({content:?}) mismatches text")));
        }
        Ok(())
    }
}

pub(super) fn check_model(r: &FileReview, cur: &str) -> Result<(), String> {
    let ok = |b: bool, m: &str| b.then_some(()).ok_or_else(|| m.to_owned());
    ok(r.hunks.len() == r.meta.len(), "hunks/meta len mismatch")?;
    let (mut c, mut b) = (0, 0);
    for (h, m) in r.hunks.iter().zip(&r.meta) {
        let cl = to_u32(count_newlines(&cur.as_bytes()[..h.cur_bytes.start]));
        let bl = to_u32(r.baseline.count_newlines(0..h.base_bytes.start));
        let good = h.cur_bytes.start >= c
            && h.base_bytes.start >= b
            && cur
                .get(c..h.cur_bytes.start)
                .is_some_and(|g| r.baseline.range_eq(b..h.base_bytes.start, g))
            && cur.get(h.cur_bytes.clone()) == Some(m.new_text.as_str())
            && r.baseline.range_eq(h.base_bytes.clone(), &h.old_text)
            && h.cur_lines == line_span(cl, &m.new_text)
            && h.base_lines == line_span(bl, &h.old_text)
            && r.hunks.iter().filter(|o| o.id == h.id).count() == 1;
        ok(good, "hunk mismatch")?;
        (c, b) = (h.cur_bytes.end, h.base_bytes.end);
    }
    let g: isize = r.hunks.iter().map(model::growth).sum();
    let tail_ok = cur
        .get(c..)
        .is_some_and(|t| r.baseline.range_eq(b..r.baseline.len(), t))
        && r.current_len == cur.len()
        && r.baseline.len() as isize + g == cur.len() as isize;
    ok(tail_ok, "tail/len mismatch")?;
    let mut last: Option<(u32, Range<usize>)> = None;
    for (t, x) in r.attribution.intervals() {
        let good = x.start <= x.end
            && x.end <= cur.len()
            && last
                .as_ref()
                .is_none_or(|(lt, p)| *lt < t || (*lt == t && p.end < x.start));
        ok(good, "bad attribution")?;
        last = Some((t, x.clone()));
    }
    for h in &r.hunks {
        let mut exp: Vec<u32> = r
            .attribution
            .intervals()
            .filter(|(_, x)| turns::touch(x, &h.cur_bytes))
            .map(|(t, _)| t)
            .collect();
        exp.dedup();
        ok(h.turns == exp, "hunk turns mismatch")?;
    }
    let mut prev: Option<Range<usize>> = None;
    for s in &r.segments.list {
        let good = cur.get(s.range.clone()).is_some()
            && prev.as_ref().is_none_or(|x| {
                (x.start, x.end) <= (s.range.start, s.range.end)
                    && !turns::seg_overlaps(x, &s.range)
            });
        ok(good, "bad segment")?;
        prev = Some(s.range.clone());
    }
    ok(
        r.unknown
            .intervals()
            .all(|(_, x)| x.start <= x.end && x.end <= cur.len()),
        "bad unknown",
    )
}
