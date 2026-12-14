//! Keeps the hunk list an exact model of `current` between `recompute` calls.

use super::records::{Claim, Kind, Pieces, Placement, Step, add_piece};
use super::{FileReview, Meta, hunk_id, mk_hunk, pair_hash};
use crate::text::{
    common_prefix_bytes, common_suffix_bytes, line_span, newlines, offset, shift_bytes,
    shift_lines, signed, to_u32,
};
use crate::{EditClass, Hunk, ReviewEvent};
use std::ops::Range;

const ALIGN_MAX: usize = 4096;

fn inside(cur: &Range<usize>, a: usize, b: usize) -> bool {
    let (s, e) = (cur.start, cur.end);
    (a < b && a < e && b > s) || (a == b && s <= a && a < e) || (s == e && a < s && b > s)
}
fn common_start(x: &str, y: &str, max: usize) -> usize {
    let xb = x.as_bytes();
    x.floor_char_boundary(common_prefix_bytes(&xb[..max.min(xb.len())], y.as_bytes()))
}
fn common_end(x: &str, y: &str, max: usize) -> usize {
    let xb = x.as_bytes();
    let n = common_suffix_bytes(&xb[xb.len() - max.min(xb.len())..], y.as_bytes());
    x.len() - x.ceil_char_boundary(x.len() - n)
}
fn split(len: usize, both: &[(Range<usize>, Option<usize>)]) -> Vec<(Range<usize>, Option<usize>)> {
    let (mut out, mut pos) = (vec![], 0);
    for (x, hint) in both.iter().filter(|(x, _)| x.start < len) {
        if pos < x.start {
            out.push((pos..x.start, None));
        }
        let end = x.end.min(len);
        out.push((x.start..end, Some(hint.unwrap_or(usize::MAX))));
        pos = end;
    }
    if pos < len {
        out.push((pos..len, None));
    }
    out
}

pub(super) fn growth(h: &Hunk) -> isize {
    signed(h.cur_bytes.len()) - signed(h.base_bytes.len())
}

