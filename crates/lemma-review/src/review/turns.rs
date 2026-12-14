//! Per-turn attribution (`Attribution`), exact per-turn inverses (`Segments`, `Parked`),
//! and per-turn accept/reject (`accept_turn`, `reject_turn`).

use super::journal::Entry;
use super::records::{Claim, Kind, Step};
use super::{FileReview, Reopen, pair_hash};
use crate::text::{
    common_prefix, common_suffix, line_end_of, line_span, line_start_of, newlines, shift_bytes,
    signed, trimmed_edit, union,
};
use crate::{EditClass, Hunk, ReviewEvent};
use lemma_core::{Origin, TextEdit, fnv1a64};
use std::collections::BTreeMap;
use std::ops::Range;

pub(super) const MAX_SLIDE: usize = 256;
const MAX_SEGMENT_BYTES: usize = 256 * 1024;

pub(super) fn touch(x: &Range<usize>, y: &Range<usize>) -> bool {
    x.start <= y.end && y.start <= x.end
}
pub(super) fn seg_overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => false,
        (false, true) => a.start < b.start && b.start < a.end,
        (true, false) => b.start < a.start && a.start < b.end,
        (false, false) => a.start < b.end && b.start < a.end,
    }
}
fn shift(r: &mut Range<usize>, a: usize, b: usize, len: usize) {
    let (s, e) = (r.start, r.end);
    if s == e {
        let p = if s <= a {
            s
        } else if s >= b {
            s - (b - a) + len
        } else {
            a
        };
        *r = p..p;
    } else if s > b {
        *r = s - (b - a) + len..e - (b - a) + len;
    } else if e >= a {
        let st = if s < a { s } else { a + len };
        let en = if e > b { e - (b - a) + len } else { a };
        *r = if st <= en { st..en } else { a..a };
    }
}
pub(super) fn slide_window(
    a: usize,
    needle: &[u8],
    before: &[u8],
    after: &[u8],
    ins: bool,
) -> Range<usize> {
    let right = after
        .iter()
        .zip(needle.iter().cycle())
        .take_while(|(x, y)| x == y)
        .count();
    let left = before
        .iter()
        .rev()
        .zip(needle.iter().rev().cycle())
        .take_while(|(x, y)| x == y)
        .count();
    a - left..a + if ins { needle.len() } else { 0 } + right
}
pub(super) fn replaced(text: &str, before: &str) -> bool {
    let p = common_prefix(text, before);
    p + common_suffix(&text[p..], &before[p..]) < before.len()
}
fn text_hash(text: &str) -> u64 {
    fnv1a64(&[text.as_bytes()])
}
fn touching_span(list: &[Range<usize>], r: &Range<usize>) -> Range<usize> {
    let f = list.partition_point(|x| x.end < r.start);
    f..f + list[f..].iter().take_while(|x| x.start <= r.end).count()
}
fn normalize(list: &mut Vec<Range<usize>>) {
    list.sort_by_key(|x| (x.start, x.end));
    list.dedup_by(|y, x| {
        let m = y.start <= x.end;
        if m {
            x.end = x.end.max(y.end);
        }
        m
    });
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Attribution {
    pub turns: BTreeMap<u32, Vec<Range<usize>>>,
}

impl Attribution {
    pub fn intervals(&self) -> impl Iterator<Item = (u32, &Range<usize>)> {
        self.turns
            .iter()
            .flat_map(|(&t, l)| l.iter().map(move |r| (t, r)))
    }
    pub fn add(&mut self, turn: u32, r: Range<usize>) {
        let list = self.turns.entry(turn).or_default();
        let span = touching_span(list, &r);
        let m = list[span.clone()]
            .iter()
            .fold(r, |m, x| union(m, x.clone()));
        list.splice(span, [m]);
    }
    pub fn shift(&mut self, a: usize, b: usize, len: usize) {
        let d = signed(len) - signed(b - a);
        for list in self.turns.values_mut() {
            let f = list.partition_point(|x| x.end < a);
            let after = f + list[f..].partition_point(|x| x.start <= b);
            if d != 0 {
                list[after..].iter_mut().for_each(|x| shift_bytes(x, d));
            }
            if f < after {
                list[f..after].iter_mut().for_each(|x| shift(x, a, b, len));
                normalize(list);
            }
        }
    }
    pub fn turns_touching(&self, r: &Range<usize>) -> Vec<u32> {
        self.turns
            .iter()
            .filter(|(_, l)| !touching_span(l, r).is_empty())
            .map(|(&t, _)| t)
            .collect()
    }
    pub fn wrote_inside(&self, a: usize, b: usize) -> bool {
        self.turns.values().any(|l| {
            l.get(l.partition_point(|x| x.end <= a))
                .is_some_and(|x| x.start < b)
        })
    }
    pub fn subtract(&mut self, r: &Range<usize>, only: Option<u32>) -> Vec<u32> {
        let mut out = vec![];
        for (&t, list) in &mut self.turns {
            if only.is_some_and(|o| o != t) {
                continue;
            }
            let span = touching_span(list, r);
            if span.is_empty() {
                continue;
            }
            out.push(t);
            let mut pieces = Vec::with_capacity(2);
            if list[span.start].start < r.start {
                pieces.push(list[span.start].start..r.start);
            }
            if list[span.end - 1].end > r.end {
                pieces.push(r.end..list[span.end - 1].end);
            }
            let rejoin = pieces.len() == 2;
            list.splice(span, pieces);
            if rejoin {
                normalize(list);
            }
        }
        self.turns.retain(|_, l| !l.is_empty());
        out
    }
    pub fn extract(&mut self, r: &Range<usize>) -> Vec<(u32, Range<usize>)> {
        let out: Vec<_> = self
            .turns
            .iter()
            .flat_map(|(&t, l)| {
                l[touching_span(l, r)]
                    .iter()
                    .map(move |x| (t, x.start.max(r.start)..x.end.min(r.end)))
            })
            .collect();
        if !out.is_empty() {
            self.subtract(r, None);
        }
        out
    }
    pub fn take_touching(&mut self, r: &Range<usize>, turn: u32) -> Vec<Range<usize>> {
        let list = some_or!(self.turns.get_mut(&turn) => vec![]);
        let span = touching_span(list, r);
        let out = list.drain(span).collect();
        self.turns.retain(|_, l| !l.is_empty());
        out
    }
    pub fn retain_touching(&mut self, hunks: &[Hunk]) {
        for list in self.turns.values_mut() {
            list.retain(|x| {
                hunks
                    .get(hunks.partition_point(|h| h.cur_bytes.end < x.start))
                    .is_some_and(|h| h.cur_bytes.start <= x.end)
            });
        }
        self.turns.retain(|_, l| !l.is_empty());
    }
    pub fn retain_near(
        &mut self,
        r: &Range<usize>,
        only: Option<u32>,
        keep: impl Fn(&Range<usize>) -> bool,
    ) -> Option<Range<usize>> {
        let mut dropped: Option<Range<usize>> = None;
        for (&t, list) in &mut self.turns {
            if only.is_some_and(|o| o != t) {
                continue;
            }
            let span = touching_span(list, r);
            let (mut i, mut end) = (span.start, span.end);
            while i < end {
                if keep(&list[i]) {
                    i += 1;
                } else {
                    let x = list.remove(i);
                    end -= 1;
                    dropped = Some(dropped.map_or(x.clone(), |d| union(d, x)));
                }
            }
        }
        self.turns.retain(|_, l| !l.is_empty());
        dropped
    }
    pub fn remap(&mut self, mut f: impl FnMut(u32) -> u32) {
        for (t, list) in std::mem::take(&mut self.turns) {
            let t = f(t);
            list.into_iter().for_each(|r| self.add(t, r));
        }
    }
    pub fn reach(&self, x: usize) -> usize {
        self.turns.values().fold(x, |hi, l| {
            l.partition_point(|r| r.start <= x)
                .checked_sub(1)
                .map_or(hi, |i| hi.max(l[i].end))
        })
    }
    pub fn split_off_above(&mut self, x: usize) -> Vec<(u32, Vec<Range<usize>>)> {
        let mut out = vec![];
        for (&t, list) in &mut self.turns {
            let i = list.partition_point(|r| r.start <= x);
            if i < list.len() {
                out.push((t, list.split_off(i)));
            }
        }
        self.turns.retain(|_, l| !l.is_empty());
        out
    }
    pub fn append(&mut self, turn: u32, ivs: Vec<Range<usize>>) {
        self.turns.entry(turn).or_default().extend(ivs);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Segment {
    pub turn: u32,
    pub range: Range<usize>,
    pub before: String,
    pub replaced: bool,
}
#[derive(Clone, Copy)]
enum Pick {
    Turn(u32),
    At(usize),
}
#[derive(Default)]
struct Composed(
    Vec<Segment>,
    Option<(u32, Range<usize>)>,
    Option<(u32, Range<usize>)>,
); // dropped, too_big, vanished
fn seg_before(r: &Range<usize>, a: usize) -> bool {
    if r.is_empty() {
        r.start <= a
    } else {
        r.end <= a
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Segments {
    pub list: Vec<Segment>,
}

impl Segments {
    pub fn touching(&self, lo: usize, hi: usize) -> Range<usize> {
        let f = self.list.partition_point(|s| s.range.end < lo);
        f..f + self.list[f..]
            .iter()
            .take_while(|s| s.range.start <= hi)
            .count()
    }
    fn hit_by(&self, a: usize, b: usize) -> Vec<usize> {
        self.touching(a, b)
            .filter(|&i| !seg_before(&self.list[i].range, a) && self.list[i].range.start < b)
            .collect()
    }
    fn picked(&self, pick: Pick, a: usize, b: usize) -> Vec<usize> {
        match pick {
            Pick::Turn(t) => self
                .touching(a, b)
                .filter(|&i| self.list[i].turn == t)
                .collect(),
            Pick::At(i) => vec![i],
        }
    }
    fn hull(&self, pick: Pick, a: usize, b: usize) -> Range<usize> {
        self.picked(pick, a, b)
            .into_iter()
            .fold(a..b, |h, i| union(h, self.list[i].range.clone()))
    }
    fn shift(&mut self, a: usize, b: usize, len: usize) -> Vec<Segment> {
        let delta = signed(len) - signed(b - a);
        let (mut i, mut hit) = (self.list.partition_point(|s| s.range.end < a), vec![]);
        while i < self.list.len() {
            if seg_before(&self.list[i].range, a) {
                i += 1;
            } else if self.list[i].range.start >= b {
                break;
            } else {
                let mut s = self.list.remove(i);
                shift(&mut s.range, a, b, len);
                hit.push(s);
            }
        }
        if delta != 0 {
            self.list[i..]
                .iter_mut()
                .for_each(|s| shift_bytes(&mut s.range, delta));
        }
        hit
    }
    fn compose(
        &mut self,
        pick: Pick,
        (a, b): (usize, usize),
        text: &str,
        ctx: &str,
        ctx_start: usize,
    ) -> Composed {
        let picked = self.picked(pick, a, b);
        let turn = match pick {
            Pick::Turn(t) => t,
            Pick::At(i) => self.list[i].turn,
        };
        let hull = self.hull(pick, a, b);
        let at = |x: usize| x - ctx_start;
        let (mut before, mut pos) = (String::with_capacity(hull.len()), hull.start);
        for &i in &picked {
            let s = &self.list[i];
            before.push_str(&ctx[at(pos)..at(s.range.start)]);
            before.push_str(&s.before);
            pos = s.range.end;
        }
        before.push_str(&ctx[at(pos)..at(hull.end)]);
        let after = [&ctx[at(hull.start)..at(a)], text, &ctx[at(b)..at(hull.end)]].concat();
        for i in picked.into_iter().rev() {
            self.list.remove(i);
        }
        let mut out = Composed(self.shift(a, b, text.len()), None, None);
        let start = hull.start;
        if before.len() + after.len() > MAX_SEGMENT_BYTES {
            out.1 = Some((turn, start..start + after.len()));
            return out;
        }
        let p = common_prefix(&after, &before);
        let q = common_suffix(&after[p..], &before[p..]);
        let (cur, old_s) = (&after[p..after.len() - q], &before[p..before.len() - q]);
        if cur.is_empty() && old_s.is_empty() {
            out.2 = Some((turn, start..start + after.len()));
            return out;
        }
        let (mut range, replaced, mut old) = (
            start + p..start + after.len() - q,
            !old_s.is_empty(),
            old_s.to_owned(),
        );
        if cur.is_empty() || old.is_empty() {
            let lo = self
                .list
                .partition_point(|s| s.range.start <= range.start)
                .checked_sub(1)
                .map_or(0, |j| self.list[j].range.end.min(range.start));
            let hi = self
                .list
                .get(self.list.partition_point(|s| s.range.start < range.end))
                .map_or(usize::MAX, |s| s.range.start);
            let raw = ctx_start.max(range.start.saturating_sub(MAX_SLIDE)).max(lo);
            let from = if raw < hull.start {
                ctx_start + ctx.ceil_char_boundary(at(raw))
            } else {
                start + after.ceil_char_boundary(raw - start)
            };
            let lpre = if from < hull.start {
                &ctx[at(from)..at(hull.start)]
            } else {
                ""
            };
            let lctx = [lpre, &after[from.max(start) - start..p]].concat();
            let mut rctx = [&after[after.len() - q..], &ctx[at(hull.end)..]].concat();
            let lim = hi.saturating_sub(range.end).min(MAX_SLIDE).min(rctx.len());
            rctx.truncate(rctx.floor_char_boundary(lim));
            let needle = if cur.is_empty() {
                old.as_bytes()
            } else {
                cur.as_bytes()
            };
            let win = slide_window(
                range.start,
                needle,
                lctx.as_bytes(),
                rctx.as_bytes(),
                !cur.is_empty(),
            );
            let left = lctx.len() - lctx.ceil_char_boundary(lctx.len() - (range.start - win.start));
            let right = rctx.floor_char_boundary(win.end - range.end);
            old = [&lctx[lctx.len() - left..], old.as_str(), &rctx[..right]].concat();
            range = range.start - left..range.end + right;
        }
        let inside: Vec<usize> = self
            .touching(range.start, range.end)
            .filter(|&i| seg_overlaps(&range, &self.list[i].range))
            .collect();
        for i in inside.into_iter().rev() {
            out.0.push(self.list.remove(i));
        }
        self.insert(Segment {
            turn,
            range,
            before: old,
            replaced,
        });
        out
    }
    pub fn insert(&mut self, seg: Segment) {
        let i = self
            .list
            .partition_point(|s| (s.range.start, s.range.end) <= (seg.range.start, seg.range.end));
        self.list.insert(i, seg);
    }
    pub fn is_free(&self, r: &Range<usize>) -> bool {
        self.touching(r.start, r.end)
            .all(|i| !seg_overlaps(r, &self.list[i].range))
    }
    fn take_within(
        &mut self,
        lo: usize,
        hi: usize,
        core: &Range<usize>,
    ) -> (Vec<Segment>, Vec<Segment>) {
        let span = self.touching(lo, hi);
        let (mut within, mut crossing, mut kept) = (vec![], vec![], vec![]);
        for s in self.list.drain(span.clone()) {
            if lo <= s.range.start && s.range.end <= hi {
                within.push(s);
            } else if s.range.start < core.end.max(core.start + 1) && core.start < s.range.end {
                crossing.push(s);
            } else {
                kept.push(s);
            }
        }
        self.list.splice(span.start..span.start, kept);
        (within, crossing)
    }
    pub fn reach(&self, x: usize) -> usize {
        self.list
            .partition_point(|s| s.range.start <= x)
            .checked_sub(1)
            .map_or(x, |i| x.max(self.list[i].range.end))
    }
    pub fn split_off_above(&mut self, x: usize) -> Vec<Segment> {
        let keep = self.list.partition_point(|s| s.range.start <= x) + 1;
        if keep < self.list.len() {
            self.list.split_off(keep)
        } else {
            vec![]
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Parked {
    pub segments: Vec<(Segment, isize, isize, u64)>,
    pub unknown: Vec<(u32, isize, isize)>,
    pub attribution: Vec<(u32, isize, isize)>,
    pub lo: isize,
    pub hi: isize,
    pub shared: (bool, bool),
}
impl Parked {
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty() && self.unknown.is_empty() && self.attribution.is_empty()
    }
    pub fn end(&self, anchor: &Range<usize>) -> usize {
        self.segments
            .iter()
            .map(|s| s.2)
            .chain(self.unknown.iter().chain(&self.attribution).map(|u| u.2))
            .fold(anchor.end, |hi, e| {
                hi.max(anchor.start.saturating_add_signed(e))
            })
    }
    pub fn remap(&mut self, f: &mut impl FnMut(u32) -> u32) {
        self.segments
            .iter_mut()
            .for_each(|s| s.0.turn = f(s.0.turn));
        self.unknown
            .iter_mut()
            .chain(&mut self.attribution)
            .for_each(|u| u.0 = f(u.0));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClusterKind {
    Explained,
    Partial,
    Undecidable,
}
pub(super) struct Cluster {
    pub hunks: Vec<usize>,
    segments: Vec<usize>,
    hull: Range<usize>,
    kind: ClusterKind,
    pub keepable: bool,
}

impl FileReview {
    pub fn accept_turn(&mut self, turn: u32, current: &str) -> usize {
        let mixed = self.mixed_hunks_of_turn(turn);
        ret_if!(self.check(current, 0..self.hunks.len()).is_err() => mixed);
        let mut picked: Vec<usize> = self
            .clusters(turn, current)
            .into_iter()
            .filter(|c| c.keepable)
            .flat_map(|c| c.hunks)
            .collect();
        picked.sort_unstable();
        let own = self.hunks.iter().filter(|h| h.turns == [turn]).count();
        self.accept_indices(&picked, current);
        mixed + own - picked.len()
    }

    pub fn reject_turn(&mut self, turn: u32, current: &str) -> Vec<TextEdit> {
        ret_if!(self.check(current, 0..self.hunks.len()).is_err() => vec![]);
        let (mut whole, mut parts) = (vec![], vec![]);
        for c in self.clusters(turn, current) {
            match c.kind {
                ClusterKind::Explained => whole.extend(c.hunks),
                ClusterKind::Partial => {
                    for i in c.segments {
                        let Some(seg) = self.segments.list.get(i) else {
                            continue;
                        };
                        let k = c
                            .hunks
                            .iter()
                            .copied()
                            .find(|&k| touch(&seg.range, &self.hunks[k].cur_bytes))
                            .unwrap_or(c.hunks[0]);
                        parts.push((seg.clone(), k, c.hull.clone()));
                    }
                }
                ClusterKind::Undecidable => {}
            }
        }
        ret_if!(whole.is_empty() && parts.is_empty() => vec![]);
        self.bump();
        self.records.begin_decision();
        let (mut edits, mut recs, mut evs, mut taken) = (vec![], vec![], vec![], vec![]);
        for (seg, k, hull) in parts.into_iter().rev() {
            self.segments
                .list
                .retain(|s| !(s.turn == seg.turn && s.range == seg.range));
            let attr = if taken.contains(&hull) {
                vec![]
            } else {
                let a = self.attribution.take_touching(&hull, turn);
                self.refresh_turns_near(&a.iter().fold(hull.clone(), |h, r| union(h, r.clone())));
                taken.push(hull);
                a
            };
            let Some(text) = current.get(seg.range.clone()) else {
                continue;
            };
            let Some(edit) = trimmed_edit(seg.range.start, text, &seg.before) else {
                continue;
            };
            let (h, m) = (&self.hunks[k], &self.meta[k]);
            let reopen = Reopen(
                pair_hash(&h.old_text, &m.new_text),
                m.occurrence,
                h.user_touched,
            );
            let prop = current[edit.range.clone()].to_owned();
            let line = if edit.range.start >= h.cur_bytes.start {
                h.cur_lines.start
                    + current
                        .get(h.cur_bytes.start..edit.range.start)
                        .map_or(0, newlines)
            } else {
                h.cur_lines.start.saturating_sub(
                    current
                        .get(edit.range.start..h.cur_bytes.start)
                        .map_or(0, newlines),
                )
            };
            evs.push(ReviewEvent::Rejected {
                lines: line_span(line, &prop),
                proposed: prop.clone(),
                kept: edit.text.clone(),
            });
            let rec = self
                .records
                .push_reject(edit.range.clone(), prop, edit.text.clone(), reopen);
            let rel = |x: usize| signed(x) - signed(edit.range.start);
            let p = Parked {
                segments: vec![(
                    seg.clone(),
                    rel(seg.range.start),
                    rel(seg.range.end),
                    text_hash(text),
                )],
                attribution: attr
                    .into_iter()
                    .map(|r| (turn, rel(r.start), rel(r.end)))
                    .collect(),
                lo: rel(seg.range.start),
                hi: signed(seg.range.end) - signed(edit.range.end),
                ..Default::default()
            };
            self.parked_segments.insert(rec, p);
            edits.push(edit);
            recs.push(rec);
        }
        whole.sort_unstable();
        for &k in whole.iter().rev() {
            let (e, r, ev) = self.reject_at(k);
            if let Some(r) = r {
                edits.push(e);
                recs.push(r);
            }
            evs.extend(ev);
        }
        edits.sort_by_key(|e| std::cmp::Reverse((e.range.start, e.range.end)));
        evs.sort_by_key(|e| match e {
            ReviewEvent::Rejected { lines, .. } => lines.start,
            _ => 0,
        });
        self.events.extend(evs);
        if !recs.is_empty() {
            self.journal.push(Entry::Reject(recs));
        }
        edits
    }

    pub(super) fn clusters(&self, turn: u32, current: &str) -> Vec<Cluster> {
        let (mut out, mut seen, mut seen_seg) = (
            vec![],
            vec![false; self.hunks.len()],
            vec![false; self.segments.list.len()],
        );
        for k in 0..self.hunks.len() {
            if seen[k] || self.hunks[k].turns != [turn] {
                continue;
            }
            seen[k] = true;
            let (mut hull, mut hunks, mut segs, mut blocked) =
                (self.hunks[k].cur_bytes.clone(), vec![k], vec![], false);
            loop {
                let (mut grew, (lo, hi)) = (false, lines_around(current, &hull));
                for i in self.segments.touching(lo, hi) {
                    let Some(seg) = self
                        .segments
                        .list
                        .get(i)
                        .filter(|s| s.turn == turn && !seen_seg[i])
                    else {
                        continue;
                    };
                    let r = &seg.range;
                    if !touch(r, &hull)
                        && (self.other_hunk(r, &hunks, None)
                            || self.other_hunk(&lines_of(current, r), &hunks, Some(turn)))
                    {
                        continue;
                    }
                    (seen_seg[i], grew) = (true, true);
                    segs.push(i);
                    hull = union(hull, r.clone());
                }
                let mut j = self
                    .hunks
                    .partition_point(|h| h.cur_bytes.end <= hull.start);
                while j < self.hunks.len() && self.hunks[j].cur_bytes.start < hull.end {
                    if !hunks.contains(&j) {
                        if self.hunks[j].turns == [turn] {
                            hull = union(hull, self.hunks[j].cur_bytes.clone());
                            hunks.push(j);
                            (seen[j], grew) = (true, true);
                        } else {
                            blocked = true;
                        }
                    }
                    j += 1;
                }
                if !grew {
                    break;
                }
            }
            hunks.sort_unstable();
            segs.sort_unstable();
            let (kind, keepable) =
                if blocked || segs.is_empty() || self.unknown.turns_touching(&hull).contains(&turn)
                {
                    (ClusterKind::Undecidable, false)
                } else {
                    self.classify_cluster(&segs, &hunks, &hull, current)
                        .unwrap_or((ClusterKind::Undecidable, false))
                };
            out.push(Cluster {
                hunks,
                segments: segs,
                hull,
                kind,
                keepable,
            });
        }
        out
    }

    fn other_hunk(&self, r: &Range<usize>, members: &[usize], line_turn: Option<u32>) -> bool {
        let f = self.hunks.partition_point(|h| h.cur_bytes.end < r.start);
        (f..self.hunks.len())
            .take_while(|&j| self.hunks[j].cur_bytes.start <= r.end)
            .filter(|j| !members.contains(j))
            .any(|j| match line_turn {
                None => true,
                Some(t) => {
                    let h = &self.hunks[j];
                    h.cur_bytes.is_empty()
                        || h.turns.contains(&t)
                        || (h.cur_bytes.start < r.end && r.start < h.cur_bytes.end)
                }
            })
    }

    fn classify_cluster(
        &self,
        segs: &[usize],
        hunks: &[usize],
        hull: &Range<usize>,
        cur: &str,
    ) -> Option<(ClusterKind, bool)> {
        let base = splice_hull(
            hull,
            cur,
            hunks
                .iter()
                .map(|&k| (&self.hunks[k].cur_bytes, self.hunks[k].old_text.as_str())),
        )?;
        let without = splice_hull(
            hull,
            cur,
            segs.iter().map(|&i| {
                (
                    &self.segments.list[i].range,
                    self.segments.list[i].before.as_str(),
                )
            }),
        )?;
        ret_if!(without == base => Some((ClusterKind::Explained, true)));
        let (mut pieces, mut pos) = (vec![String::new()], hull.start);
        for &i in segs {
            let s = self.segments.list.get(i)?;
            let text = cur.get(s.range.clone())?;
            let p = common_prefix(text, &s.before);
            let q = common_suffix(&text[p..], &s.before[p..]);
            pieces
                .last_mut()?
                .push_str(cur.get(pos..s.range.start + p)?);
            if p + q < s.before.len() {
                pieces.push(String::new());
            }
            pos = s.range.end - q;
        }
        pieces.last_mut()?.push_str(cur.get(pos..hull.end)?);
        Some((ClusterKind::Partial, wildcard_match(&base, &pieces)))
    }

    pub(super) fn edit_segments(
        &mut self,
        (a, b): (usize, usize),
        text: &str,
        origin: Origin,
        claim: Option<&Claim>,
        class: EditClass,
    ) -> (Option<(u32, Range<usize>)>, bool) {
        let agent_step = claim.is_some_and(|c| c.kind == Kind::Agent);
        ret_if!(self.segments.list.is_empty() && !matches!(origin, Origin::Agent { .. }) && !agent_step => (None, false));
        let pick = match (origin, claim) {
            (Origin::Agent { .. }, _) => Some(Pick::Turn(self.attr_turn)),
            (Origin::History | Origin::Review, Some(c)) if c.kind == Kind::Agent => match c.turn {
                Some(t)
                    if c.step != Step::Undo
                        || self
                            .segments
                            .touching(a, b)
                            .any(|i| self.segments.list[i].turn == t) =>
                {
                    Some(Pick::Turn(t))
                }
                None if c.record.is_none() => {
                    let mut ts = self
                        .segments
                        .touching(a, b)
                        .map(|i| self.segments.list[i].turn);
                    ts.next().filter(|&f| ts.all(|t| t == f)).map(Pick::Turn)
                }
                _ => None,
            },
            (Origin::User | Origin::History, None) if matches!(class, EditClass::Inside(_)) => {
                match self.segments.hit_by(a, b)[..] {
                    [i] => Some(Pick::At(i)),
                    _ => None,
                }
            }
            _ => None,
        };
        let composed = match pick.and_then(|p| {
            self.text_around(&self.segments.hull(p, a, b))
                .map(|c| (p, c))
        }) {
            Some((p, (ctx, start))) => self.segments.compose(p, (a, b), text, &ctx, start),
            None => Composed(self.segments.shift(a, b, text.len()), None, None),
        };
        let dropped = !composed.0.is_empty() || composed.1.is_some();
        for s in composed.0.into_iter().filter(|s| s.replaced) {
            self.unknown.add(s.turn, s.range);
        }
        if let Some((turn, r)) = composed.1 {
            self.unknown.add(turn, r);
        }
        (
            composed
                .2
                .filter(|_| matches!(origin, Origin::Agent { .. })),
            dropped,
        )
    }

    fn text_around(&self, r: &Range<usize>) -> Option<(String, usize)> {
        let mut lo = r.start.saturating_sub(MAX_SLIDE);
        while lo > 0 && !self.is_char_boundary(lo) {
            lo -= 1;
        }
        let mut hi = r.end.saturating_add(MAX_SLIDE).min(self.current_len);
        while hi < self.current_len && !self.is_char_boundary(hi) {
            hi += 1;
        }
        self.current_text(&(lo..hi)).map(|t| (t, lo))
    }

    pub(super) fn park_around(
        &mut self,
        k: usize,
        anchor: &Range<usize>,
        current: Option<&str>,
    ) -> Parked {
        let lo = k.checked_sub(1).map_or(0, |p| self.hunks[p].cur_bytes.end);
        let hi = self
            .hunks
            .get(k + 1)
            .map_or(self.current_len, |n| n.cur_bytes.start);
        let (within, crossing) =
            self.segments
                .take_within(lo, hi, &self.hunks[k].cur_bytes.clone());
        for s in crossing.into_iter().filter(|s| s.replaced) {
            self.unknown.add(s.turn, s.range);
        }
        let rel = |x: usize| signed(x) - signed(anchor.start);
        let segments = within
            .into_iter()
            .map(|s| {
                let hash = match current {
                    Some(c) => c.get(s.range.clone()).map_or(0, text_hash),
                    None => self.current_text(&s.range).map_or(0, |t| text_hash(&t)),
                };
                let (st, en) = (rel(s.range.start), rel(s.range.end));
                (s, st, en, hash)
            })
            .collect();
        let shared = (k > 0, k + 1 < self.hunks.len());
        let unknown = unknown_extent(lo, hi, shared)
            .map(|r| self.unknown.extract(&r))
            .unwrap_or_default()
            .into_iter()
            .map(|(t, r)| (t, rel(r.start), rel(r.end)))
            .collect();
        Parked {
            segments,
            unknown,
            lo: rel(lo),
            hi: signed(hi) - signed(anchor.end),
            shared,
            ..Default::default()
        }
    }

    pub(super) fn put_back(&mut self, parked: &Parked, anchor: &Range<usize>) {
        let abs = |s: isize, e: isize| {
            let s = usize::try_from(signed(anchor.start) + s).ok()?;
            let e = usize::try_from(signed(anchor.start) + e).ok()?;
            (s <= e && e <= self.current_len).then_some(s..e)
        };
        for (seg, s, e, hash) in &parked.segments {
            let Some(range) = abs(*s, *e) else { continue };
            let dup = self.segments.touching(range.start, range.end).any(|i| {
                let x = &self.segments.list[i];
                x.turn == seg.turn && x.range == range && x.before == seg.before
            });
            if dup {
                continue;
            }
            if self
                .current_text(&range)
                .is_some_and(|t| text_hash(&t) == *hash)
                && self.segments.is_free(&range)
            {
                self.segments.insert(Segment {
                    range,
                    ..seg.clone()
                });
            } else if seg.replaced {
                self.unknown.add(seg.turn, range);
            }
        }
        for &(t, s, e) in &parked.unknown {
            if let Some(r) = abs(s, e) {
                self.unknown.add(t, r);
            }
        }
        let mut touched: Option<Range<usize>> = None;
        for &(t, s, e) in &parked.attribution {
            if let Some(r) = abs(s, e) {
                touched = Some(touched.map_or(r.clone(), |x| union(x, r.clone())));
                self.attribution.add(t, r);
            }
        }
        if let Some(r) = touched {
            self.refresh_turns_near(&r);
        }
    }

    pub(super) fn drop_parked_extent(&mut self, id: u64, anchor: &Range<usize>) {
        let p = some_or!(self.parked_segments.get(&id));
        let at = |base: usize, x: isize| usize::try_from(signed(base) + x).unwrap_or(0);
        let (lo, hi) = (
            at(anchor.start, p.lo),
            at(anchor.end, p.hi).min(self.current_len),
        );
        ret_if!(lo > hi);
        let (_, crossing) = self.segments.take_within(lo, hi, anchor);
        for s in crossing.into_iter().filter(|s| s.replaced) {
            self.unknown.add(s.turn, s.range);
        }
        if let Some(r) = unknown_extent(lo, hi, p.shared) {
            self.unknown.extract(&r);
        }
        if !p.attribution.is_empty() {
            let turns: Vec<u32> = p.attribution.iter().map(|a| a.0).collect();
            let mut gone = lo..hi;
            for t in turns {
                for r in self.attribution.take_touching(&(lo..hi), t) {
                    gone = union(gone, r);
                }
            }
            self.refresh_turns_near(&gone);
        }
    }
}

fn splice_hull<'a>(
    hull: &Range<usize>,
    cur: &str,
    items: impl Iterator<Item = (&'a Range<usize>, &'a str)>,
) -> Option<String> {
    let (mut out, mut pos) = (String::new(), hull.start);
    for (r, repl) in items {
        out.push_str(cur.get(pos..r.start)?);
        out.push_str(repl);
        pos = r.end;
    }
    out.push_str(cur.get(pos..hull.end)?);
    Some(out)
}
fn unknown_extent(lo: usize, hi: usize, shared: (bool, bool)) -> Option<Range<usize>> {
    let (lo, hi) = (
        lo + usize::from(shared.0),
        if shared.1 { hi.checked_sub(1)? } else { hi },
    );
    (lo <= hi).then_some(lo..hi)
}
fn wildcard_match(text: &str, pieces: &[String]) -> bool {
    let (first, rest) = some_or!(pieces.split_first() => text.is_empty());
    let rest_text = some_or!(text.strip_prefix(first.as_str()) => false);
    let (last, middle) = some_or!(rest.split_last() => rest_text.is_empty());
    let mut inner = some_or!(rest_text.strip_suffix(last.as_str()) => false);
    for p in middle {
        let at = some_or!(inner.find(p.as_str()) => false);
        inner = &inner[at + p.len()..];
    }
    true
}
fn lines_around(text: &str, r: &Range<usize>) -> (usize, usize) {
    let b = text.as_bytes();
    (
        line_start_of(b, r.start.min(b.len()).saturating_sub(1)),
        line_end_of(b, r.end.min(b.len())),
    )
}
fn lines_of(text: &str, r: &Range<usize>) -> Range<usize> {
    let (b, s, e) = (
        text.as_bytes(),
        r.start.min(text.len()),
        r.end.min(text.len()),
    );
    line_start_of(b, s)..if e > s && b[e - 1] == b'\n' {
        e
    } else {
        line_end_of(b, e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribution_segments_and_helpers() {
        for (mut r, a, b, l, e) in [
            (2..4, 6, 8, 5, 2..4),
            (10..12, 6, 8, 5, 13..15),
            (2..6, 6, 6, 3, 2..6),
            (6..9, 6, 6, 3, 9..12),
            (2..9, 6, 6, 3, 2..12),
            (2..7, 6, 9, 1, 2..6),
            (7..12, 6, 9, 1, 7..10),
            (7..8, 6, 9, 4, 6..6),
            (9..9, 6, 9, 2, 8..8),
        ] {
            shift(&mut r, a, b, l);
            assert_eq!(r, e);
        }
        assert_eq!(slide_window(3, b"\nX", b"foo", b"\nbar", true), 3..6);
        assert_eq!(slide_window(2, b"b\n", b"a\n", b"b\nc", true), 1..6);
        assert_eq!(slide_window(3, b"\nbar", b"foo", b"\nnext", false), 3..4);
        let at = |a: &Attribution| {
            a.intervals()
                .map(|(t, r)| (t, r.clone()))
                .collect::<Vec<_>>()
        };
        let mut a = Attribution::default();
        for (t, r) in [
            (2, 10..12),
            (1, 0..3),
            (2, 14..14),
            (2, 12..13),
            (2, 13..14),
        ] {
            a.add(t, r);
        }
        assert!(at(&a) == [(1, 0..3), (2, 10..14)] && a.turns_touching(&(0..20)) == [1, 2]);
        let mut b = Attribution::default();
        for (t, r) in [(1, 0..10), (2, 4..5), (1, 20..20)] {
            b.add(t, r);
        }
        assert_eq!(
            (
                b.subtract(&(3..6), Some(1)),
                b.subtract(&(18..30), None),
                b.subtract(&(4..5), None)
            ),
            (vec![1], vec![1], vec![2])
        );
        b.shift(3, 6, 0);
        assert_eq!(b.extract(&(2..4)), [(1, 2..4)]);
        b.remap(|_| 7);
        assert_eq!(at(&b), [(7, 0..2), (7, 4..7)]);
        let mut s = Segments::default();
        s.compose(Pick::Turn(1), (2, 4), "XYZ", "abcdef", 0);
        s.compose(Pick::Turn(1), (3, 6), "", "abXYZef", 0);
        assert!(
            s.compose(Pick::Turn(2), (3, 3), "!", "abXf", 0)
                .0
                .is_empty()
        );
        assert_eq!(s.compose(Pick::Turn(2), (2, 3), "Q", "abX!f", 0).0.len(), 1);
        s.compose(Pick::Turn(2), (2, 4), "X", "abQ!f", 0);
        assert!(s.list.is_empty());
        s.compose(Pick::Turn(1), (3, 7), "", "one\nfoo\ntwo\n", 0);
        s.compose(Pick::Turn(2), (4, 4), "two\n", "one\ntwo\n", 0);
        let got: Vec<_> = s
            .list
            .iter()
            .map(|x| (x.turn, x.range.clone(), x.before.as_str()))
            .collect();
        assert_eq!(got, [(1, 3..4, "\nfoo\n"), (2, 4..12, "two\n")]);
        let t = "ab\ncd\nef";
        assert_eq!(
            (
                lines_around(t, &(3..3)),
                lines_of(t, &(4..5)),
                lines_of(t, &(4..6))
            ),
            ((0, 6), 3..6, 3..6)
        );
        for (txt, p, ok) in [
            ("abc", &["abc"][..], true),
            ("a-x-b", &["a-", "-b"][..], true),
            ("ab", &["ab", "b"][..], false),
            ("a1m2b", &["a", "m", "b"][..], true),
        ] {
            assert_eq!(
                wildcard_match(txt, &p.iter().map(|x| (*x).into()).collect::<Vec<_>>()),
                ok
            );
        }
    }
}
