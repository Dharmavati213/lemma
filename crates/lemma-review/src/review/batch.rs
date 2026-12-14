//! O((edits + hunks) log) batching for `on_edits` and `unaccept_batch`.

use super::journal::Accepted;
use super::turns::{MAX_SLIDE, Segment};
use super::{FileReview, Meta, model};
use crate::text::{offset, shift_bytes, shift_lines};
use crate::{Hunk, HunkId};
use lemma_core::{Origin, TextEdit};
use std::collections::{HashMap, hash_map::Entry};
use std::ops::Range;

const MARGIN: usize = MAX_SLIDE + 8;

#[derive(Clone, Debug)]
pub(super) struct Batch {
    ids: HashMap<HunkId, usize>,
    growth: Vec<isize>,
    clean: usize,
    lines: i64,
}

impl Batch {
    fn new(hunks: &[Hunk]) -> Self {
        let (mut ids, mut growth) = (
            HashMap::with_capacity(hunks.len()),
            Vec::with_capacity(hunks.len() + 1),
        );
        growth.push(0);
        for h in hunks {
            *ids.entry(h.id).or_insert(0) += 1;
            growth.push(growth[growth.len() - 1] + model::growth(h));
        }
        Self {
            ids,
            growth,
            clean: hunks.len(),
            lines: 0,
        }
    }
    pub fn has(&self, id: HunkId) -> bool {
        self.ids.contains_key(&id)
    }
    pub fn growth_before(&self, hunks: &[Hunk], i: usize) -> isize {
        let c = self.clean.min(i);
        self.growth[c] + hunks[c..i].iter().map(model::growth).sum::<isize>()
    }
    pub fn merged(&mut self, i: usize, old: &[Hunk], id: HunkId, lines: i64) {
        for h in old {
            if let Entry::Occupied(mut n) = self.ids.entry(h.id) {
                *n.get_mut() -= 1;
                if *n.get() == 0 {
                    n.remove();
                }
            }
        }
        *self.ids.entry(id).or_insert(0) += 1;
        self.clean = self.clean.min(i);
        self.lines += lines;
    }
}

#[derive(Clone, Copy, Default)]
struct Shift(isize, i64, isize, i64); // b, l, bb, bl
type Ivs = (usize, Vec<(u32, Vec<Range<usize>>)>);
#[derive(Default)]
struct Aside {
    hunks: Vec<(Shift, Vec<Hunk>, Vec<Meta>)>,
    segs: Vec<(Shift, Vec<Segment>)>,
    attr: [Vec<(Shift, Ivs)>; 2],
}

impl FileReview {
    pub fn on_edits(&mut self, edits: &[TextEdit], origin: Origin) {
        let batched = matches!(origin, Origin::Agent { .. } | Origin::Reload)
            && edits.len() > 1
            && edits.windows(2).all(|w| w[1].range.end <= w[0].range.start);
        if !batched {
            for e in edits {
                self.on_edit(e, origin);
            }
            return;
        }
        self.batch = Some(Batch::new(&self.hunks));
        let mut journal = std::mem::take(&mut self.journal);
        let (mut aside, mut mv, mut applied) = (
            Aside::default(),
            Shift::default(),
            Vec::with_capacity(edits.len()),
        );
        for e in edits {
            self.make_room(&mut aside, mv, e.range.end);
            let g = self.generation;
            self.on_edit(e, origin);
            if self.generation != g {
                applied.push((e.range.start, e.range.end, e.text.len()));
                mv.0 += e.delta();
                mv.1 += self
                    .batch
                    .as_mut()
                    .map_or(0, |b| std::mem::take(&mut b.lines));
            }
        }
        self.bring_back(&mut aside, mv, usize::MAX);
        self.batch = None;
        journal.track_all(&applied);
        self.journal = journal;
        if self.checks()
            && let Err(err) = self.check_records()
        {
            panic!("{err} after {} edits ({origin:?})", edits.len());
        }
    }

