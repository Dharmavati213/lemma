//! [`FileReview`]: baseline, hunks, edit classification, accept/reject/undo and persistence.

mod batch;
mod check;
mod gap_text;
mod ids;
mod journal;
mod model;
mod records;
#[cfg(test)]
mod tests;
mod turns;
mod user;

use crate::diff::{LineDiff, LineHunk, WORD_TIMEOUT};
use crate::edits::minimal_edits;
use crate::text::{line_span, newlines, offset, shift_bytes, shift_lines, signed, trimmed_edit};
use crate::{
    EditClass, Hunk, HunkDelta, HunkId, PersistedHunk, PersistedReview, ReviewError, ReviewEvent,
    TurnEdit, TurnRange, UndoAction,
};
use gap_text::GapText;
use journal::{Accepted, Entry, Journal};
use lemma_core::{Origin, TextEdit, fnv1a64};
use records::{Kind, Placement, Records, Step, covers_hinted};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use turns::{Attribution, Parked, Segment, Segments};
use user::UserEdits;

#[derive(Clone, Debug, Default)]
struct Meta {
    new_text: String,
    occurrence: u64,
    pair: Option<u64>,
    edit_reported: Option<u64>,
    undo_reported: Option<u64>,
    reopen: Option<Reopen>,
    exact_words: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reopen(u64, u64, bool); // pair, occurrence, user_touched

fn pair_hash(old: &str, new: &str) -> u64 {
    fnv1a64(&[old.as_bytes(), new.as_bytes()])
}
fn hunk_id(old: &str, new: &str, occ: u64) -> HunkId {
    HunkId(fnv1a64(&[
        old.as_bytes(),
        new.as_bytes(),
        &occ.to_le_bytes(),
    ]))
}
fn mk_hunk(
    id: HunkId,
    (base_lines, cur_lines): (Range<u32>, Range<u32>),
    (base_bytes, cur_bytes): (Range<usize>, Range<usize>),
    old_text: String,
    user_touched: bool,
) -> Hunk {
    Hunk {
        id,
        base_lines,
        cur_lines,
        cur_bytes,
        base_bytes,
        old_text,
        words: vec![],
        user_touched,
        turns: vec![],
    }
}

#[derive(Clone, Debug, Default)]
pub struct FileReview {
    baseline: GapText,
    hunks: Vec<Hunk>,
    meta: Vec<Meta>,
    events: Vec<ReviewEvent>,
    journal: Journal,
    records: Records,
    steps: Steps,
    published: Vec<HunkId>,
    free_hints: HashMap<u64, u64>,
    current_len: usize,
    folded_deletion: Option<(usize, usize)>,
    inside_deletion: Option<usize>,
    deletion_step: Option<bool>,
    user_edits: UserEdits,
    turn: u64,
    attr_turn: u32,
    attribution: Attribution,
    parked: BTreeMap<u64, Vec<u32>>,
    segments: Segments,
    unknown: Attribution,
    parked_segments: BTreeMap<u64, Parked>,
    generation: u64,
    created_unix: u64,
    batch: Option<batch::Batch>,
    diff_dirty: bool,
    checking: bool,
}

#[derive(Clone, Debug)]
struct Stepped(usize, usize, usize, u64, Went, u64); // at, rem, ins, hash, went, epoch
#[derive(Clone, Debug)]
enum Went {
    Proposal,
    Both(usize),
    Pieces(Box<Placement>),
}
#[derive(Clone, Debug, Default)]
struct Steps {
    done: VecDeque<Stepped>,
    undone: Vec<Stepped>,
    epoch: u64,
    decided: bool,
}
const MAX_STEPS: usize = 4096;

impl FileReview {
    pub fn new(baseline: String) -> Self {
        let created_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            current_len: baseline.len(),
            baseline: GapText::from(baseline),
            created_unix,
            diff_dirty: true,
            ..Self::default()
        }
    }
    pub fn needs_recompute(&self) -> bool {
        self.diff_dirty
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn baseline(&self) -> &str {
        self.baseline.as_str()
    }
    pub fn hunks(&self) -> &[Hunk] {
        &self.hunks
    }
    pub fn hunk(&self, id: HunkId) -> Option<&Hunk> {
        self.hunks.iter().find(|h| h.id == id)
    }
    pub fn begin_turn(&mut self) {
        self.turn += 1;
    }
    pub fn set_turn(&mut self, turn: u32) {
        self.attr_turn = turn;
    }
    pub fn turn(&self) -> u32 {
        self.attr_turn
    }
    pub fn held_records(&self) -> (usize, usize) {
        self.records.held()
    }
    pub fn drain_events(&mut self) -> Vec<ReviewEvent> {
        std::mem::take(&mut self.events)
    }
    pub fn is_clean(&self) -> bool {
        self.hunks
            .iter()
            .zip(&self.meta)
            .all(|(h, m)| h.old_text == m.new_text)
    }
    pub fn hunks_of_turn(&self, turn: u32) -> Vec<&Hunk> {
        self.hunks.iter().filter(|h| h.turns == [turn]).collect()
    }
    pub fn mixed_hunks_of_turn(&self, turn: u32) -> usize {
        self.hunks
            .iter()
            .filter(|h| h.turns.len() > 1 && h.turns.contains(&turn))
            .count()
    }
    pub fn hunk_at_line(&self, cur_line: u32) -> Option<&Hunk> {
        let f = self.hunks.partition_point(|h| {
            h.cur_lines.end < cur_line || (h.cur_lines.end == cur_line && !h.cur_lines.is_empty())
        });
        self.hunks[f..]
            .iter()
            .take_while(|h| h.cur_lines.start <= cur_line)
            .find(|h| h.cur_lines.contains(&cur_line) || h.cur_lines == (cur_line..cur_line))
    }
    pub fn set_in_buffer(&mut self, in_buffer: bool) {
        self.records.set_closed(!in_buffer);
        self.baseline_changed();
        self.user_edits.clear();
        self.steps.done.clear();
        self.steps.undone.clear();
    }
    pub(super) fn bump(&mut self) {
        (self.generation, self.diff_dirty) = (self.generation + 1, true);
    }
    fn baseline_changed(&mut self) {
        if !self.steps.decided {
            (self.steps.epoch, self.steps.decided) = (self.steps.epoch + 1, true);
        }
    }
    fn reversing(&mut self, a: usize, b: usize, text: &str) -> Option<Placement> {
        let (redo, told) = self.records.stepping_redo();
        let last = if !told {
            None
        } else if redo {
            self.steps.undone.pop()
        } else {
            self.steps.done.pop_back()
        }?;
        let ok = last.0 == a
            && last.1 == text.len()
            && last.2 == b - a
            && self
                .current_text(&(a..b))
                .is_some_and(|t| fnv1a64(&[t.as_bytes()]) == last.3);
        if !ok {
            self.steps.done.clear();
            self.steps.undone.clear();
            return None;
        }
        ret_if!(last.5 != self.steps.epoch => None);
        let p = match last.4 {
            Went::Proposal => Placement::default(),
            Went::Both(base) => Self::whole(last.1, last.2, Some(base)),
            Went::Pieces(p) => *p,
        };
        Some(Placement {
            deleted: p.inserted,
            inserted: p.deleted,
        })
    }
    fn whole(rem: usize, ins: usize, base: Option<usize>) -> Placement {
        let mut p = Placement::default();
        if let Some(b) = base {
            if rem > 0 {
                p.deleted.push((0..rem, Some(b)));
            }
            if ins > 0 {
                p.inserted.push((0..ins, Some(b)));
            }
        }
        p
    }
    fn went(rem: usize, ins: usize, p: Placement) -> Went {
        ret_if!(p.is_empty() => Went::Proposal);
        match p.deleted.iter().chain(&p.inserted).next() {
            Some(&(_, Some(b))) if p == Self::whole(rem, ins, Some(b)) => Went::Both(b),
            _ => Went::Pieces(Box::new(p)),
        }
    }
    fn stepped(&mut self, origin: Origin, at: usize, rem: usize, ins: &str, went: Went) {
        self.steps.decided = false;
        let step = Stepped(
            at,
            rem,
            ins.len(),
            fnv1a64(&[ins.as_bytes()]),
            went,
            self.steps.epoch,
        );
        if origin == Origin::History {
            match self.records.stepping_redo() {
                (true, true) => self.steps.done.push_back(step),
                (false, true) => self.steps.undone.push(step),
                _ => {}
            }
        } else {
            self.steps.undone.clear();
            self.steps.done.push_back(step);
        }
        if self.steps.done.len() > MAX_STEPS {
            self.steps.done.pop_front();
        }
    }
    pub fn begin_history_step(&mut self, redo: bool) {
        if self.deletion_step == Some(redo) {
            (self.folded_deletion, self.inside_deletion) = (None, None);
        }
        self.records.stepping = Some(redo);
    }
    pub fn accept_hunks(&mut self, ids: &[HunkId], current: &str) -> usize {
        let picked = self.indices_of(ids);
        if self.accept_indices(&picked, current) {
            picked.len()
        } else {
            0
        }
    }
    pub fn reject_hunks(&mut self, ids: &[HunkId], current: &str) -> Vec<TextEdit> {
        let picked = self.indices_of(ids);
        ret_if!(picked.is_empty() || !self.check_at(current, picked.iter().copied()) => vec![]);
        self.bump();
        self.reject_list(picked.into_iter().rev())
    }
    fn indices_of(&self, ids: &[HunkId]) -> Vec<usize> {
        let ids: HashSet<HunkId> = ids.iter().copied().collect();
        (0..self.hunks.len())
            .filter(|&k| ids.contains(&self.hunks[k].id))
            .collect()
    }
    fn accept_indices(&mut self, picked: &[usize], current: &str) -> bool {
        ret_if!(picked.is_empty() || !self.check_at(current, picked.iter().copied()) => false);
        self.bump();
        self.accept_many(picked, current);
        true
    }
    fn reject_list(&mut self, indices: impl Iterator<Item = usize>) -> Vec<TextEdit> {
        self.records.begin_decision();
        let (mut edits, mut recs, mut evs) = (vec![], vec![], vec![]);
        for k in indices {
            let (e, r, ev) = self.reject_at(k);
            if let Some(r) = r {
                edits.push(e);
                recs.push(r);
            }
            evs.extend(ev);
        }
        evs.reverse();
        self.events.extend(evs);
        if !recs.is_empty() {
            self.journal.push(Entry::Reject(recs));
        }
        edits
    }
    pub fn remap_turns(&mut self, mut f: impl FnMut(u32) -> u32) {
        self.bump();
        self.attribution.remap(&mut f);
        self.unknown.remap(&mut f);
        self.segments
            .list
            .iter_mut()
            .for_each(|s| s.turn = f(s.turn));
        self.parked
            .values_mut()
            .for_each(|ts| ts.iter_mut().for_each(|t| *t = f(*t)));
        self.parked_segments
            .values_mut()
            .for_each(|p| p.remap(&mut f));
        self.journal.remap(&mut f);
        self.records.remap_turns(&mut f);
        self.hunks
            .iter_mut()
            .for_each(|h| h.turns = self.attribution.turns_touching(&h.cur_bytes));
    }
    fn check_at(&self, cur: &str, mut idx: impl Iterator<Item = usize>) -> bool {
        cur.len() == self.current_len
            && idx.all(|k| {
                cur.get(self.hunks[k].cur_bytes.clone()) == Some(self.meta[k].new_text.as_str())
            })
    }
    fn check(&self, cur: &str, r: Range<usize>) -> Result<(), ReviewError> {
        self.check_at(cur, r)
            .then_some(())
            .ok_or(ReviewError::Stale)
    }
    fn forget_unchanged_near(&mut self, r: &Range<usize>) {
        let f = self.hunks.partition_point(|h| h.cur_bytes.end < r.start);
        let gone: Vec<_> = self.hunks[f..]
            .iter()
            .zip(&self.meta[f..])
            .take_while(|(h, _)| h.cur_bytes.start <= r.end)
            .filter(|(h, m)| h.old_text == m.new_text)
            .map(|(h, _)| h.cur_bytes.clone())
            .collect();
        gone.iter().for_each(|rg| self.prune_near(rg, None));
    }
    fn prune_near(&mut self, r: &Range<usize>, except: Option<usize>) {
        let (hunks, meta) = (&self.hunks, &self.meta);
        let keep = |x: &Range<usize>| {
            let f = hunks.partition_point(|h| h.cur_bytes.end < x.start);
            hunks[f..]
                .iter()
                .zip(&meta[f..])
                .enumerate()
                .take_while(|(_, (h, _))| h.cur_bytes.start <= x.end)
                .any(|(i, (h, m))| Some(f + i) != except && h.old_text != m.new_text)
        };
        if let Some(dropped) = self.attribution.retain_near(r, None, keep) {
            self.refresh_turns_near(&dropped);
        }
    }
    fn refresh_turns_near(&mut self, r: &Range<usize>) {
        let f = self.hunks.partition_point(|h| h.cur_bytes.end < r.start);
        for h in self.hunks[f..]
            .iter_mut()
            .take_while(|h| h.cur_bytes.start <= r.end)
        {
            h.turns = self.attribution.turns_touching(&h.cur_bytes);
        }
    }
    fn attribute_agent_edit(&mut self, k: usize, a: usize, ins: &str, rem: &str) {
        let end = a + ins.len();
        let win = if ins.is_empty() == rem.is_empty() {
            a..end
        } else {
            let (h, text) = (&self.hunks[k], self.meta[k].new_text.as_bytes());
            let (cs, ce) = (h.cur_bytes.start, h.cur_bytes.end);
            let from = a
                .saturating_sub(turns::MAX_SLIDE)
                .max(k.checked_sub(1).map_or(0, |p| self.hunks[p].cur_bytes.end));
            let mut before = Vec::with_capacity(a - from);
            if from < cs {
                self.baseline.push_bytes(
                    h.base_bytes.start - (cs - from)..h.base_bytes.start,
                    &mut before,
                );
            }
            before.extend_from_slice(&text[from.max(cs) - cs..a - cs]);
            let to = end.saturating_add(turns::MAX_SLIDE).min(
                self.hunks
                    .get(k + 1)
                    .map_or(self.current_len, |n| n.cur_bytes.start),
            );
            let mut after = Vec::with_capacity(to.saturating_sub(end));
            after.extend_from_slice(&text[end - cs..to.min(ce).max(end) - cs]);
            if to > ce {
                self.baseline
                    .push_bytes(h.base_bytes.end..h.base_bytes.end + (to - ce), &mut after);
            }
            let needle = if ins.is_empty() {
                rem.as_bytes()
            } else {
                ins.as_bytes()
            };
            turns::slide_window(a, needle, &before, &after, !ins.is_empty())
        };
        self.attribution.add(self.attr_turn, win.clone());
        self.refresh_turns_near(&win);
    }
    fn turn_step(&mut self, claim: &records::Claim) {
        let id = some_or!(claim.record);
        let r = claim.range.0..claim.range.1;
        match (claim.kind, claim.step) {
            (Kind::Agent, Step::Undo) => {
                if let Some(t) = claim.turn {
                    self.park(id, &r, Some(t));
                }
            }
            (Kind::Reject(_), Step::Redo) => {
                self.park(id, &r, None);
                self.drop_parked_extent(id, &r);
            }
            (Kind::Agent, Step::Redo) => self.unpark(id, &r),
            (Kind::Reject(_), Step::Undo) => {
                self.unpark(id, &r);
                if let Some(p) = self.parked_segments.get(&id).cloned() {
                    self.put_back(&p, &r);
                }
            }
            (_, Step::Apply) => {}
        }
    }
    fn park(&mut self, id: u64, r: &Range<usize>, only: Option<u32>) {
        let turns = self.attribution.subtract(r, only);
        self.prune_near(r, None);
        self.parked.remove(&id);
        if !turns.is_empty() {
            self.parked.insert(id, turns);
        }
        self.refresh_turns_near(r);
    }
    fn unpark(&mut self, id: u64, r: &Range<usize>) {
        if let Some(turns) = self.parked.remove(&id) {
            for t in turns {
                self.attribution.add(t, r.clone());
            }
            self.refresh_turns_near(r);
        }
    }
    fn apply_forced(
        &mut self,
        a: usize,
        b: usize,
        text: &str,
        f: &Placement,
    ) -> (Went, Option<usize>) {
        let (pl, _) = self.edit_placed(a, b, text, f);
        let all = !pl.is_empty()
            && covers_hinted(&pl.deleted, &(0..b - a))
            && covers_hinted(&pl.inserted, &(0..text.len()));
        let base = pl
            .deleted
            .iter()
            .chain(&pl.inserted)
            .next()
            .and_then(|&(_, bs)| bs)
            .filter(|_| all);
        (Self::went(b - a, text.len(), pl), base)
    }

    pub fn on_edit(&mut self, e: &TextEdit, origin: Origin) -> EditClass {
        let (a, b) = (e.range.start, e.range.end);
        if a > b || !self.is_char_boundary(a) || !self.is_char_boundary(b) {
            debug_assert!(false, "edit {:?} does not fit text", e.range);
            return EditClass::Outside;
        }
        let first = self.first_ending_after(a);
        let class = self.classify_at(first, a, b);
        ret_if!(a == b && e.text.is_empty() => class);
        self.generation += 1;
        let own_undo = match self.folded_deletion.take() {
            Some((at, bs)) if at == a && a == b && origin == Origin::History => Some(bs),
            _ => None,
        };
        let undoes_inside =
            self.inside_deletion.take() == Some(a) && a == b && origin == Origin::History;
        let own = own_undo.is_some() || undoes_inside;
        let (redo, told) = self.records.stepping_redo();
        self.deletion_step = (origin == Origin::History && told).then_some(redo);
        let user_step = match origin {
            Origin::History => self
                .user_edits
                .matching(a, b, &e.text, redo, told)
                .filter(|s| self.current_text_is(&(a..b), &s.removed)),
            _ => {
                self.user_edits.new_action();
                None
            }
        }
        .filter(|s| s.parts.len() == 1 || !self.records.steps_first(a, b, &e.text, s.when));
        if let Some(step) = user_step.as_ref().filter(|s| s.parts.len() > 1) {
            for p in step.parts.clone() {
                self.on_edit(
                    &TextEdit {
                        range: p.at..p.at + p.len,
                        text: p.text,
                    },
                    origin,
                );
            }
            return class;
        }
        let strictly_between = self.hunks.is_empty()
            || (first
                .checked_sub(1)
                .is_none_or(|k| a > self.hunks[k].cur_bytes.end)
                && self.hunks.get(first).is_none_or(|h| b < h.cur_bytes.start));
        let replaced = (origin == Origin::User)
            .then(|| self.current_text(&(a..b)))
            .flatten();
        self.journal.track(a, b, e.text.len());
        let agents = a < b && self.attribution.wrote_inside(a, b);
        self.attribution.shift(a, b, e.text.len());
        self.unknown.shift(a, b, e.text.len());
        let rival = user_step.as_ref().map(|s| (s.when, s.enclosing.as_slice()));
        let (mut claim, mut context) =
            self.records
                .observe((a, b), &e.text, origin, !own || rival.is_some(), rival);
        let agents = agents || (a < b && self.records.hold_agent_text(&context.enclosing));
        let user_step = user_step.filter(|_| claim.is_none());
        if claim.is_none()
            && origin == Origin::History
            && !own
            && user_step.is_none()
            && self.reinserted_deletion(a, b, &e.text).is_some()
        {
            claim = Some(records::Claim {
                kind: Kind::Agent,
                step: Step::Undo,
                done: true,
                record: None,
                range: (a, a + e.text.len()),
                turn: None,
            });
        }
        let replaced = replaced.or_else(|| {
            (origin == Origin::History
                && user_step.is_none()
                && claim.is_none_or(|c| c.record.is_none()))
            .then(|| self.current_text(&(a..b)))
            .flatten()
        });
        let forced = (origin == Origin::History)
            .then(|| self.reversing(a, b, &e.text))
            .flatten();
        let placement = claim.filter(|c| c.record.is_some()).and_then(|_| {
            let p = self.records.placement.take();
            forced.clone().or(p)
        });
        let accepted = placement.as_ref().is_some_and(|p| {
            covers_hinted(&p.deleted, &(0..b - a)) && covers_hinted(&p.inserted, &(0..e.text.len()))
        });
        let want_align = a < b
            && (claim.is_some_and(|c| c.record.is_some())
                || matches!(
                    origin,
                    Origin::Agent { .. } | Origin::Reload | Origin::User | Origin::History
                ));
        let aligned = if want_align {
            self.aligned(a, b)
        } else {
            vec![]
        };
        let (vanished, seg_dropped) = self.edit_segments(
            (a, b),
            &e.text,
            origin,
            claim.as_ref().filter(|_| !accepted),
            class,
        );
        let (grown, changed, mut actual, mut keep_clean) = (
            offset(self.current_len, e.delta()),
            a..a + e.text.len(),
            Went::Proposal,
            false,
        );

        if let Some(step) = &user_step {
            actual = self.apply_user_step((a, b), &e.text, step, forced.as_ref(), &mut context);
            self.current_len = grown;
        } else {
            let rec_base = match (claim, origin, class) {
                (None, Origin::History, _) if forced.is_some() => {
                    let (w, bs) =
                        self.apply_forced(a, b, &e.text, forced.as_ref().expect("placement"));
                    actual = w;
                    Some(bs)
                }
                (None, Origin::History, _)
                    if own_undo.is_some_and(|bs| self.fold_back(a, bs, &e.text)) =>
                {
                    let bs = own_undo.expect("own_undo");
                    actual = Went::Both(bs);
                    Some(Some(bs))
                }
                (None, Origin::History, EditClass::Outside) if undoes_inside => {
                    self.edit_inside_touching(a, b, &e.text);
                    Some(None)
                }
                (None, Origin::User | Origin::History, EditClass::Outside) => {
                    let at = offset(a, -self.growth_before(first));
                    if self.fold_at(first, at, a, b, &e.text) {
                        actual = Went::Both(at);
                        if a < b {
                            self.folded_deletion = Some((a, at));
                        }
                        keep_clean = origin == Origin::User && strictly_between && !seg_dropped;
                        Some(Some(at))
                    } else {
                        None
                    }
                }
                (None, Origin::User | Origin::History, EditClass::Inside(_))
                    if !undoes_inside && self.inside_unchanged(first, a, b) =>
                {
                    let at = offset(a, -self.growth_before(first));
                    if self.fold_both(a, b, at, &e.text) {
                        actual = Went::Both(at);
                        if a < b {
                            self.folded_deletion = Some((a, at));
                        }
                        Some(Some(at))
                    } else {
                        self.edit_inside(first, a, b, &e.text);
                        None
                    }
                }
                (None, Origin::User | Origin::History, EditClass::Inside(_)) => {
                    self.edit_inside(first, a, b, &e.text);
                    if a < b {
                        self.inside_deletion = Some(a);
                    }
                    Some(None)
                }
                (Some(c), _, _) if placement.is_some() => {
                    let (pl, idx) =
                        self.edit_placed(a, b, &e.text, placement.as_ref().expect("placement"));
                    if let Some(index) = idx.filter(|_| !accepted) {
                        self.apply_claim(c, index);
                    }
                    self.records.placed(&pl, &aligned);
                    actual = Self::went(b - a, e.text.len(), pl);
                    None
                }
                _ => {
                    let (index, removed) = self.edit_proposal(a, b, &e.text);
                    if let Some(c) = claim {
                        self.apply_claim(c, index);
                        if c.record.is_some() {
                            self.records.placed(&Placement::default(), &aligned);
                        }
                    }
                    if matches!(origin, Origin::Agent { .. } | Origin::Reload) {
                        self.current_len = grown;
                        let turn = matches!(origin, Origin::Agent { .. }).then(|| {
                            self.attribute_agent_edit(index, a, &e.text, &removed);
                            self.attr_turn
                        });
                        let ctx = std::mem::take(&mut context);
                        self.records.push_agent(
                            a..a + e.text.len(),
                            (removed, e.text.clone()),
                            ctx,
                            turn,
                            aligned.clone(),
                        );
                    }
                    replaced.is_some().then_some(None)
                }
            };
            self.current_len = grown;
            if let (Some(bs), Some(rep)) = (rec_base, replaced) {
                let now = self.records.tick();
                let kept = self.records.keep_for_user(context);
                let hist = (origin == Origin::History).then(|| self.records.stepping_redo().0);
                self.user_edits.push(
                    (a, bs),
                    (rep, e.text.clone()),
                    now,
                    kept,
                    (hist, agents),
                    if bs.is_none() { aligned } else { vec![] },
                );
            }
        }
        if !keep_clean {
            self.diff_dirty = true;
        }
        if let Some(c) = claim.filter(|c| c.done && !accepted) {
            self.turn_step(&c);
        }
        self.stepped(origin, a, b - a, &e.text, actual);
        if let Some((turn, r)) = vanished {
            let segs = &self.segments;
            let keep = |x: &Range<usize>| {
                segs.touching(x.start, x.end)
                    .any(|i| segs.list[i].turn == turn)
            };
            if let Some(d) = self.attribution.retain_near(&r, Some(turn), keep) {
                self.refresh_turns_near(&d);
            }
        }
        self.forget_unchanged_near(&changed);
        self.refresh_turns_near(&changed);
        if claim.is_some_and(|c| c.done) || user_step.is_some() {
            let mut recs = std::mem::take(&mut self.records);
            recs.retain_restored(|r, c| self.current_text_is(r, c));
            self.records = recs;
        }
        if self.checks()
            && self.batch.is_none()
            && let Err(err) = self.check_records()
        {
            panic!("{err} after {e:?} ({origin:?})");
        }
        class
    }

    fn apply_user_step(
        &mut self,
        (a, b): (usize, usize),
        text: &str,
        step: &user::Step,
        forced: Option<&Placement>,
        ctx: &mut records::Context,
    ) -> Went {
        let part = &step.parts[0];
        let (mut actual, mut forced_went) = (Went::Proposal, None);
        let went = if let Some(f) = forced {
            if f.is_empty() {
                self.edit_inside_touching(a, b, text);
                forced_went = Some(None);
            } else {
                let (w, bs) = self.apply_forced(a, b, text, f);
                (actual, forced_went) = (w, Some(bs));
            }
            true
        } else {
            match (part.placed, part.base) {
                (true, Some(bs)) => {
                    let ok = self.fold_both(a, b, bs, text);
                    if ok {
                        actual = Went::Both(bs);
                    }
                    ok
                }
                (true, None) => {
                    self.edit_inside_touching(a, b, text);
                    true
                }
                (false, _) if a == b && part.agents => {
                    self.edit_inside_touching(a, b, text);
                    true
                }
                (false, None) if a == b => {
                    let (f, end) = self.touching(a, a);
                    let held: records::Hinted = part
                        .held
                        .iter()
                        .filter(|x| {
                            text.get((*x).clone()).is_some_and(|p| {
                                self.hunks[f..end].iter().all(|h| !h.old_text.contains(p))
                            })
                        })
                        .map(|x| (x.clone(), None))
                        .collect();
                    if held.is_empty() {
                        self.edit_inside_touching(a, b, text);
                    } else {
                        let pl = self
                            .edit_placed(
                                a,
                                b,
                                text,
                                &Placement {
                                    inserted: held,
                                    ..Default::default()
                                },
                            )
                            .0;
                        (actual, forced_went) = (Self::went(b - a, text.len(), pl), Some(None));
                    }
                    true
                }
                (false, _) => false,
            }
        };
        let placed = (!went).then(|| {
            let at = offset(a, -self.growth_before(self.first_ending_after(a)));
            if self.fold_both(a, b, at, text) {
                Some(at)
            } else {
                self.edit_as_classified(a, b, text)
            }
        });
        if let Some(bs) = placed {
            actual = bs.map_or(Went::Proposal, Went::Both);
        }
        let now = self.records.tick();
        let kept = self.records.keep_for_user(std::mem::take(ctx));
        self.user_edits
            .take(step, now, kept)
            .into_iter()
            .for_each(|h| self.records.bring_back(h));
        if let Some(bs) = forced_went {
            self.user_edits.place_last(step.redo, bs);
        } else if !part.placed {
            self.user_edits
                .place_last(step.redo, placed.unwrap_or_default());
        }
        self.records.redoing = step.redo;
        actual
    }

    /// Recomputes line hunks and word spans (O(1) no-op when `!needs_recompute()`).
    pub fn recompute(&mut self, current: &str) -> HunkDelta {
        if !self.diff_dirty && current.len() == self.current_len {
            debug_assert!(self.check(current, 0..self.hunks.len()).is_ok());
            return HunkDelta::default();
        }
        self.generation += 1;
        let base = self.baseline.as_str();
        let diff = LineDiff::new(base, current);
        let mut raw = diff.hunks(false);
        let cands: Vec<_> = raw
            .iter()
            .map(|h| {
                (
                    h.new_bytes.clone(),
                    pair_hash(&base[h.old_bytes.clone()], &current[h.new_bytes.clone()]),
                )
            })
            .collect();
        let exact = self.word_spans(&diff, &mut raw, &cands, base, current);
        let inherited = ids::inherit(&self.hunks, &self.meta, current, &cands);
        let (mut hunks, mut meta) = (Vec::with_capacity(raw.len()), Vec::with_capacity(raw.len()));
        for (((h, (_, pair)), inh), exact_words) in
            raw.into_iter().zip(cands).zip(inherited).zip(exact)
        {
            let (old_text, new_text) = (
                base[h.old_bytes.clone()].to_owned(),
                current[h.new_bytes.clone()].to_owned(),
            );
            let turns = self.attribution.turns_touching(&h.new_bytes);
            let id = hunk_id(&old_text, &new_text, inh.occurrence);
            let mut hk = mk_hunk(
                id,
                (h.old_lines, h.new_lines),
                (h.old_bytes, h.new_bytes),
                old_text,
                inh.user_touched,
            );
            (hk.words, hk.turns) = (h.words, turns);
            hunks.push(hk);
            meta.push(Meta {
                new_text,
                occurrence: inh.occurrence,
                pair: Some(pair),
                edit_reported: inh.edit_reported,
                undo_reported: inh.undo_reported,
                reopen: None,
                exact_words,
            });
        }
        self.attribution.retain_touching(&hunks);
        self.unknown.retain_touching(&hunks);
        if hunks.is_empty() {
            self.segments.list.clear();
        } else {
            self.segments
                .list
                .retain(|s| current.get(s.range.clone()) != Some(s.before.as_str()));
        }
        let recs = &self.records;
        self.parked.retain(|id, _| recs.contains(*id));
        self.parked_segments.retain(|id, _| recs.contains(*id));
        let delta = hunk_delta(&self.published, &self.hunks, &hunks);
        self.published = hunks.iter().map(|h| h.id).collect();
        self.diff_dirty = !meta.iter().all(|m| m.exact_words);
        (self.hunks, self.meta, self.current_len) = (hunks, meta, current.len());
        self.free_hints.clear();
        delta
    }

    fn word_spans(
        &self,
        diff: &LineDiff,
        raw: &mut [LineHunk],
        cands: &[(Range<usize>, u64)],
        base: &str,
        cur: &str,
    ) -> Vec<bool> {
        ret_if!(raw.is_empty() => vec![]);
        let known: HashMap<u64, usize> = self
            .meta
            .iter()
            .enumerate()
            .filter(|(_, m)| m.exact_words)
            .filter_map(|(k, m)| Some((m.pair?, k)))
            .collect();
        diff.refine_words(raw, Instant::now() + WORD_TIMEOUT, |i, h| {
            let k = *known.get(&cands[i].1)?;
            (self.hunks[k].old_text == base[h.old_bytes.clone()]
                && self.meta[k].new_text == cur[h.new_bytes.clone()])
            .then(|| self.hunks[k].words.clone())
        })
    }
    fn hunk_idx(&self, id: HunkId, current: &str) -> Result<usize, ReviewError> {
        let k = self
            .hunks
            .iter()
            .position(|h| h.id == id)
            .ok_or(ReviewError::NoSuchHunk(id))?;
        self.check(current, k..k + 1)?;
        Ok(k)
    }
    pub fn accept(&mut self, id: HunkId, current: &str) -> Result<(), ReviewError> {
        let k = self.hunk_idx(id, current)?;
        self.bump();
        let (region, event) = self.accept_at(k);
        self.events.push(event);
        self.journal.push(Entry::Accept(vec![region]));
        Ok(())
    }
    pub fn reject(&mut self, id: HunkId, current: &str) -> Result<TextEdit, ReviewError> {
        let k = self.hunk_idx(id, current)?;
        self.bump();
        let start = self.hunks[k].cur_bytes.start;
        Ok(self
            .reject_list(std::iter::once(k))
            .pop()
            .unwrap_or_else(|| TextEdit::insert(start, "")))
    }
    pub fn accept_all(&mut self, current: &str) {
        ret_if!(self.hunks.is_empty());
        self.bump();
        if self.check(current, 0..self.hunks.len()).is_err() {
            self.events
                .extend(self.hunks.iter().map(|h| ReviewEvent::Accepted {
                    lines: h.cur_lines.clone(),
                }));
            (
                self.baseline,
                self.current_len,
                self.records,
                self.inside_deletion,
                self.batch,
            ) = (
                GapText::from(current.to_owned()),
                current.len(),
                Records::default(),
                None,
                None,
            );
            self.hunks.clear();
            self.meta.clear();
            self.free_hints.clear();
            self.user_edits.clear();
            self.attribution.turns.clear();
            self.parked.clear();
            self.segments.list.clear();
            self.unknown.turns.clear();
            self.parked_segments.clear();
            return;
        }
        let all: Vec<usize> = (0..self.hunks.len()).collect();
        self.accept_many(&all, current);
    }
    pub fn reject_all(&mut self, current: &str) -> Vec<TextEdit> {
        ret_if!(self.hunks.is_empty() => vec![]);
        self.bump();
        if self.check(current, 0..self.hunks.len()).is_err() {
            self.events.extend(
                self.hunks
                    .iter()
                    .zip(&self.meta)
                    .map(|(h, m)| rejected(h, m)),
            );
            self.attribution.turns.clear();
            self.segments.list.clear();
            self.unknown.turns.clear();
            return minimal_edits(current, self.baseline.as_str());
        }
        self.reject_list((0..self.hunks.len()).rev())
    }
    pub fn undo_last_review_action(&mut self, current: &str) -> Option<UndoAction> {
        ret_if!(current.len() != self.current_len => None);
        let entry = self.journal.pop()?;
        self.bump();
        match entry {
            Entry::Accept(regions) => self
                .unaccept(regions, current)
                .then_some(UndoAction::Unaccepted),
            Entry::Reject(recs) => {
                let edits = self.records.reapply_edits(&recs, current);
                (!edits.is_empty()).then_some(UndoAction::Edits(edits))
            }
        }
    }
    pub fn to_persisted(&self, path: PathBuf, current: &str) -> PersistedReview {
        let rng = |a: &Attribution| {
            a.intervals()
                .map(|(turn, r)| TurnRange {
                    turn,
                    bytes: r.clone(),
                })
                .collect()
        };
        let hunks = self
            .hunks
            .iter()
            .zip(&self.meta)
            .map(|(h, m)| PersistedHunk {
                cur_bytes: h.cur_bytes.clone(),
                occurrence: m.occurrence,
                user_touched: h.user_touched,
            })
            .collect();
        let turn_edits = self
            .segments
            .list
            .iter()
            .map(|s| TurnEdit {
                turn: s.turn,
                bytes: s.range.clone(),
                before: s.before.clone(),
            })
            .collect();
        PersistedReview {
            path,
            baseline: self.baseline.to_owned_string(),
            current_hash: fnv1a64(&[current.as_bytes()]),
            created_unix: self.created_unix,
            attribution: rng(&self.attribution),
            unknown_turn_edits: rng(&self.unknown),
            hunks,
            turn_edits,
        }
    }
    pub fn from_persisted(p: &PersistedReview, disk: &str) -> Option<Self> {
        ret_if!(fnv1a64(&[disk.as_bytes()]) != p.current_hash => None);
        let mut r = Self::new(p.baseline.clone());
        r.created_unix = p.created_unix;
        let fits = |x: &Range<usize>| x.start <= x.end && x.end <= disk.len();
        p.attribution
            .iter()
            .filter(|x| fits(&x.bytes))
            .for_each(|x| r.attribution.add(x.turn, x.bytes.clone()));
        p.unknown_turn_edits
            .iter()
            .filter(|x| fits(&x.bytes))
            .for_each(|x| r.unknown.add(x.turn, x.bytes.clone()));
        for e in &p.turn_edits {
            match disk.get(e.bytes.clone()) {
                Some(t) if r.segments.is_free(&e.bytes) => r.segments.insert(Segment {
                    turn: e.turn,
                    range: e.bytes.clone(),
                    before: e.before.clone(),
                    replaced: turns::replaced(t, &e.before),
                }),
                _ if fits(&e.bytes) => r.unknown.add(e.turn, e.bytes.clone()),
                _ => {}
            }
        }
        r.recompute(disk);
        if !p.hunks.is_empty() {
            let by: HashMap<_, _> = p
                .hunks
                .iter()
                .map(|h| ((h.cur_bytes.start, h.cur_bytes.end), h))
                .collect();
            let (mut taken, mut wanted) = (HashSet::new(), Vec::with_capacity(r.hunks.len()));
            for (h, m) in r.hunks.iter_mut().zip(&r.meta) {
                let s = by.get(&(h.cur_bytes.start, h.cur_bytes.end));
                if let Some(s) = s {
                    h.user_touched = s.user_touched;
                }
                let w = s.map(|s| s.occurrence).filter(|o| *o != m.occurrence);
                if w.is_none() {
                    taken.insert(h.id);
                }
                wanted.push(w);
            }
            for ((h, m), w) in r.hunks.iter_mut().zip(&mut r.meta).zip(wanted) {
                if let Some(o) = w
                    && let Some((c, id)) = [o, m.occurrence].into_iter().chain(0..).find_map(|c| {
                        let id = hunk_id(&h.old_text, &m.new_text, c);
                        taken.insert(id).then_some((c, id))
                    })
                {
                    (h.id, m.occurrence) = (id, c);
                }
            }
            r.published = r.hunks.iter().map(|h| h.id).collect();
            r.free_hints.clear();
        }
        Some(r)
    }
    fn accept_at(&mut self, k: usize) -> (Accepted, ReviewEvent) {
        self.user_edits.forget_places();
        self.baseline_changed();
        let base = self.hunks[k].base_bytes.clone();
        let (reg, ev) = self.take_accepted(k, None);
        self.free_hints.clear();
        self.baseline.replace_range(base, &reg.new_text);
        let d = signed(reg.new_text.len()) - signed(reg.old_text.len());
        let l = i64::from(newlines(&reg.new_text)) - i64::from(newlines(&reg.old_text));
        self.hunks[k..].iter_mut().for_each(|h| {
            shift_bytes(&mut h.base_bytes, d);
            shift_lines(&mut h.base_lines, l);
        });
        (reg, ev)
    }
    fn accept_many(&mut self, picked: &[usize], cur: &str) {
        self.user_edits.forget_places();
        self.baseline_changed();
        let g: isize = picked.iter().map(|&k| model::growth(&self.hunks[k])).sum();
        let mut base = String::with_capacity(offset(self.baseline.len(), g));
        let (mut pos, mut d, mut l, mut next) = (0, 0, 0, picked.iter().copied().peekable());
        for (k, (h, m)) in self.hunks.iter_mut().zip(&self.meta).enumerate() {
            if next.next_if_eq(&k).is_some() {
                self.baseline.push_range(pos..h.base_bytes.start, &mut base);
                base.push_str(&m.new_text);
                pos = h.base_bytes.end;
                d += signed(m.new_text.len()) - signed(h.old_text.len());
                l += i64::from(newlines(&m.new_text)) - i64::from(newlines(&h.old_text));
            } else {
                shift_bytes(&mut h.base_bytes, d);
                shift_lines(&mut h.base_lines, l);
            }
        }
        self.baseline
            .push_range(pos..self.baseline.len(), &mut base);
        self.baseline = GapText::from(base);
        let (mut regs, mut evs) = (
            Vec::with_capacity(picked.len()),
            Vec::with_capacity(picked.len()),
        );
        for &k in picked.iter().rev() {
            let (reg, ev) = self.take_accepted(k, Some(cur));
            regs.push(reg);
            evs.push(ev);
        }
        self.free_hints.clear();
        evs.reverse();
        self.events.extend(evs);
        self.journal.push(Entry::Accept(regs));
    }
    fn take_accepted(&mut self, k: usize, cur: Option<&str>) -> (Accepted, ReviewEvent) {
        let anchor = self.hunks[k].cur_bytes.clone();
        let parked = self.park_around(k, &anchor, cur);
        let (h, m) = (self.hunks.remove(k), self.meta.remove(k));
        let records = self.records.accept_overlapping(&h.cur_bytes, &m.new_text);
        if self
            .inside_deletion
            .is_some_and(|at| h.cur_bytes.start <= at && at <= h.cur_bytes.end)
        {
            self.inside_deletion = None;
        }
        let turns = self.attribution.subtract(&h.cur_bytes, None);
        self.prune_near(&h.cur_bytes, None);
        self.refresh_turns_near(&h.cur_bytes);
        let acc = Accepted {
            cur: h.cur_bytes,
            old_text: h.old_text,
            new_text: m.new_text,
            occurrence: m.occurrence,
            user_touched: h.user_touched,
            turns,
            parked,
            valid: true,
            records,
        };
        (acc, ReviewEvent::Accepted { lines: h.cur_lines })
    }
    fn reject_at(&mut self, k: usize) -> (TextEdit, Option<u64>, Option<ReviewEvent>) {
        let region = self.hunks[k].cur_bytes.clone();
        let turns = self.attribution.subtract(&region, None);
        self.prune_near(&region, Some(k));
        self.refresh_turns_near(&region);
        let (h, m) = (&self.hunks[k], &self.meta[k]);
        let edit = some_or!(trimmed_edit(h.cur_bytes.start, &m.new_text, &h.old_text) => (TextEdit::insert(h.cur_bytes.start, ""), None, None));
        let prop = m.new_text
            [edit.range.start - h.cur_bytes.start..edit.range.end - h.cur_bytes.start]
            .to_owned();
        let reopen = Reopen(
            pair_hash(&h.old_text, &m.new_text),
            m.occurrence,
            h.user_touched,
        );
        let ev = rejected(h, m);
        let rec = self
            .records
            .push_reject(edit.range.clone(), prop, edit.text.clone(), reopen);
        if !turns.is_empty() {
            self.parked.insert(rec, turns);
        }
        let parked = self.park_around(k, &edit.range, None);
        if !parked.is_empty() {
            self.parked_segments.insert(rec, parked);
        }
        (edit, Some(rec), Some(ev))
    }
    fn unaccept(&mut self, mut regs: Vec<Accepted>, cur: &str) -> bool {
        regs.sort_by_key(|r| std::cmp::Reverse(r.cur.start));
        if regs.len() > 1 {
            self.unaccept_batch(regs, cur)
        } else {
            self.unaccept_each(regs, cur)
        }
    }
    fn unaccepted(&mut self, any: bool) -> bool {
        if any {
            self.user_edits.forget_places();
            self.baseline_changed();
        }
        any
    }
    fn unaccept_each(&mut self, regs: Vec<Accepted>, cur: &str) -> bool {
        let mut any = false;
        regs.into_iter()
            .for_each(|r| any |= self.unaccept_region(r, cur).is_some());
        self.unaccepted(any)
    }
    fn unaccept_region(&mut self, r: Accepted, cur: &str) -> Option<(isize, i64)> {
        let (s, e) = (r.cur.start, r.cur.end);
        let i = self.first_ending_after(s);
        let bs = offset(s, -self.growth_before(i));
        let bad = !r.valid
            || cur.get(s..e) != Some(r.new_text.as_str())
            || self.hunks.get(i).is_some_and(|h| h.cur_bytes.start < e)
            || !self.baseline.range_eq(bs..bs + (e - s), &r.new_text);
        ret_if!(bad => None);
        let (cl, bl) = self.gap_lines(i, bs);
        self.baseline.replace_range(bs..bs + (e - s), &r.old_text);
        let d = signed(r.old_text.len()) - signed(r.new_text.len());
        let l = i64::from(newlines(&r.old_text)) - i64::from(newlines(&r.new_text));
        let occ = self.free_occurrence(&r.old_text, &r.new_text, Some(r.occurrence));
        let id = hunk_id(&r.old_text, &r.new_text, occ);
        let ls = (line_span(bl, &r.old_text), line_span(cl, &r.new_text));
        let bs_r = bs..bs + r.old_text.len();
        let hunk = mk_hunk(id, ls, (bs_r, s..e), r.old_text, r.user_touched);
        let meta = Meta {
            pair: Some(pair_hash(&hunk.old_text, &r.new_text)),
            new_text: r.new_text,
            occurrence: occ,
            ..Default::default()
        };
        if let Some(b) = &mut self.batch {
            b.merged(i, &[], hunk.id, 0);
        }
        self.hunks.insert(i, hunk);
        self.meta.insert(i, meta);
        self.hunks[i + 1..].iter_mut().for_each(|h| {
            shift_bytes(&mut h.base_bytes, d);
            shift_lines(&mut h.base_lines, l);
        });
        r.turns
            .into_iter()
            .for_each(|t| self.attribution.add(t, s..e));
        self.put_back(&r.parked, &(s..e));
        self.refresh_turns_near(&(s..e));
        self.records.unaccept(&r.records);
        Some((d, l))
    }
}

fn rejected(h: &Hunk, m: &Meta) -> ReviewEvent {
    ReviewEvent::Rejected {
        lines: h.cur_lines.clone(),
        proposed: m.new_text.clone(),
        kept: h.old_text.clone(),
    }
}
fn hunk_delta(published: &[HunkId], before: &[Hunk], after: &[Hunk]) -> HunkDelta {
    ret_if!(published.is_empty() && after.is_empty() => HunkDelta::default());
    let known: HashSet<HunkId> = published.iter().copied().collect();
    let prev: HashMap<HunkId, &Hunk> = before.iter().map(|h| (h.id, h)).collect();
    let cur: HashSet<HunkId> = after.iter().map(|h| h.id).collect();
    let mut delta = HunkDelta::default();
    for h in after {
        if !known.contains(&h.id) {
            delta.added.push(h.id);
        } else if prev.get(&h.id) != Some(&h) {
            delta.changed.push(h.id);
        }
    }
    delta.removed = published
        .iter()
        .copied()
        .filter(|id| !cur.contains(id))
        .collect();
    delta
}
