//! Recognizes buffer undo/redo (`Origin::History`) and Alt+U (`Origin::Review`) of our own edits.

use super::Reopen;
use crate::text::{shift_bytes, shift_range, signed, union};
use lemma_core::{Origin, TextEdit, fnv1a64};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ops::Range;

const MAX_RECORDS: usize = 512;
const DROP_AT_ONCE: usize = MAX_RECORDS / 8;
const MAX_TURN_RECORDS: u64 = 1 << 15;
const MAX_RECORD_BYTES: usize = 16 << 20;
const RECORD_OVERHEAD: usize = 400;
const MAX_AGENT_RECORD_BYTES: usize = 256 * 1024;
const CHUNK_MAX: usize = 128;
const MAX_ORDERED: usize = 64;
const MAX_PINNED: usize = 4 * MAX_ORDERED;
const MAX_INSIDE: usize = 64;

pub(super) type Pieces = Vec<Range<usize>>;
pub(super) type Hinted = Vec<(Range<usize>, Option<usize>)>;

fn cost(a: &str, b: &str, c: &str) -> usize {
    RECORD_OVERHEAD + a.len() + b.len() + c.len()
}
fn pin(r: &mut Record, ids: &[u64]) {
    for &id in ids {
        if id != r.id && r.pinned_end.len() < MAX_PINNED && !r.pinned_end.contains(&id) {
            r.pinned_end.push(id);
        }
    }
}
pub(super) fn add_piece(p: &mut Pieces, r: Range<usize>) {
    ret_if!(r.is_empty());
    let f = p.partition_point(|x| x.end < r.start);
    let l = f + p[f..].iter().take_while(|x| x.start <= r.end).count();
    let m = p[f..l].iter().fold(r, |m, x| union(m, x.clone()));
    p.splice(f..l, [m]);
}
fn add_pieces(dst: &mut Pieces, src: &[Range<usize>], sh: usize) {
    for x in src {
        add_piece(dst, x.start + sh..x.end + sh);
    }
}
pub(super) fn pieces_in(p: &Pieces, r: &Range<usize>) -> Pieces {
    let f = p.partition_point(|x| x.end <= r.start);
    let it = p[f..].iter().take_while(|x| x.start < r.end);
    it.map(|x| x.start.max(r.start) - r.start..x.end.min(r.end) - r.start)
        .filter(|x| !x.is_empty())
        .collect()
}
pub(super) fn pieces_minus(p: &[Range<usize>], q: &[Range<usize>]) -> Pieces {
    let mut out = vec![];
    for x in p {
        let mut s = x.start;
        for y in q.iter().filter(|y| y.start < x.end && y.end > x.start) {
            if y.start > s {
                out.push(s..y.start);
            }
            s = s.max(y.end);
        }
        if s < x.end {
            out.push(s..x.end);
        }
    }
    out
}
pub(super) fn covers_hinted(p: &[(Range<usize>, Option<usize>)], r: &Range<usize>) -> bool {
    r.is_empty() || p.iter().any(|(x, _)| x.start <= r.start && r.end <= x.end)
}
fn splice_pieces(p: &mut Pieces, r: &Range<usize>, len: usize) {
    ret_if!(p.is_empty());
    let mut out = Pieces::with_capacity(p.len() + 1);
    for x in p.iter() {
        if x.end <= r.start {
            out.push(x.clone());
        } else if x.start >= r.end {
            out.push(x.start - r.len() + len..x.end - r.len() + len);
        } else {
            if x.start < r.start {
                out.push(x.start..r.start);
            }
            if x.end > r.end {
                out.push(r.start + len..x.end - r.len() + len);
            }
        }
    }
    out.dedup_by(|y, x| {
        let m = x.end >= y.start;
        if m {
            x.end = x.end.max(y.end);
        }
        m
    });
    *p = out;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Placement {
    pub deleted: Hinted,
    pub inserted: Hinted,
}
impl Placement {
    pub fn is_empty(&self) -> bool {
        self.deleted.is_empty() && self.inserted.is_empty()
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Taken(u64, Pieces, Pieces);
#[derive(Clone, Debug)]
struct Placing(u64, usize, bool, bool, bool, Pieces);
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Kind {
    #[default]
    Agent,
    Reject(Reopen),
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    Applying,
    #[default]
    Done,
    Undone,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Apply,
    Undo,
    Redo,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AltU {
    #[default]
    None,
    Done,
    Undone(u64),
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Claim {
    pub kind: Kind,
    pub step: Step,
    pub done: bool,
    pub record: Option<u64>,
    pub range: (usize, usize),
    pub turn: Option<u32>,
}
#[derive(Clone, Debug, Default)]
pub(super) struct Context {
    cut: Vec<Record>,
    pub enclosing: Vec<u64>,
    before: Vec<u64>,
}

// `m`: [0]=ours, [1]=held, [2]=taken, [3]=kept
#[derive(Clone, Debug, Default)]
struct Record {
    id: u64,
    kind: Kind,
    turn: Option<u32>,
    range: Range<usize>,
    content: String,
    before: String,
    after: String,
    state: State,
    in_progress: bool,
    cut: [Vec<Record>; 2],
    kept_at: usize,
    enclosing: Vec<u64>,
    pinned_end: Vec<u64>,
    pinned_at: u64,
    alt_u: AltU,
    stepped: u64,
    alt_u_at: u64,
    m: [Pieces; 4],
    next_m: Option<(Pieces, Pieces)>,
    at_step: (Pieces, Pieces),
    inside: Vec<(usize, usize, u64, Pieces, Pieces)>,
}

impl Record {
    fn alt(&self, actions: u64) -> AltU {
        match self.alt_u {
            AltU::Undone(n) if n != actions => AltU::None,
            x => x,
        }
    }
    fn goes_as(&self, alt_u: AltU, redo: bool) -> bool {
        match (self.state, alt_u) {
            (State::Applying, _) => false,
            (State::Done, AltU::Undone(_)) => true,
            (State::Done, _) | (State::Undone, AltU::Done) => !redo,
            (State::Undone, _) => redo,
        }
    }
    fn due_as(&self, alt_u: AltU, redo: bool) -> u64 {
        match (self.state, alt_u, redo) {
            (State::Undone, AltU::Done, false) | (State::Done, AltU::Undone(_), true) => {
                self.alt_u_at
            }
            (State::Done, _, false) | (State::Undone, AltU::None | AltU::Undone(_), true) => {
                self.stepped
            }
            _ => 0,
        }
    }
    fn outlives(&self) -> bool {
        matches!(self.kind, Kind::Reject(_)) && self.state != State::Undone
    }
    fn keep_outliving(&mut self) {
        self.cut[1].clear();
        self.cut[0].retain(Record::outlives);
        self.cut[0].iter_mut().for_each(Record::keep_outliving);
    }
    fn holds_agent(&self) -> bool {
        let n = self.content.len();
        !(n > 0 && self.m[0].iter().any(|x| x.start == 0 && x.end >= n))
            && matches!(
                (self.kind, self.state),
                (Kind::Agent, State::Done) | (Kind::Reject(_), State::Undone)
            )
    }
    fn step_texts(&self) -> (&str, &str) {
        if self.state == State::Done {
            (&self.after, &self.before)
        } else {
            (&self.before, &self.after)
        }
    }
    fn accepts(
        &self,
        r: &Range<usize>,
        origin: Origin,
        (a, b): (usize, usize),
        text: &str,
    ) -> bool {
        let ok = match (self.kind, self.state) {
            (_, State::Applying) => origin == Origin::Review,
            (Kind::Reject(_), State::Done) => matches!(origin, Origin::History | Origin::Review),
            _ => origin == Origin::History,
        };
        ret_if!(!ok || a < r.start || b > r.end => false);
        ret_if!(self.in_progress => true);
        let (from, to) = self.step_texts();
        let at_end = (a == r.start || a == r.end) && (origin != Origin::Review || r.start == r.end);
        self.content == from
            && ((a == r.start && b == r.end && (text.is_empty() || text == to))
                || (a == b && at_end && text == to))
    }
    fn apply(&mut self, a: usize, b: usize, text: &str) {
        let r = a - self.range.start..b - self.range.start;
        self.content.replace_range(r.clone(), text);
        self.range.end = self.range.start + self.content.len();
        for p in &mut self.m[..2] {
            splice_pieces(p, &r, text.len());
        }
    }
    fn apply_inside(&mut self, a: usize, b: usize, text: &str) {
        let at = a - self.range.start;
        if a < b && text.is_empty() {
            let r = at..at + (b - a);
            let (o, h) = (pieces_in(&self.m[0], &r), pieces_in(&self.m[1], &r));
            if !o.is_empty() || !h.is_empty() {
                if self.inside.len() >= MAX_INSIDE {
                    self.inside.remove(0);
                }
                self.inside.push((
                    at,
                    r.len(),
                    fnv1a64(&[self.content[r.clone()].as_bytes()]),
                    o,
                    h,
                ));
            }
        }
        self.apply(a, b, text);
        let hit = self
            .inside
            .last()
            .is_some_and(|x| x.0 == at && x.1 == text.len() && x.2 == fnv1a64(&[text.as_bytes()]));
        if a == b && hit {
            let (_, _, _, o, h) = self.inside.pop().expect("inside");
            add_pieces(&mut self.m[0], &o, at);
            add_pieces(&mut self.m[1], &h, at);
        }
        if self.content == self.step_texts().0 {
            let (o, h) = self.at_step.clone();
            add_pieces(&mut self.m[0], &o, 0);
            add_pieces(&mut self.m[1], &h, 0);
            self.m[1] = pieces_minus(&self.m[1], &self.m[0]);
        }
    }
    fn finish_step(&mut self, restored: &mut Vec<(Record, Range<usize>)>) {
        let start = self.range.start;
        let (state, slot) = match self.state {
            State::Applying => (State::Done, None),
            State::Done => (State::Undone, Some(0)),
            State::Undone => (State::Done, Some(1)),
        };
        let (t, k) = self.next_m.take().unwrap_or_default();
        (self.m[2], self.m[3]) = (t, k);
        if let Some(s) = slot {
            let mut stay = vec![];
            for mut r in self.cut[s].drain(..) {
                let mv = signed(start) - signed(r.kept_at);
                if r.range.start.checked_add_signed(mv).is_none() {
                    stay.push(r);
                } else {
                    let was = r.range.clone();
                    shift_bytes(&mut r.range, mv);
                    restored.push((r, was));
                }
            }
            self.cut[s] = stay;
        }
        (self.state, self.in_progress) = (state, false);
    }
    fn take_ours(&mut self, mine: &[Range<usize>]) -> Pieces {
        let ours = if self.m[0].is_empty() && self.m[1].is_empty() {
            mine.to_vec()
        } else {
            let mut all = self.m[0].clone();
            all.extend(self.m[1].iter().cloned());
            all.sort_by_key(|x| x.start);
            pieces_minus(mine, &all)
        };
        let as_left = self.content == self.step_texts().0;
        add_pieces(&mut self.m[0], &ours, 0);
        if as_left {
            add_pieces(&mut self.at_step.0, &ours, 0);
        }
        ours
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Records {
    list: BTreeMap<u64, Box<Record>>,
    points: Points,
    next_id: u64,
    pub redoing: bool,
    pub stepping: Option<bool>,
    actions: u64,
    clock: u64,
    reapplying: VecDeque<u64>,
    decision_from: u64,
    turn_from: u64,
    turn: Option<u32>,
    droppable: BTreeSet<u64>,
    undone: BTreeSet<u64>,
    restored: Vec<(u64, Range<usize>)>,
    restored_by: Option<u64>,
    closed: bool,
    bytes: usize,
    turn_bytes: usize,
    pub placement: Option<Placement>,
    placing: Option<Placing>,
}

impl Records {
    pub fn set_closed(&mut self, closed: bool) {
        ret_if!(closed == self.closed);
        self.closed = closed;
        let gone: Vec<u64> = self
            .list
            .iter()
            .filter(|(_, r)| !r.outlives())
            .map(|(&id, _)| id)
            .collect();
        for id in gone {
            self.detach(id);
        }
        self.list.values_mut().for_each(|r| r.keep_outliving());
        (self.redoing, self.stepping, self.restored_by, self.turn) = (false, None, None, None);
        self.restored.clear();
    }
    pub fn stepping_redo(&self) -> (bool, bool) {
        self.stepping.map_or((self.redoing, false), |r| (r, true))
    }
    pub fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    pub fn contains(&self, id: u64) -> bool {
        self.list.contains_key(&id)
    }
    pub fn held(&self) -> (usize, usize) {
        (self.list.len(), self.bytes)
    }
    pub fn hold_agent_text(&self, ids: &[u64]) -> bool {
        ids.iter()
            .any(|id| self.list.get(id).is_some_and(|r| r.holds_agent()))
    }
    pub fn keep_for_user(&mut self, ctx: Context) -> Context {
        for r in &ctx.cut {
            self.detach(r.id);
        }
        ctx
    }
    pub fn bring_back(&mut self, kept: Context) {
        for r in kept.cut {
            if !self.list.contains_key(&r.id) {
                self.restored.push((r.id, r.range.clone()));
                self.attach(Box::new(r));
            }
        }
    }
    pub fn steps_first(&mut self, a: usize, b: usize, text: &str, than: u64) -> bool {
        let redo = self.stepping_redo().0;
        self.points.meeting(a, b).into_iter().any(|id| {
            let (Some(r), Some(rg)) = (self.list.get(&id), self.points.get(id)) else {
                return false;
            };
            let alt = r.alt(self.actions);
            r.accepts(&rg, Origin::History, (a, b), text)
                && (r.in_progress || (r.goes_as(alt, redo) && r.due_as(alt, redo) > than))
        })
    }
    fn mark_droppable(&mut self, from: u64, agent: bool) {
        self.droppable.extend(
            self.list
                .range(from..)
                .filter(|(_, r)| (r.kind == Kind::Agent) == agent)
                .map(|(&id, _)| id),
        );
    }
    pub fn begin_decision(&mut self) {
        self.mark_droppable(self.decision_from, false);
        self.decision_from = self.next_id;
    }
    pub fn push_agent(
        &mut self,
        range: Range<usize>,
        (before, after): (String, String),
        ctx: Context,
        turn: Option<u32>,
        kept: Pieces,
    ) {
        ret_if!(before.len() + after.len() > MAX_AGENT_RECORD_BYTES);
        for r in &ctx.cut {
            self.detach(r.id);
        }
        ret_if!(self.closed);
        if let Some(t) = turn
            && self.turn != Some(t)
        {
            self.mark_droppable(self.turn_from, true);
            (self.turn_from, self.turn_bytes, self.turn) = (self.next_id, 0, Some(t));
        }
        let c = cost(&after, &before, &after);
        while self.turn_from < self.next_id
            && (self.next_id - self.turn_from >= MAX_TURN_RECORDS
                || self.turn_bytes + c > MAX_RECORD_BYTES)
        {
            if let Some(r) = self.list.get(&self.turn_from)
                && r.kind == Kind::Agent
            {
                self.turn_bytes -= cost(&r.content, &r.before, &r.after);
                self.droppable.insert(self.turn_from);
            }
            self.turn_from += 1;
        }
        let empty = range.is_empty();
        let id = self.push(
            Kind::Agent,
            range,
            after.clone(),
            before,
            after,
            State::Done,
        );
        if empty {
            for q in &ctx.before {
                if let Some(r) = self.list.get_mut(q) {
                    pin(r, &[id]);
                }
            }
        }
        if let Some(rec) = self.list.get_mut(&id) {
            let mut cut = ctx.cut;
            cut.iter_mut().for_each(|r| r.kept_at = rec.range.start);
            (rec.cut[0], rec.enclosing, rec.turn, rec.m[3]) = (cut, ctx.enclosing, turn, kept);
        }
    }
    pub fn remap_turns(&mut self, f: &mut impl FnMut(u32) -> u32) {
        fn remap(r: &mut Record, f: &mut impl FnMut(u32) -> u32) {
            r.turn = r.turn.map(&mut *f);
            r.cut.iter_mut().flatten().for_each(|k| remap(k, f));
        }
        self.turn = self.turn.map(&mut *f);
        self.list.values_mut().for_each(|r| remap(r, f));
    }
    pub fn push_reject(
        &mut self,
        range: Range<usize>,
        prop: String,
        rest: String,
        reopen: Reopen,
    ) -> u64 {
        let kept = 0..rest.len();
        let id = self.push(
            Kind::Reject(reopen),
            range,
            prop.clone(),
            prop,
            rest,
            State::Applying,
        );
        if let Some(r) = self.list.get_mut(&id) {
            add_piece(&mut r.m[3], kept);
        }
        id
    }
    fn push(
        &mut self,
        kind: Kind,
        range: Range<usize>,
        content: String,
        before: String,
        after: String,
        state: State,
    ) -> u64 {
        if self.list.len() >= MAX_RECORDS {
            for _ in 0..DROP_AT_ONCE {
                let Some(id) = self.droppable.pop_first() else {
                    break;
                };
                self.detach(id);
            }
        }
        let c = cost(&content, &before, &after);
        while self.bytes + c > MAX_RECORD_BYTES {
            let Some(id) = self.droppable.pop_first() else {
                break;
            };
            self.detach(id);
        }
        let id = self.next_id;
        (self.next_id, self.clock) = (id + 1, self.clock + 1);
        let rec = Record {
            id,
            kind,
            range,
            content,
            before,
            after,
            state,
            stepped: self.clock,
            ..Default::default()
        };
        self.attach(Box::new(rec));
        id
    }
    fn attach(&mut self, rec: Box<Record>) {
        ret_if!(self.closed && !rec.outlives());
        let id = rec.id;
        self.points.insert(id, &rec.range);
        if rec.state == State::Undone && rec.alt_u != AltU::Done {
            self.undone.insert(id);
        }
        let kept = match rec.kind {
            Kind::Reject(_) => id >= self.decision_from,
            Kind::Agent => id >= self.turn_from,
        };
        if !kept {
            self.droppable.insert(id);
        }
        let c = cost(&rec.content, &rec.before, &rec.after);
        self.bytes += c;
        if rec.kind == Kind::Agent && kept {
            self.turn_bytes += c;
        }
        self.list.insert(id, rec);
    }
    fn detach(&mut self, id: u64) -> Option<Box<Record>> {
        let mut rec = self.list.remove(&id)?;
        if let Some(r) = self.points.remove(id) {
            rec.range = r;
        }
        self.undone.remove(&id);
        self.droppable.remove(&id);
        let c = cost(&rec.content, &rec.before, &rec.after);
        self.bytes -= c;
        if rec.kind == Kind::Agent && id >= self.turn_from {
            self.turn_bytes -= c;
        }
        Some(rec)
    }
    fn collect_pinned(
        &self,
        roots: &[u64],
        root_at: u64,
        skip: Option<u64>,
        met: &[Box<Record>],
        ok: impl Fn(u64) -> bool,
    ) -> Vec<u64> {
        let mut out = vec![];
        let mut q: Vec<_> = roots
            .iter()
            .copied()
            .filter(|&x| Some(x) != skip && ok(x))
            .map(|x| (x, root_at))
            .collect();
        while let Some((x, since)) = q.pop() {
            if out.contains(&x) {
                continue;
            }
            out.push(x);
            let n = met.iter().find(|r| r.id == x).or_else(|| self.list.get(&x));
            if let Some(n) = n.filter(|n| n.pinned_at > since) {
                for &p in &n.pinned_end {
                    if Some(p) != skip && !out.contains(&p) && ok(p) {
                        q.push((p, n.pinned_at));
                    }
                }
            }
        }
        out
    }

    pub fn observe(
        &mut self,
        (a, b): (usize, usize),
        text: &str,
        origin: Origin,
        claimable: bool,
        rival: Option<(u64, &[u64])>,
    ) -> (Option<Claim>, Context) {
        (self.restored_by, self.placement, self.placing) = (None, None, None);
        self.restored.clear();
        if origin != Origin::Review {
            self.reapplying.clear();
        }
        if origin != Origin::History {
            self.actions += 1;
            for id in std::mem::take(&mut self.undone) {
                self.detach(id);
            }
        }
        let mut met: Vec<Box<Record>> = self
            .points
            .meeting(a, b)
            .iter()
            .rev()
            .filter_map(|&id| self.detach(id))
            .collect();
        met.iter_mut().for_each(|r| r.alt_u = r.alt(self.actions));
        let (redo, told) = match self.stepping {
            Some(r) if origin == Origin::History => (r, true),
            _ => (self.redoing, false),
        };
        let mut claimer = (claimable && matches!(origin, Origin::History | Origin::Review))
            .then(|| self.pick_claimer(&met, origin, (a, b), text, (redo, told), rival))
            .flatten()
            .map(|i| met.remove(i));
        let enclosing = match (&claimer, rival) {
            (Some(r), _) => r.enclosing.clone(),
            (None, Some((_, e))) => e.to_vec(),
            _ => vec![],
        };
        let c_end = claimer.as_ref().map(|r| r.range.end);
        let at_end = |id: u64| {
            let rg = met
                .iter()
                .find(|r| r.id == id)
                .map(|r| r.range.clone())
                .or_else(|| self.points.get(id));
            c_end.is_some_and(|e| rg == Some(e..e)) && !enclosing.contains(&id)
        };
        let mut pinned: Vec<u64> = claimer.as_ref().map_or(vec![], |r| {
            r.pinned_end
                .iter()
                .copied()
                .filter(|&id| at_end(id))
                .collect()
        });
        let carried = claimer.as_ref().map_or(vec![], |r| {
            let mut all = self.collect_pinned(&pinned, r.pinned_at, Some(r.id), &met, at_end);
            all.retain(|id| !pinned.contains(id));
            all
        });
        let claimed = claimer.as_mut().map(|rec| {
            let step = match rec.state {
                State::Applying => Step::Apply,
                State::Done => Step::Undo,
                State::Undone => Step::Redo,
            };
            let (at, (from, to)) = (a - rec.range.start, rec.step_texts());
            let (del_f, ins_t) = (
                a < b && rec.content == from && b - a == from.len(),
                !text.is_empty() && text == to,
            );
            if origin == Origin::History {
                let del = pieces_in(&rec.m[0], &(at..at + (b - a)))
                    .into_iter()
                    .map(|x| (x, None))
                    .collect();
                let ins = if ins_t {
                    rec.m[2].iter().cloned().map(|x| (x, None)).collect()
                } else {
                    vec![]
                };
                let p = Placement {
                    deleted: del,
                    inserted: ins,
                };
                self.placement = (!p.is_empty()).then_some(p);
            }
            let kept = if ins_t { rec.m[3].clone() } else { vec![] };
            rec.apply(a, b, text);
            let done = rec.content == rec.step_texts().1;
            rec.in_progress = !done;
            self.placing = Some(Placing(rec.id, at, del_f, ins_t, done, kept));
            Claim {
                kind: rec.kind,
                step,
                done,
                record: Some(rec.id),
                range: (rec.range.start, rec.range.end),
                turn: rec.turn,
            }
        });
        let (mut cut, mut displaced, mut trackers, mut before_it) =
            (vec![], vec![], vec![], vec![]);
        let mut kept = Vec::with_capacity(met.len());
        let collapses = a < b && text.is_empty();
        let rejecting = origin == Origin::Review
            && claimed.is_some_and(|c| c.step == Step::Apply && matches!(c.kind, Kind::Reject(_)));
        for mut rec in met {
            if rejecting
                && rec.kind == Kind::Agent
                && rec.state == State::Done
                && rec.content.is_empty()
                && a <= rec.range.start
                && rec.range.end <= b
            {
                rec.m[3].clear();
            }
            let inside = if a < b {
                rec.range.start <= a && b <= rec.range.end
            } else {
                rec.range.start < a && a < rec.range.end
            };
            if inside || (enclosing.contains(&rec.id) && rec.range.start <= a && b <= rec.range.end)
            {
                if !rec.in_progress {
                    rec.apply_inside(a, b, text);
                    trackers.push(rec.id);
                    kept.push(rec);
                }
                continue;
            }
            if collapses && !rec.in_progress && rec.range == (a..a) {
                before_it.push(kept.len());
            }
            let collapsing = collapses && !rec.in_progress && rec.range == (b..b);
            let before = (collapsing && claimer.is_none()).then(|| Record::clone(&rec));
            if collapsing && c_end == Some(b) && !pinned.contains(&rec.id) {
                pinned.push(rec.id);
            }
            if shift_range(&mut rec.range, a, b, text.len()) {
                displaced.extend(before);
                kept.push(rec);
            } else if !rec.in_progress {
                cut.push(*rec);
            }
        }
        if before_it.len() > MAX_ORDERED {
            before_it.clear();
        }
        if !before_it.is_empty() {
            let mut follow: Vec<u64> = claimed
                .filter(|c| c.range == (a, a))
                .and_then(|c| c.record)
                .into_iter()
                .collect();
            follow.extend(
                kept.iter()
                    .filter(|r| r.range == (a..a) && trackers.contains(&r.id))
                    .map(|r| r.id),
            );
            before_it.iter().for_each(|&i| pin(&mut kept[i], &follow));
        }
        let before = if claimer.is_none() {
            before_it.iter().map(|&i| kept[i].id).collect()
        } else {
            vec![]
        };
        cut.reverse();
        let mut restored = vec![];
        if let Some(id) = claimed
            .filter(|c| c.done && origin == Origin::Review)
            .and_then(|c| c.record)
        {
            self.reapplying.retain(|&r| r != id);
        }
        let claim = claimer.as_mut().zip(claimed).map(|(rec, claim)| {
            cut.iter_mut().for_each(|r| r.kept_at = rec.range.start);
            rec.cut[usize::from(rec.state == State::Done)].append(&mut cut);
            for id in trackers.drain(..) {
                if !rec.enclosing.contains(&id) {
                    rec.enclosing.push(id);
                }
            }
            (rec.pinned_end, rec.pinned_at) = (pinned.clone(), self.tick());
            if claim.done {
                rec.finish_step(&mut restored);
                let now = self.tick();
                match (origin, claim.step, rec.alt_u) {
                    (Origin::Review, Step::Undo, _) => {
                        (rec.alt_u, rec.alt_u_at) = (AltU::Done, now)
                    }
                    (Origin::History, Step::Redo, AltU::Done) => {
                        (rec.alt_u, rec.alt_u_at, self.redoing) =
                            (AltU::Undone(self.actions), now, false)
                    }
                    (Origin::History, Step::Redo, _) => (rec.stepped, self.redoing) = (now, true),
                    (Origin::History, Step::Undo, AltU::Undone(_)) => {
                        if redo {
                            (rec.alt_u, rec.alt_u_at) = (AltU::Done, now);
                        } else {
                            rec.stepped = now;
                        }
                        self.redoing = redo;
                    }
                    (Origin::History, Step::Undo, _) => (rec.stepped, self.redoing) = (now, false),
                    _ => rec.stepped = now,
                }
            }
            claim
        });
        self.points.moved(b, signed(text.len()) - signed(b - a));
        let end = claimer.as_ref().map(|r| r.range.end);
        self.restored_by = claimer.as_ref().map(|r| r.id);
        claimer.into_iter().chain(kept).for_each(|r| self.attach(r));
        if let Some(end) = end {
            for &id in pinned.iter().chain(&carried) {
                if self.points.remove(id).is_some() {
                    self.points.insert(id, &(end..end));
                }
            }
        }
        cut.append(&mut displaced);
        cut.sort_by_key(|r| r.id);
        for (rec, was) in restored {
            self.restored.push((rec.id, was));
            self.attach(Box::new(rec));
        }
        (
            claim,
            Context {
                cut,
                enclosing: trackers,
                before,
            },
        )
    }

    fn pick_claimer(
        &self,
        met: &[Box<Record>],
        origin: Origin,
        ab: (usize, usize),
        text: &str,
        (redo, told): (bool, bool),
        rival: Option<(u64, &[u64])>,
    ) -> Option<usize> {
        let acc = |r: &Record| r.accepts(&r.range, origin, ab, text);
        let best = |p: &dyn Fn(&Record) -> bool| {
            (0..met.len())
                .filter(|&i| p(&met[i]) && acc(&met[i]))
                .max_by_key(|&i| {
                    (
                        met[i].due_as(met[i].alt_u, met[i].goes_as(met[i].alt_u, redo) == redo),
                        met[i].id,
                    )
                })
        };
        let oldest = |p: &dyn Fn(&Record) -> bool| {
            (0..met.len())
                .filter(|&i| p(&met[i]) && acc(&met[i]))
                .min_by_key(|&i| met[i].id)
        };
        let next = self.reapplying.front().copied();
        let ours = |r: &Record| r.state == State::Applying || self.reapplying.contains(&r.id);
        let going = || best(&|r| r.goes_as(r.alt_u, redo));
        oldest(&|r| ours(r) && r.in_progress)
            .or_else(|| oldest(&|r| Some(r.id) == next))
            .or_else(|| oldest(&ours))
            .or_else(|| best(&|r| r.in_progress))
            .or_else(|| match rival {
                Some((t, _)) => going().filter(|&i| met[i].due_as(met[i].alt_u, redo) > t),
                None if told => going(),
                None => going().or_else(|| best(&|_| true)),
            })
    }
    pub fn retain_restored(&mut self, valid: impl Fn(&Range<usize>, &str) -> bool) {
        let keeper = self.restored_by.take();
        for (id, was) in std::mem::take(&mut self.restored) {
            if let (Some(r), Some(rg)) = (self.list.get(&id), self.points.get(id))
                && !valid(&rg, &r.content)
                && let Some(mut r) = self.detach(id)
                && let Some(k) = keeper.and_then(|k| self.list.get_mut(&k))
                && k.state != State::Applying
            {
                r.range = was;
                k.cut[usize::from(k.state == State::Done)].push(*r);
            }
        }
    }
    pub fn in_text_order(&self) -> Vec<(Range<usize>, &str)> {
        self.points
            .in_order()
            .filter_map(|(id, r)| Some((r, self.list.get(&id)?.content.as_str())))
            .collect()
    }
    pub fn accept_overlapping(&mut self, range: &Range<usize>, text: &str) -> Vec<Taken> {
        fn nested(r: &mut Record, out: &mut Vec<Taken>) {
            let (slot, gone) = match r.state {
                State::Done => (0, r.before.len()),
                State::Undone => (1, r.after.len()),
                State::Applying => return,
            };
            for k in &mut r.cut[slot] {
                if k.in_progress {
                    continue;
                }
                let taken = std::mem::take(&mut k.m[3]);
                add_pieces(&mut k.m[2], &taken, 0);
                let (s, at) = (k.range.start, k.kept_at);
                let cut = at.max(s) - s..(at + gone).min(k.range.end).max(at.max(s)) - s;
                let all = 0..k.content.len();
                let ours = k.take_ours(&pieces_minus(std::slice::from_ref(&all), &[cut]));
                if !taken.is_empty() || !ours.is_empty() {
                    out.push(Taken(k.id, ours, taken));
                }
                nested(k, out);
            }
        }
        let mut out = vec![];
        for id in self.points.meeting(range.start, range.end) {
            let (Some(at), Some(r)) = (self.points.get(id), self.list.get_mut(&id)) else {
                continue;
            };
            if r.in_progress || r.state == State::Applying {
                continue;
            }
            let ins = range.start.max(at.start)..range.end.min(at.end);
            let ours = if ins.start < ins.end {
                let seg = ins.start - at.start..ins.end - at.start;
                r.take_ours(std::slice::from_ref(&seg))
            } else {
                vec![]
            };
            let back = at.is_empty() && {
                let (p, g) = (at.start - range.start, r.step_texts().1);
                text.get(p..p + g.len()) == Some(g)
                    || p.checked_sub(g.len()).and_then(|q| text.get(q..p)) == Some(g)
            };
            let mut taken = vec![];
            if range.start <= at.start && at.end <= range.end && !back {
                taken = std::mem::take(&mut r.m[3]);
                add_pieces(&mut r.m[2], &taken, 0);
                nested(r, &mut out);
            }
            if !ours.is_empty() || !taken.is_empty() {
                out.push(Taken(id, ours, taken));
            }
        }
        out
    }
    pub fn unaccept(&mut self, taken: &[Taken]) {
        fn undo(r: &mut Record, t: &Taken) {
            let ours: Pieces =
                t.1.iter()
                    .filter(|x| x.end <= r.content.len())
                    .cloned()
                    .collect();
            r.m[0] = pieces_minus(&r.m[0], &ours);
            r.at_step.0 = pieces_minus(&r.at_step.0, &ours);
            r.m[2] = pieces_minus(&r.m[2], &t.2);
            add_pieces(&mut r.m[3], &t.2, 0);
        }
        fn nested(r: &mut Record, by: &BTreeMap<u64, &Taken>) {
            for k in r.cut.iter_mut().flatten() {
                if let Some(t) = by.get(&k.id) {
                    undo(k, t);
                }
                nested(k, by);
            }
        }
        let mut kept = BTreeMap::new();
        for t in taken {
            if let Some(r) = self.list.get_mut(&t.0) {
                undo(r, t);
            } else {
                kept.insert(t.0, t);
            }
        }
        if !kept.is_empty() {
            self.list.values_mut().for_each(|r| nested(r, &kept));
        }
    }
    pub fn placed(&mut self, placed: &Placement, aligned: &Pieces) {
        let p = some_or!(self.placing.take());
        let r = some_or!(self.list.get_mut(&p.0));
        let ins: Pieces = placed.inserted.iter().map(|(x, _)| x.clone()).collect();
        let del: Pieces = placed.deleted.iter().map(|(x, _)| x.clone()).collect();
        if p.3 {
            add_pieces(&mut r.m[0], &ins, p.1);
            add_pieces(&mut r.m[1], &pieces_minus(&p.5, &ins), p.1);
        }
        if p.2 {
            let next = (del.clone(), pieces_minus(aligned, &del));
            if p.4 {
                (r.m[2], r.m[3]) = next;
            } else {
                r.next_m = Some(next);
            }
        }
        if p.4 {
            r.at_step = (r.m[0].clone(), r.m[1].clone());
        }
    }
    pub fn check_costs(&self) -> Result<(), String> {
        let b: usize = self
            .list
            .values()
            .map(|r| cost(&r.content, &r.before, &r.after))
            .sum();
        let t: usize = self
            .list
            .range(self.turn_from..)
            .filter(|(_, r)| r.kind == Kind::Agent)
            .map(|(_, r)| cost(&r.content, &r.before, &r.after))
            .sum();
        ret_if!((self.bytes, self.turn_bytes) == (b, t) => Ok(()));
        Err(format!(
            "costs ({b},{t}) != ({},{})",
            self.bytes, self.turn_bytes
        ))
    }
    pub fn reapply_edits(&mut self, ids: &[u64], current: &str) -> Vec<TextEdit> {
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut edits = vec![];
        for id in ids {
            let (Some(r), Some(range)) = (self.list.get(&id), self.points.get(id)) else {
                continue;
            };
            let ok = matches!(r.kind, Kind::Reject(_))
                && r.state == State::Done
                && !r.in_progress
                && r.content == r.after
                && current.get(range.clone()) == Some(r.content.as_str());
            if ok {
                edits.push((
                    id,
                    TextEdit {
                        range,
                        text: r.before.clone(),
                    },
                ));
            }
        }
        edits.sort_by_key(|(_, e)| std::cmp::Reverse((e.range.start, e.range.end)));
        let mut k = 0;
        while k < edits.len() {
            let at = edits[k].1.range.clone();
            let n = edits[k..].iter().take_while(|(_, e)| e.range == at).count();
            if at.is_empty() && n > 1 {
                let mut grp: Vec<_> = edits.drain(k..k + n).collect();
                let mut after = BTreeMap::new();
                for &(id, _) in &grp {
                    let deps = self.list.get(&id).map_or(vec![], |r| {
                        self.collect_pinned(&r.pinned_end, r.pinned_at, Some(id), &[], |q| {
                            self.points.get(q).as_ref() == Some(&at)
                        })
                    });
                    after.insert(id, deps);
                }
                let mut ord = Vec::with_capacity(n);
                while !grp.is_empty() {
                    let i = (0..grp.len())
                        .find(|&i| {
                            !grp.iter()
                                .any(|(q, _)| after.get(&grp[i].0).is_some_and(|m| m.contains(q)))
                        })
                        .unwrap_or(0);
                    let (id, e) = grp.remove(i);
                    after.remove(&id);
                    ord.push((id, e));
                }
                edits.splice(k..k, ord);
            }
            k += n;
        }
        self.reapplying = edits.iter().map(|(id, _)| *id).collect();
        edits.into_iter().map(|(_, e)| e).collect()
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct IdHash(u64);
impl std::hash::Hasher for IdHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, b: &[u8]) {
        for &x in b {
            self.write_u64(self.0.rotate_left(8) ^ u64::from(x));
        }
    }
    fn write_u64(&mut self, n: u64) {
        let x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = x ^ (x >> 32);
    }
}

#[derive(Clone, Debug, Default)]
struct Chunk(isize, Vec<(isize, u64, usize)>, isize);
impl Chunk {
    fn range(&self, s: &(isize, u64, usize)) -> Range<usize> {
        let st = usize::try_from(s.0 + self.0).unwrap_or(0);
        st..st + s.2
    }
    fn measure(&mut self) {
        self.2 = self
            .1
            .iter()
            .map(|s| s.0 + signed(s.2))
            .max()
            .unwrap_or(isize::MIN);
    }
}

/// Chunked interval index: O(log chunks + CHUNK_MAX) lookup/insert/remove, O(chunks) shift.
#[derive(Clone, Debug, Default)]
struct Points {
    order: Vec<usize>,
    chunks: Vec<Chunk>,
    free: Vec<usize>,
    chunk_of: HashMap<u64, usize, std::hash::BuildHasherDefault<IdHash>>,
    max_len: usize,
}

impl Points {
    fn insert(&mut self, id: u64, r: &Range<usize>) {
        let key = (signed(r.start), id);
        self.max_len = self.max_len.max(r.len());
        if self.order.is_empty() {
            let c = self.alloc(Chunk::default());
            self.order.push(c);
        }
        let last = |c: usize| {
            self.chunks[c]
                .1
                .last()
                .map_or((isize::MIN, 0), |s| (s.0 + self.chunks[c].0, s.1))
        };
        let i = self
            .order
            .partition_point(|&c| last(c) < key)
            .min(self.order.len() - 1);
        let c = self.order[i];
        let ch = &mut self.chunks[c];
        let k = ch.1.partition_point(|s| (s.0 + ch.0, s.1) < key);
        let span = (key.0 - ch.0, id, r.len());
        ch.1.insert(k, span);
        if ch.1.len() == 1 || span.0 + signed(span.2) > ch.2 {
            ch.2 = span.0 + signed(span.2);
        }
        self.chunk_of.insert(id, c);
        if self.chunks[c].1.len() > CHUNK_MAX {
            let ch = &mut self.chunks[c];
            let mut half = Chunk(ch.0, ch.1.split_off(ch.1.len() / 2), 0);
            ch.measure();
            half.measure();
            let h = self.alloc(half);
            for s in &self.chunks[h].1 {
                self.chunk_of.insert(s.1, h);
            }
            self.order.insert(i + 1, h);
        }
    }
    fn remove(&mut self, id: u64) -> Option<Range<usize>> {
        let c = self.chunk_of.remove(&id)?;
        let ch = &mut self.chunks[c];
        let span = ch.1.remove(ch.1.iter().position(|s| s.1 == id)?);
        if span.0 + signed(span.2) >= ch.2 {
            ch.measure();
        }
        let range = ch.range(&span);
        if self.chunks[c].1.is_empty()
            && let Some(i) = self.order.iter().position(|&x| x == c)
        {
            self.order.remove(i);
            self.chunks[c] = Chunk::default();
            self.free.push(c);
        }
        if self.chunk_of.is_empty() {
            *self = Self::default();
        } else if self.chunk_of.len() < self.chunk_of.capacity() / 4 {
            self.chunk_of.shrink_to_fit();
        }
        Some(range)
    }
    fn get(&self, id: u64) -> Option<Range<usize>> {
        let ch = &self.chunks[*self.chunk_of.get(&id)?];
        ch.1.iter().find(|s| s.1 == id).map(|s| ch.range(s))
    }
    fn meeting(&self, a: usize, b: usize) -> Vec<u64> {
        ret_if!(self.order.is_empty() => vec![]);
        let (a, b, mut ids) = (signed(a), signed(b), vec![]);
        let last0 = |c: usize| {
            self.chunks[c]
                .1
                .last()
                .map_or(isize::MIN, |s| s.0 + self.chunks[c].0)
        };
        let from = self
            .order
            .partition_point(|&c| last0(c) < a - signed(self.max_len));
        for &c in &self.order[from..] {
            let ch = &self.chunks[c];
            if ch.1.first().map_or(isize::MAX, |s| s.0 + ch.0) > b {
                break;
            }
            if ch.2 + ch.0 < a {
                continue;
            }
            let (la, lb) = (a - ch.0, b - ch.0);
            ids.extend(
                ch.1.iter()
                    .take_while(|s| s.0 <= lb)
                    .filter(|s| s.0 + signed(s.2) >= la)
                    .map(|s| s.1),
            );
        }
        if ids.len() > 1 {
            ids.sort_unstable();
            ids.dedup();
        }
        ids
    }
    fn moved(&mut self, after: usize, delta: isize) {
        ret_if!(delta == 0 || self.order.is_empty());
        let after = signed(after);
        let last0 = |c: usize| {
            self.chunks[c]
                .1
                .last()
                .map_or(isize::MIN, |s| s.0 + self.chunks[c].0)
        };
        let i = self.order.partition_point(|&c| last0(c) <= after);
        let &c = some_or!(self.order.get(i));
        let ch = &mut self.chunks[c];
        let k = ch.1.partition_point(|s| s.0 + ch.0 <= after);
        let whole = if k == 0 {
            i
        } else {
            ch.1[k..].iter_mut().for_each(|s| s.0 += delta);
            ch.measure();
            i + 1
        };
        for &cid in &self.order[whole..] {
            self.chunks[cid].0 += delta;
        }
    }
    fn alloc(&mut self, ch: Chunk) -> usize {
        if let Some(c) = self.free.pop() {
            self.chunks[c] = ch;
            c
        } else {
            self.chunks.push(ch);
            self.chunks.len() - 1
        }
    }
    fn in_order(&self) -> impl Iterator<Item = (u64, Range<usize>)> + '_ {
        self.order.iter().flat_map(move |&c| {
            self.chunks[c]
                .1
                .iter()
                .map(move |s| (s.1, self.chunks[c].range(s)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agents(r: &Records) -> usize {
        r.list.values().filter(|r| r.kind == Kind::Agent).count()
    }
    fn pa(r: &mut Records, rg: Range<usize>, s: &str, t: u32) {
        r.push_agent(
            rg,
            ("".into(), s.into()),
            Context::default(),
            Some(t),
            vec![],
        );
    }

    #[test]
    fn caps_closed_remap_and_points() {
        let reopen = Reopen(0, 0, false);
        let mut r = Records::default();
        r.begin_decision();
        let rejs: Vec<u64> = (0..600)
            .map(|i| r.push_reject(i * 4..i * 4 + 1, "x".into(), "y".into(), reopen))
            .collect();
        let turn = usize::try_from(MAX_TURN_RECORDS).unwrap();
        (0..turn + 100).for_each(|i| pa(&mut r, 10_000 + i * 4..10_001 + i * 4, "a", 1));
        assert!(rejs.iter().all(|&id| r.contains(id)) && agents(&r) == turn);
        (0..20).for_each(|i| {
            let p = 10_000 + (turn + 100 + i) * 4;
            pa(&mut r, p..p + 1, "a", 2);
        });
        assert!(rejs.iter().all(|&id| r.contains(id)) && agents(&r) == turn - 20 * 64 + 20);

        let (mut r, big) = (Records::default(), "a".repeat(128 << 10));
        (0..100).for_each(|i| pa(&mut r, 10_000 + i * 4..10_001 + i * 4, "a", 1));
        let first = r.next_id;
        for i in 0..200 {
            let at = 1_000_000 + i * (big.len() + 1);
            pa(&mut r, at..at + big.len(), &big, 2);
            r.check_costs().unwrap();
        }
        let fit = MAX_RECORD_BYTES / cost(&big, "", &big);
        assert!(r.held().1 <= MAX_RECORD_BYTES && (r.held().0, agents(&r)) == (fit, fit));
        assert!((first + 200 - fit as u64..first + 200).all(|id| r.contains(id)));

        let mut r = Records::default();
        pa(&mut r, 10..11, "a", 1);
        r.begin_decision();
        let rej = r.push_reject(5..20, "0123456789abcde".into(), "xy".into(), reopen);
        let c0 = r.observe((5, 20), "xy", Origin::Review, true, None).0;
        assert!(c0.is_some_and(|c| c.done && c.step == Step::Apply));
        pa(&mut r, 30..31, "b", 1);
        r.set_closed(true);
        r.check_costs().unwrap();
        assert!(r.list.len() == 1 && r.list[&rej].cut[0].is_empty());
        pa(&mut r, 40..41, "c", 1);
        assert_eq!(r.held().0, 1);
        let cur = format!("{}xy{}", "_".repeat(5), "_".repeat(30));
        let e = &r.reapply_edits(&[rej], &cur)[0];
        let cl = r
            .observe(
                (e.range.start, e.range.end),
                &e.text,
                Origin::Review,
                true,
                None,
            )
            .0;
        assert!(cl.is_some_and(|c| c.done && c.step == Step::Undo) && r.held() == (0, 0));
        r.set_closed(false);
        pa(&mut r, 50..51, "d", 1);
        assert_eq!(agents(&r), 1);

        let mut r = Records::default();
        (0..600).for_each(|i| pa(&mut r, 10_000 + i * 4..10_001 + i * 4, "a", 3));
        r.remap_turns(&mut |t| t + 10);
        (600..620).for_each(|i| pa(&mut r, 10_000 + i * 4..10_001 + i * 4, "a", 13));
        assert!(agents(&r) == 620 && r.list.values().all(|x| x.turn == Some(13)));

        let rng = |s: &mut u64, n: usize| {
            *s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            usize::try_from(*s >> 33).unwrap() % n.max(1)
        };
        let mut seed = 7u64;
        for (count, rounds) in [(200, 300), (2000, 300)] {
            let (mut pts, mut map, mut len, mut nid) =
                (Points::default(), BTreeMap::new(), count * 5, 0u64);
            for round in 0..rounds {
                let keep = match round % 100 {
                    25 | 75 => count / 10,
                    50 => 0,
                    _ => map.len() - rng(&mut seed, 2).min(map.len()),
                };
                while map.len() > keep {
                    let id = *map.keys().nth(rng(&mut seed, map.len())).unwrap();
                    assert_eq!(pts.remove(id), map.remove(&id));
                }
                while map.len() < count {
                    let at = rng(&mut seed, len);
                    let cap = [30, len / 8][(rng(&mut seed, 100) == 0) as usize];
                    let r = at..at + rng(&mut seed, cap).min(len - at);
                    pts.insert(nid, &r);
                    map.insert(nid, r);
                    nid += 1;
                }
                let a = rng(&mut seed, len);
                let b = (a + rng(&mut seed, 20)).min(len);
                let exp: Vec<u64> = map
                    .iter()
                    .filter(|(_, r)| r.start <= b && a <= r.end)
                    .map(|(&id, _)| id)
                    .collect();
                assert_eq!(pts.meeting(a, b), exp);
                let n = rng(&mut seed, 25);
                for &id in &exp {
                    pts.remove(id);
                }
                pts.moved(b, n as isize - (b - a) as isize);
                map.values_mut()
                    .filter(|r| r.start > b)
                    .for_each(|r| *r = r.start + n - (b - a)..r.end + n - (b - a));
                len = len + n - (b - a);
                for &id in &exp {
                    let r = map.get_mut(&id).unwrap();
                    *r = r.start.min(len)..r.end.min(len);
                    pts.insert(id, r);
                }
                assert!(map.iter().all(|(&id, r)| pts.get(id).as_ref() == Some(r)));
            }
            for id in map.into_keys() {
                pts.remove(id);
            }
            assert!(pts.chunks.is_empty() && pts.chunk_of.capacity() == 0);
        }
    }
}