impl FileReview {
    pub(super) fn first_ending_after(&self, x: usize) -> usize {
        self.hunks.partition_point(|h| h.cur_bytes.end <= x)
    }
    pub(super) fn classify_at(&self, i: usize, a: usize, b: usize) -> EditClass {
        match self.hunks.get(i) {
            Some(h) if inside(&h.cur_bytes, a, b) => EditClass::Inside(h.id),
            _ => EditClass::Outside,
        }
    }
    pub(super) fn growth_before(&self, i: usize) -> isize {
        match &self.batch {
            Some(b) => b.growth_before(&self.hunks, i),
            None if 2 * i <= self.hunks.len() => self.hunks[..i].iter().map(growth).sum(),
            None => {
                signed(self.current_len)
                    - signed(self.baseline.len())
                    - self.hunks[i..].iter().map(growth).sum::<isize>()
            }
        }
    }
    pub(super) fn is_char_boundary(&self, x: usize) -> bool {
        ret_if!(x > self.current_len => false);
        let i = self.first_ending_after(x);
        match self.hunks.get(i) {
            Some(h) if h.cur_bytes.start <= x => self.meta[i]
                .new_text
                .is_char_boundary(x - h.cur_bytes.start),
            _ => self
                .baseline
                .is_char_boundary(offset(x, -self.growth_before(i))),
        }
    }
    pub(super) fn current_text(&self, r: &Range<usize>) -> Option<String> {
        ret_if!(r.start > r.end || !self.is_char_boundary(r.start) || !self.is_char_boundary(r.end) => None);
        let mut out = String::with_capacity(r.len());
        self.walk_pieces(r, self.first_ending_after(r.start), None, |p| match p {
            Ok(s) => {
                out.push_str(s);
                true
            }
            Err(br) => self.baseline.try_push_range(br, &mut out),
        })
        .then_some(out)
    }
    pub(super) fn current_text_is(&self, r: &Range<usize>, text: &str) -> bool {
        r.len() == text.len()
            && r.start <= r.end
            && self.is_char_boundary(r.start)
            && self.is_char_boundary(r.end)
            && self.match_pieces(r, text, self.first_ending_after(r.start), None)
    }
    pub(super) fn text_is_at(&self, r: &Range<usize>, text: &str, i: usize, grown: isize) -> bool {
        ret_if!(r.start > r.end || r.end > self.current_len || text.len() != r.len() => false);
        if r.is_empty() {
            return match self.hunks.get(i) {
                Some(h) if h.cur_bytes.start <= r.start => self.meta[i]
                    .new_text
                    .is_char_boundary(r.start - h.cur_bytes.start),
                _ => self.baseline.is_char_boundary(offset(r.start, -grown)),
            };
        }
        self.match_pieces(r, text, i, Some(grown))
    }
    fn match_pieces(
        &self,
        r: &Range<usize>,
        mut rest: &str,
        i: usize,
        grown: Option<isize>,
    ) -> bool {
        self.walk_pieces(r, i, grown, |p| match p {
            Ok(s) => rest.strip_prefix(s).is_some_and(|t| {
                rest = t;
                true
            }),
            Err(br) => rest.split_at_checked(br.len()).is_some_and(|(h, t)| {
                self.baseline.range_eq(br, h) && {
                    rest = t;
                    true
                }
            }),
        })
    }
    fn walk_pieces<'a>(
        &'a self,
        r: &Range<usize>,
        mut i: usize,
        mut grown: Option<isize>,
        mut f: impl FnMut(Result<&'a str, Range<usize>>) -> bool,
    ) -> bool {
        let mut pos = r.start;
        while pos < r.end {
            match self.hunks.get(i) {
                Some(h) if h.cur_bytes.start <= pos => {
                    let (s, end) = (h.cur_bytes.start, r.end.min(h.cur_bytes.end));
                    let sl = some_or!(self.meta[i].new_text.get(pos - s..end - s) => false);
                    ret_if!(!f(Ok(sl)) => false);
                    (pos, grown, i) = (end, grown.map(|g| g + growth(h)), i + 1);
                }
                next => {
                    let end = next.map_or(r.end, |h| h.cur_bytes.start.min(r.end));
                    let at = offset(pos, -*grown.get_or_insert_with(|| self.growth_before(i)));
                    ret_if!(!f(Err(at..at + (end - pos))) => false);
                    pos = end;
                }
            }
        }
        true
    }
    pub(super) fn gap_lines(&self, i: usize, at: usize) -> (u32, u32) {
        let (cur, base, from) = match i.checked_sub(1) {
            Some(k) => {
                let h = &self.hunks[k];
                let cl = h
                    .cur_lines
                    .start
                    .saturating_add(newlines(&self.meta[k].new_text));
                let bl = h.base_lines.start.saturating_add(newlines(&h.old_text));
                (cl, bl, h.base_bytes.end)
            }
            None => (0, 0, 0),
        };
        if let Some(next) = self.hunks.get(i)
            && next.base_bytes.start - at < at - from
        {
            let n = to_u32(self.baseline.count_newlines(at..next.base_bytes.start));
            return (
                next.cur_lines.start.saturating_sub(n),
                next.base_lines.start.saturating_sub(n),
            );
        }
        let n = to_u32(self.baseline.count_newlines(from..at));
        (cur.saturating_add(n), base.saturating_add(n))
    }
    pub(super) fn free_occurrence(&mut self, old: &str, new: &str, pref: Option<u64>) -> u64 {
        let (hunks, batch) = (&self.hunks, &self.batch);
        let free = |o: &u64| {
            let id = hunk_id(old, new, *o);
            batch
                .as_ref()
                .map_or_else(|| hunks.iter().all(|h| h.id != id), |b| !b.has(id))
        };
        if let Some(o) = pref.filter(free) {
            return o;
        }
        let pair = pair_hash(old, new);
        let o = (self.free_hints.get(&pair).copied().unwrap_or(0)..)
            .find(free)
            .unwrap_or_default();
        self.free_hints.insert(pair, o.saturating_add(1));
        o
    }
    pub(super) fn fold_back(&mut self, a: usize, base_at: usize, text: &str) -> bool {
        let i = self.hunks.partition_point(|h| h.base_bytes.start < base_at);
        let in_gap = i.checked_sub(1).is_none_or(|k| {
            self.hunks[k].base_bytes.end <= base_at && self.hunks[k].cur_bytes.end <= a
        }) && self.hunks.get(i).is_none_or(|h| a <= h.cur_bytes.start);
        in_gap
            && offset(base_at, self.growth_before(i)) == a
            && self.fold_at(i, base_at, a, a, text)
    }
    pub(super) fn fold_both(&mut self, a: usize, b: usize, base: usize, text: &str) -> bool {
        let n = b - a;
        let bad = self.batch.is_some()
            || base + n > self.baseline.len()
            || !self.baseline.is_char_boundary(base)
            || !self.baseline.is_char_boundary(base + n);
        ret_if!(bad => false);
        let (c1, c2) = self.touching(a, b);
        let d1 = self.hunks.partition_point(|h| h.base_bytes.end < base);
        let d2 = d1
            + self.hunks[d1..]
                .iter()
                .take_while(|h| h.base_bytes.start <= base + n)
                .count();
        let (i, j) = (c1.min(d1), c2.max(d2));
        let before = self.growth_before(i);
        ret_if!(i == j && offset(base, before) == a => self.fold_at(i, base, a, b, text));
        let after = before + self.hunks[i..j].iter().map(growth).sum::<isize>();
        let (mut start, mut end) = (a.min(offset(base, before)), b.max(offset(base + n, after)));
        if let (Some(f), Some(l)) = (self.hunks[i..j].first(), self.hunks[i..j].last()) {
            (start, end) = (start.min(f.cur_bytes.start), end.max(l.cur_bytes.end));
        }
        let (bs, be) = (offset(start, -before), offset(end, -after));
        let lines0 = match self.hunks.get(i) {
            Some(f) if i < j && start == f.cur_bytes.start => {
                (f.cur_lines.start, f.base_lines.start)
            }
            _ => self.gap_lines(i, bs),
        };
        let mut cur = self.region_cur_text(i, j, bs, be, end - start + text.len());
        let mut old = self.baseline.range_to_string(bs..be);
        let (at, bat) = (a - start, base - bs);
        ret_if!(cur.get(at..at + n).is_none() || cur.get(at..at + n) != old.get(bat..bat + n) => false);
        let lines = i64::from(newlines(text)) - i64::from(newlines(&cur[at..at + n]));
        let delta = signed(text.len()) - signed(n);
        cur.replace_range(at..at + n, text);
        old.replace_range(bat..bat + n, text);
        self.baseline.replace_range(base..base + n, text);
        self.splice_hunk(
            (i, j),
            (start..offset(end, delta), bs..offset(be, delta)),
            lines0,
            (cur, old),
            (delta, lines, true),
        );
        true
    }
    pub(super) fn fold_at(&mut self, i: usize, at: usize, a: usize, b: usize, text: &str) -> bool {
        let Some(rem) = self.baseline.try_count_newlines(at..at + (b - a)) else {
            debug_assert!(false, "edit {a}..{b} does not map into baseline");
            return false;
        };
        let lines = i64::from(newlines(text)) - i64::from(to_u32(rem));
        let delta = signed(text.len()) - signed(b - a);
        self.baseline.replace_range(at..at + (b - a), text);
        for h in &mut self.hunks[i..] {
            shift_bytes(&mut h.cur_bytes, delta);
            shift_bytes(&mut h.base_bytes, delta);
            shift_lines(&mut h.cur_lines, lines);
            shift_lines(&mut h.base_lines, lines);
        }
        true
    }
    pub(super) fn edit_as_classified(&mut self, a: usize, b: usize, text: &str) -> Option<usize> {
        let first = self.first_ending_after(a);
        match self.classify_at(first, a, b) {
            EditClass::Outside => {
                let at = offset(a, -self.growth_before(first));
                self.fold_at(first, at, a, b, text).then_some(at)
            }
            EditClass::Inside(_) => {
                if self.inside_unchanged(first, a, b) {
                    let at = offset(a, -self.growth_before(first));
                    ret_if!(self.fold_both(a, b, at, text) => Some(at));
                }
                self.edit_inside(first, a, b, text);
                None
            }
        }
    }
    pub(super) fn inside_unchanged(&self, first: usize, a: usize, b: usize) -> bool {
        self.hunks[first..]
            .iter()
            .zip(&self.meta[first..])
            .take_while(|(h, _)| inside(&h.cur_bytes, a, b))
            .all(|(h, m)| h.old_text == m.new_text)
    }
    pub(super) fn edit_inside(&mut self, first: usize, a: usize, b: usize, text: &str) {
        let end = first
            + self.hunks[first..]
                .iter()
                .take_while(|h| inside(&h.cur_bytes, a, b))
                .count();
        self.edit_hunks_inside(first, end, a, b, text);
    }
    pub(super) fn edit_inside_touching(&mut self, a: usize, b: usize, text: &str) {
        let (f, e) = self.touching(a, b);
        self.edit_hunks_inside(f, e, a, b, text);
    }
    pub(super) fn touching(&self, a: usize, b: usize) -> (usize, usize) {
        let f = self.hunks.partition_point(|h| h.cur_bytes.end < a);
        (
            f,
            f + self.hunks[f..]
                .iter()
                .take_while(|h| h.cur_bytes.start <= b)
                .count(),
        )
    }
    fn edit_hunks_inside(&mut self, first: usize, end: usize, a: usize, b: usize, text: &str) {
        for k in first..end {
            if self.meta[k].edit_reported != Some(self.turn) {
                self.events.push(ReviewEvent::UserEditedInHunk {
                    lines: self.hunks[k].cur_lines.clone(),
                });
            }
        }
        let (idx, _) = self.merge_edit(first, end, a, b, text);
        (self.hunks[idx].user_touched, self.meta[idx].edit_reported) = (true, Some(self.turn));
    }
    pub(super) fn edit_proposal(&mut self, a: usize, b: usize, text: &str) -> (usize, String) {
        let (f, e) = self.touching(a, b);
        self.merge_edit(f, e, a, b, text)
    }
    pub(super) fn aligned(&self, a: usize, b: usize) -> Pieces {
        let (mut out, mut i, mut pos) = (vec![], self.first_ending_after(a), a);
        while pos < b {
            match self.hunks.get(i) {
                Some(h) if h.cur_bytes.start < b => {
                    let (s, e) = (h.cur_bytes.start, h.cur_bytes.end);
                    if pos < s {
                        add_piece(&mut out, pos - a..s - a);
                        pos = s;
                    }
                    let (end, new, old) = (
                        e.min(b),
                        self.meta[i].new_text.as_str(),
                        h.old_text.as_str(),
                    );
                    let (room, mut st) = (new.len().min(old.len()), 0);
                    if pos - s < ALIGN_MAX {
                        st = common_start(new, old, (end - s).min(room));
                        if s + st > pos {
                            add_piece(&mut out, pos - a..(s + st).min(end) - a);
                        }
                    }
                    if e - end < ALIGN_MAX {
                        let tail = common_end(new, old, (e - pos).min(room - st));
                        if e - tail < end {
                            add_piece(&mut out, (e - tail).max(pos) - a..end - a);
                        }
                    }
                    (pos, i) = (end, i + 1);
                }
                _ => {
                    add_piece(&mut out, pos - a..b - a);
                    pos = b;
                }
            }
        }
        out
    }
    fn base_of(&self, x: usize, y: usize) -> Option<usize> {
        let i = self.first_ending_after(x);
        let h = some_or!(self.hunks.get(i).filter(|h| h.cur_bytes.start < y.max(x + 1)) => Some(offset(x, -self.growth_before(i))));
        let (s, e, new, old) = (
            h.cur_bytes.start,
            h.cur_bytes.end,
            self.meta[i].new_text.as_str(),
            h.old_text.as_str(),
        );
        let no_next = y <= e || self.hunks.get(i + 1).is_none_or(|n| n.cur_bytes.start >= y);
        ret_if!((x == y && x == s) || (new == old && no_next) => Some(offset(x, -self.growth_before(i))));
        ret_if!(!no_next || (x < s && y > e) => None);
        let lim = ALIGN_MAX.min(new.len()).min(old.len());
        if y <= e && y - s <= lim && common_start(new, old, y - s) == y - s {
            Some(if x < s {
                offset(x, -self.growth_before(i))
            } else {
                h.base_bytes.start + (x - s)
            })
        } else if x >= s && e - x <= lim && common_end(new, old, e - x) == e - x {
            Some(h.base_bytes.end - (e - x))
        } else {
            None
        }
    }
    pub(super) fn edit_placed(
        &mut self,
        a: usize,
        b: usize,
        text: &str,
        pl: &Placement,
    ) -> (Placement, Option<usize>) {
        let (mut placed, mut proposal, mut targets) = (Placement::default(), false, vec![]);
        if let Some(cur) = self.current_text(&(a..b)) {
            let at = |r: &Range<usize>| {
                (cur.is_char_boundary(r.start) && cur.is_char_boundary(r.end))
                    .then(|| self.base_of(a + r.start, a + r.end))
                    .flatten()
            };
            for (r, hint) in &pl.deleted {
                let Some(piece) = cur.get(r.clone()) else {
                    continue;
                };
                let n = r.len();
                let free = |k: usize, out: &[(Range<usize>, Option<usize>)]| {
                    out.iter().all(|(x, _)| x.end <= k || k + n <= x.start)
                };
                let found = hint
                    .map(|bs| (r.clone(), bs))
                    .or_else(|| at(r).map(|bs| (r.clone(), bs)))
                    .or_else(|| {
                        (0..=cur.len().saturating_sub(n)).find_map(|k| {
                            let x = k..k + n;
                            (free(k, &targets) && cur.get(x.clone()) == Some(piece))
                                .then(|| at(&x).map(|bs| (x, bs)))
                                .flatten()
                        })
                    });
                if let Some((x, bs)) = found.filter(|(x, _)| free(x.start, &targets)) {
                    let idx = targets.partition_point(|(y, _)| y.start < x.start);
                    targets.insert(idx, (x, Some(bs)));
                }
            }
        }
        for (r, tag) in split(b - a, &targets).into_iter().rev() {
            let (x, y) = (a + r.start, a + r.end);
            let held = |bs: &usize| {
                self.current_text(&(x..y))
                    .is_some_and(|p| self.baseline.range_eq(*bs..*bs + (y - x), &p))
            };
            let base = tag
                .filter(|&v| v != usize::MAX)
                .filter(held)
                .or_else(|| tag.and_then(|_| self.base_of(x, y)))
                .filter(|&bs| self.fold_both(x, y, bs, ""));
            if let Some(bs) = base {
                placed.deleted.push((r, Some(bs)));
            } else {
                self.edit_proposal(x, y, "");
                proposal = true;
            }
            self.current_len -= y - x;
        }
        placed.deleted.reverse();
        let mut pos = a;
        for (r, tag) in split(text.len(), &pl.inserted) {
            let (Some(piece), true) = (text.get(r.clone()), text.is_char_boundary(r.end)) else {
                let rest = &text[r.start..];
                self.edit_proposal(pos, pos, rest);
                (self.current_len, proposal) = (self.current_len + rest.len(), true);
                break;
            };
            let base = tag.and_then(|v| {
                (v != usize::MAX)
                    .then_some(v)
                    .filter(|&bs| {
                        self.baseline.is_char_boundary(bs) && self.fold_both(pos, pos, bs, piece)
                    })
                    .or_else(|| {
                        self.base_of(pos, pos)
                            .filter(|&bs| self.fold_both(pos, pos, bs, piece))
                    })
            });
            if let Some(bs) = base {
                placed.inserted.push((r, Some(bs)));
            } else {
                self.edit_proposal(pos, pos, piece);
                proposal = true;
            }
            (self.current_len, pos) = (self.current_len + piece.len(), pos + piece.len());
        }
        let idx = proposal
            .then(|| {
                let (f, e) = self.touching(a, a + text.len());
                (f < e).then_some(f)
            })
            .flatten();
        (placed, idx)
    }
    pub(super) fn reinserted_deletion(&self, a: usize, b: usize, text: &str) -> Option<usize> {
        let k =
            (a == b && !text.is_empty()).then(|| self.first_ending_after(a).checked_sub(1))??;
        (self.hunks[k].cur_bytes == (a..a) && self.hunks[k].old_text == text).then_some(k)
    }
    pub(super) fn apply_claim(&mut self, claim: Claim, k: usize) {
        match (claim.kind, claim.step) {
            (Kind::Agent, Step::Undo)
                if claim.done && !(claim.record.is_some() && claim.turn.is_none()) =>
            {
                if self.meta[k].undo_reported != Some(self.turn) {
                    self.events.push(ReviewEvent::UndoneByUser {
                        lines: self.hunks[k].cur_lines.clone(),
                    });
                    self.meta[k].undo_reported = Some(self.turn);
                }
            }
            (Kind::Reject(reopen), Step::Undo) if claim.done => self.meta[k].reopen = Some(reopen),
            _ => {}
        }
    }
    fn region_cur_text(&self, i: usize, j: usize, bs: usize, be: usize, cap: usize) -> String {
        let (mut cur, mut pos) = (String::with_capacity(cap), bs);
        for (h, m) in self.hunks[i..j].iter().zip(&self.meta[i..j]) {
            self.baseline.push_range(pos..h.base_bytes.start, &mut cur);
            cur.push_str(&m.new_text);
            pos = h.base_bytes.end;
        }
        self.baseline.push_range(pos..be, &mut cur);
        cur
    }
    fn splice_hunk(
        &mut self,
        (i, j): (usize, usize),
        (cur_bytes, base_bytes): (Range<usize>, Range<usize>),
        lines0: (u32, u32),
        (cur, old_text): (String, String),
        (delta, lines, shift_base): (isize, i64, bool),
    ) {
        let user_touched = self.hunks[i..j].iter().any(|h| h.user_touched);
        let (id, meta) = if i < j {
            let m = &self.meta[i..j];
            let meta = Meta {
                new_text: cur,
                occurrence: m[0].occurrence,
                edit_reported: m.iter().filter_map(|x| x.edit_reported).max(),
                undo_reported: m.iter().filter_map(|x| x.undo_reported).max(),
                reopen: m.iter().find_map(|x| x.reopen),
                ..Default::default()
            };
            (self.hunks[i].id, meta)
        } else {
            let occ = self.free_occurrence(&old_text, &cur, None);
            let pair = Some(pair_hash(&old_text, &cur));
            (
                hunk_id(&old_text, &cur, occ),
                Meta {
                    new_text: cur,
                    occurrence: occ,
                    pair,
                    ..Default::default()
                },
            )
        };
        let ls = (
            line_span(lines0.1, &old_text),
            line_span(lines0.0, &meta.new_text),
        );
        let hunk = mk_hunk(id, ls, (base_bytes, cur_bytes), old_text, user_touched);
        if j > i + 1 {
            self.free_hints.clear();
        }
        if !shift_base && let Some(b) = &mut self.batch {
            b.merged(i, &self.hunks[i..j], hunk.id, lines);
        }
        self.hunks.splice(i..j, [hunk]);
        self.meta.splice(i..j, [meta]);
        for h in &mut self.hunks[i + 1..] {
            shift_bytes(&mut h.cur_bytes, delta);
            shift_lines(&mut h.cur_lines, lines);
            if shift_base {
                shift_bytes(&mut h.base_bytes, delta);
                shift_lines(&mut h.base_lines, lines);
            }
        }
    }
    fn merge_edit(
        &mut self,
        i: usize,
        j: usize,
        a: usize,
        b: usize,
        text: &str,
    ) -> (usize, String) {
        let (start, bs, cl, bl) = match self.hunks[i..j].first() {
            Some(h) if h.cur_bytes.start <= a => (
                h.cur_bytes.start,
                h.base_bytes.start,
                h.cur_lines.start,
                h.base_lines.start,
            ),
            _ => {
                let at = offset(a, -self.growth_before(i));
                let (cl, bl) = self.gap_lines(i, at);
                (a, at, cl, bl)
            }
        };
        let (end, be) = match self.hunks[i..j].last() {
            Some(h) if h.cur_bytes.end >= b => (h.cur_bytes.end, h.base_bytes.end),
            _ => (b, offset(b, -self.growth_before(j))),
        };
        let mut cur = self.region_cur_text(i, j, bs, be, end - start + text.len());
        let removed = cur[a - start..b - start].to_owned();
        let lines = i64::from(newlines(text)) - i64::from(newlines(&removed));
        let delta = signed(text.len()) - signed(b - a);
        cur.replace_range(a - start..b - start, text);
        let old = self.baseline.range_to_string(bs..be);
        self.splice_hunk(
            (i, j),
            (start..offset(end, delta), bs..be),
            (cl, bl),
            (cur, old),
            (delta, lines, false),
        );
        (i, removed)
    }
}