    pub(super) fn unaccept_batch(&mut self, regions: Vec<Accepted>, current: &str) -> bool {
        self.batch = Some(Batch::new(&self.hunks));
        let (mut aside, mut mv, mut any) = (Aside::default(), Shift::default(), false);
        for reg in regions {
            self.make_room(&mut aside, mv, reg.parked.end(&reg.cur));
            if let Some((b, l)) = self.unaccept_region(reg, current) {
                (mv.2, mv.3, any) = (mv.2 + b, mv.3 + l, true);
            }
        }
        self.bring_back(&mut aside, mv, usize::MAX);
        self.batch = None;
        self.unaccepted(any)
    }

    fn make_room(&mut self, aside: &mut Aside, now: Shift, b: usize) {
        let near = self.reach(aside, now, b);
        let reach = self.reach(aside, now, near.saturating_add(MARGIN));
        let keep = self.hunks.partition_point(|h| h.cur_bytes.start <= reach) + 1;
        if keep < self.hunks.len() {
            if let Some(batch) = &mut self.batch {
                batch.clean = batch.clean.min(keep);
            }
            aside
                .hunks
                .push((now, self.hunks.split_off(keep), self.meta.split_off(keep)));
        }
        let segs = self.segments.split_off_above(reach);
        if !segs.is_empty() {
            aside.segs.push((now, segs));
        }
        let [a0, a1] = &mut aside.attr;
        for (list, stack) in [(&mut self.attribution, a0), (&mut self.unknown, a1)] {
            let lists = list.split_off_above(reach);
            if let Some(low) = lists
                .iter()
                .filter_map(|(_, l)| l.first())
                .map(|r| r.start)
                .min()
            {
                stack.push((now, (low, lists)));
            }
        }
    }

    fn reach(&mut self, aside: &mut Aside, now: Shift, mut hi: usize) -> usize {
        loop {
            self.bring_back(aside, now, hi);
            let i = self.hunks.partition_point(|h| h.cur_bytes.start <= hi);
            let next = i
                .checked_sub(1)
                .map_or(hi, |k| hi.max(self.hunks[k].cur_bytes.end))
                .max(self.segments.reach(hi))
                .max(self.attribution.reach(hi))
                .max(self.unknown.reach(hi));
            ret_if!(next == hi => hi);
            hi = next;
        }
    }

    fn bring_back(&mut self, aside: &mut Aside, now: Shift, x: usize) {
        while self.hunks.last().is_none_or(|h| h.cur_bytes.start <= x)
            && let Some((at, mut hunks, meta)) = aside.hunks.pop()
        {
            let (db, dl, dbb, dbl) = (now.0 - at.0, now.1 - at.1, now.2 - at.2, now.3 - at.3);
            for h in &mut hunks {
                shift_bytes(&mut h.cur_bytes, db);
                shift_lines(&mut h.cur_lines, dl);
                shift_bytes(&mut h.base_bytes, dbb);
                shift_lines(&mut h.base_lines, dbl);
            }
            self.hunks.extend(hunks);
            self.meta.extend(meta);
        }
        while self.segments.list.last().is_none_or(|s| s.range.start <= x)
            && let Some((at, mut segs)) = aside.segs.pop()
        {
            for s in &mut segs {
                shift_bytes(&mut s.range, now.0 - at.0);
            }
            self.segments.list.extend(segs);
        }
        let [a0, a1] = &mut aside.attr;
        for (list, stack) in [(&mut self.attribution, a0), (&mut self.unknown, a1)] {
            while let Some((at, (_, items))) = stack.pop_if(|c| offset(c.1.0, now.0 - c.0.0) <= x) {
                for (turn, mut ivs) in items {
                    for r in &mut ivs {
                        shift_bytes(r, now.0 - at.0);
                    }
                    list.append(turn, ivs);
                }
            }
        }
    }
}
