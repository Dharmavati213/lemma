//! Inline review overlay: shared spacing tags, cached phantom layouts, painting, and action bars.

use crate::document::{DocRef, Document, ObserverId};
use crate::editor::{TexView, highlight, remove_spacing_tag, remove_tag_everywhere, rgba_u8};
use crate::review_ui::{self, Decision};
use crate::ui::{SignalGroup, install_css_once};
use crate::weak_cb;
use gtk::{gdk, graphene, gsk, prelude::*};
use lemma_core::LineIndex;
use lemma_review::{Hunk, HunkId, Side};
use lemma_syntax::Context;
use sourceview5::prelude::*;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::{Rc, Weak};

pub const BAR_POOL: usize = 8;
const PHANTOM_MAX_LINES: usize = 500;
const PHANTOM_HEAD: usize = 300;
const PHANTOM_TAIL: usize = 100;
const PHANTOM_CHUNK_LINES: usize = 50;
const MAX_EDIT_SPANS: usize = 128;

pub type DecideFn = Box<dyn Fn(HunkId, Decision)>;

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    Above(u32),
    Below(u32),
    Top,
}

#[derive(Clone, Debug, PartialEq)]
#[rustfmt::skip]
pub struct Block {
    pub id: HunkId, pub index: usize, pub count: usize, pub anchor: Anchor, pub lines: Range<u32>,
    pub deleted: i32, pub has_old: bool, pub old_lines: u32, pub touched: bool, pub offset: i32, pub group: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct Group(Anchor, i32, Range<usize>);
#[rustfmt::skip]
impl Group {
    fn line(&self) -> Option<u32> { match self.0 { Anchor::Above(l) | Anchor::Below(l) => Some(l), Anchor::Top => None } }
}

#[derive(Clone, Debug, Default, PartialEq)]
#[rustfmt::skip]
struct Plan { blocks: Vec<Block>, groups: Vec<Group>, added: Vec<Range<u32>>, words: Vec<(u32, Range<u32>)>, header: i32, wrap: Option<i32> }

struct SpaceTag(gtk::TextTag, bool, i32, Vec<Range<usize>>);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Changed(usize, usize, usize);
#[derive(Debug, Default)]
struct Edits {
    spans: Vec<Changed>,
    lost: bool,
}
#[rustfmt::skip]
impl Edits {
    fn is_empty(&self) -> bool { self.spans.is_empty() && !self.lost }
    fn record(&mut self, range: Range<usize>, inserted: usize) {
        if self.lost || (range.is_empty() && inserted == 0) { return; }
        let first = self.spans.partition_point(|s| s.0 + s.1 < range.start);
        let met = self.spans[first..].iter().take_while(|s| s.0 <= range.end).count();
        let (mut start, mut end, mut grown) = (range.start, range.end, 0);
        for s in &self.spans[first..first + met] {
            start = start.min(s.0); end = end.max(s.0 + s.1); grown += signed(s.1) - signed(s.2);
        }
        let delta = signed(inserted) - signed(range.len());
        let m = Changed(start, shifted(end - start, delta), shifted(end - start, -grown));
        self.spans.splice(first..first + met, [m]);
        for s in &mut self.spans[first + 1..] { s.0 = shifted(s.0, delta); }
        if self.spans.len() > MAX_EDIT_SPANS { self.spans.clear(); self.lost = true; }
    }
}

#[rustfmt::skip]
struct Phantom {
    old_text: String, words: Vec<(u32, Range<u32>)>, wrap: Option<i32>, dark: bool,
    context: Option<Context>, chunks: Vec<(i32, i32, pango::Layout)>, height: i32,
}

#[rustfmt::skip]
struct ReviewBar {
    root: gtk::Box, edited: gtk::Label, accept: gtk::Button, reject: gtk::Button,
    accept_key: gtk::Label, reject_key: gtk::Label, position: gtk::Label,
    hunk: Cell<Option<HunkId>>, at: Cell<Option<(i32, i32)>>,
}

struct HiddenLabelCache {
    serial: u32,
    attrs: pango::AttrList,
    layouts: HashMap<u32, pango::Layout>,
}
#[rustfmt::skip]
impl Default for HiddenLabelCache {
    fn default() -> Self {
        let attrs = pango::AttrList::new();
        attrs.insert(pango::AttrFloat::new_scale(0.8));
        attrs.insert(pango::AttrInt::new_style(pango::Style::Italic));
        Self { serial: 0, attrs, layouts: HashMap::new() }
    }
}
#[rustfmt::skip]
impl HiddenLabelCache {
    fn get(&mut self, view: &TexView, lines: u32) -> pango::Layout {
        let serial = view.pango_context().serial();
        if self.serial != serial { self.serial = serial; self.layouts.clear(); }
        if let Some(l) = self.layouts.get(&lines) { return l.clone(); }
        if self.layouts.len() >= 128 { self.layouts.clear(); }
        let text = if lines == 1 { "−1 line hidden".into() } else { format!("−{lines} lines hidden") };
        let l = view.create_pango_layout(Some(&text));
        l.set_attributes(Some(&self.attrs));
        self.layouts.insert(lines, l.clone());
        l
    }
}

#[derive(Default)]
#[rustfmt::skip]
struct ReviewState {
    added_ranges: Vec<Range<usize>>, word_ranges: Vec<Range<usize>>, anchors: Vec<SpaceTag>, edits: Edits,
    plan: Plan, block_of: Option<HashMap<HunkId, usize>>, phantoms: HashMap<u64, Vec<Rc<Phantom>>>,
    phantom_of: HashMap<HunkId, Rc<Phantom>>, hidden_labels: HiddenLabelCache,
    bar_height: Option<(i32, bool, i32)>, reading: bool, cursor_hunk: Option<HunkId>,
    plan_version: Option<u64>, palette: Option<Palette>, observers: Vec<ObserverId>, signals: SignalGroup,
}

#[rustfmt::skip]
pub struct ViewReview {
    view: glib::WeakRef<TexView>, doc: Weak<Document>, buffer: sourceview5::Buffer,
    added: gtk::TextTag, word: gtk::TextTag, bars: Vec<ReviewBar>,
    applying: Cell<bool>, tags_unsure: Cell<bool>, relayout_queued: Cell<bool>,
    base_top_margin: i32, decide: DecideFn, st: RefCell<ReviewState>,
}

#[rustfmt::skip]
impl ViewReview {
    pub fn attach(view: &TexView, doc: &DocRef, buf: &sourceview5::Buffer, decide: DecideFn) -> Rc<Self> {
        let tt = buf.tag_table();
        let tag = |name| tt.lookup(name).unwrap_or_else(|| { let t = gtk::TextTag::new(Some(name)); tt.add(&t); t });
        let (added, word) = (tag("lemma-review-added"), tag("lemma-review-added-word"));
        let review = Rc::new_cyclic(|weak: &Weak<Self>| Self {
            view: view.downgrade(), doc: Rc::downgrade(doc), buffer: buf.clone(), added, word,
            bars: (0..BAR_POOL).map(|i| ReviewBar::new(weak, i)).collect(),
            applying: Cell::new(false), tags_unsure: Cell::new(true), relayout_queued: Cell::new(false),
            base_top_margin: view.top_margin(), decide, st: RefCell::default(),
        });
        review.bars.iter().for_each(|b| view.add_overlay(&b.root, 0, 0));
        review.connect(view, doc);
        view.set_review_state(Some(review.clone()));
        review.update_tag_colors();
        review.sync();
        review
    }
    fn connect(self: &Rc<Self>, view: &TexView, doc: &DocRef) {
        let observers = vec![
            doc.connect_hunks_changed(weak_cb!(self, |r| r.sync())),
            doc.connect_edit(weak_cb!(self, |r, _, e, _| r.st.borrow_mut().edits.record(e.range.clone(), e.text.len()))),
        ];
        let mut sigs = SignalGroup::new();
        for a in [view.vadjustment(), view.hadjustment()].into_iter().flatten() {
            let (i1, i2) = (a.connect_value_changed(weak_cb!(self, |r, _| r.queue_relayout())), a.connect_changed(weak_cb!(self, |r, _| r.queue_relayout())));
            sigs.push(&a, i1); sigs.push(&a, i2);
        }
        let b = &self.buffer;
        let i1 = b.connect_cursor_position_notify(weak_cb!(self, |r, _| r.update_cursor_hunk()));
        let i2 = b.connect_apply_tag(weak_cb!(self, |r, _, t, _, _| if !r.applying.get() && r.is_own_tag(t) { r.tags_unsure.set(true); }));
        let i3 = b.connect_style_scheme_notify(weak_cb!(self, |r, _| r.on_theme_changed()));
        for id in [i1, i2, i3] { sigs.push(b, id); }
        let sm = adw::StyleManager::default();
        let i4 = sm.connect_dark_notify(weak_cb!(self, |r, _| r.on_theme_changed()));
        let i5 = sm.connect_accent_color_notify(weak_cb!(self, |r, _| { r.st.borrow_mut().palette = None; if let Some(v) = r.view.upgrade() { v.queue_draw(); } }));
        sigs.push(&sm, i4); sigs.push(&sm, i5);
        let mut s = self.st.borrow_mut();
        (s.observers, s.signals) = (observers, sigs);
    }
    fn on_theme_changed(&self) {
        { let mut s = self.st.borrow_mut(); s.palette = None; s.phantoms.clear(); s.phantom_of.clear(); }
        self.update_tag_colors(); self.sync();
    }
    pub fn detach(&self) {
        let mut s = std::mem::take(&mut *self.st.borrow_mut());
        if let Some(d) = self.doc.upgrade() { s.observers.into_iter().for_each(|id| d.disconnect(id)); }
        s.signals.clear();
        remove_tag_everywhere(&self.buffer, &self.added); remove_tag_everywhere(&self.buffer, &self.word);
        s.anchors.into_iter().rev().for_each(|a| remove_spacing_tag(&self.buffer, &a.0));
        self.tags_unsure.set(true);
        if let Some(v) = self.view.upgrade() {
            let parent = Some(v.clone().upcast::<gtk::Widget>());
            self.bars.iter().filter(|b| b.root.parent() == parent).for_each(|b| v.remove(&b.root));
            v.set_top_margin(self.base_top_margin); v.set_review_state(None);
        }
    }
    pub fn phantom_layouts(&self, id: HunkId) -> Vec<pango::Layout> {
        self.st.borrow().phantom_of.get(&id).map_or_else(Vec::new, |p| p.chunks.iter().map(|(_, _, l)| l.clone()).collect())
    }
    pub fn phantom_origin(&self) -> Option<i32> { self.view.upgrade().map(|v| v.left_margin()) }
    pub fn set_reading(&self, on: bool) { if std::mem::replace(&mut self.st.borrow_mut().reading, on) != on { self.sync(); } }
    pub fn reading(&self) -> bool { self.st.borrow().reading }
    pub fn blocks(&self) -> Vec<Block> { self.st.borrow().plan.blocks.clone() }
    pub fn header_height(&self) -> i32 { self.st.borrow().plan.header }
    pub fn bar_widgets(&self) -> Vec<gtk::Widget> { self.bars.iter().map(|b| b.root.clone().upcast()).collect() }
    pub fn is_empty(&self) -> bool { self.st.borrow().plan.blocks.is_empty() }
    pub fn cursor_hunk(&self) -> Option<HunkId> { self.st.borrow().cursor_hunk }
    pub fn relayout_pending(&self) -> bool { self.relayout_queued.get() }
    pub fn visible_bars(&self) -> Vec<(HunkId, gdk::Rectangle)> {
        self.bars.iter().filter(|b| b.root.is_visible()).filter_map(|b| {
            let (id, (x, y), (w, h)) = (b.hunk.get()?, b.at.get()?, b.size());
            Some((id, gdk::Rectangle::new(x, y, w, h)))
        }).collect()
    }
    pub fn set_shortcuts(&self, accept: Option<&str>, reject: Option<&str>) {
        self.bars.iter().for_each(|b| b.set_shortcuts(accept, reject));
        self.st.borrow_mut().bar_height = None; self.sync();
    }
    pub fn band_tops(&self) -> Vec<(HunkId, i32)> {
        let (Some(v), Some(doc)) = (self.view.upgrade(), self.doc.upgrade()) else { return Vec::new() };
        let (mut s, vis) = (self.st.borrow_mut(), v.visible_rect());
        self.tops_locked(&mut s, &v, &doc, vis.y(), vis.y() + vis.height()).into_iter()
            .flat_map(|(g, top)| s.plan.blocks[s.plan.groups[g].2.clone()].iter().map(move |b| (b.id, top + b.offset))).collect()
    }
    pub fn hunks_at_line(&self, line: u32) -> Vec<HunkId> {
        let Some(doc) = self.doc.upgrade() else { return Vec::new() };
        let mut s = self.st.borrow_mut();
        self.groups_on(&mut s, &doc, line..line + 1).into_iter()
            .flat_map(|(g, _)| s.plan.blocks[s.plan.groups[g].2.clone()].iter().map(|b| b.id)).collect()
    }
    pub fn sync(&self) {
        let (Some(view), Some(doc)) = (self.view.upgrade(), self.doc.upgrade()) else { return };
        let new_top = {
            let mut s = self.st.borrow_mut();
            let plan = match doc.review.borrow().as_ref() {
                Some(r) if !r.hunks().is_empty() => self.plan_for(&mut s, &view, &doc, r.hunks()),
                _ => { s.phantom_of.clear(); Plan::default() }
            };
            let used: HashSet<*const Phantom> = s.phantom_of.values().map(Rc::as_ptr).collect();
            s.phantoms.retain(|_, ls| { ls.retain(|p| used.contains(&Rc::as_ptr(p))); !ls.is_empty() });
            let top = if self.tags_unsure.get() || !s.edits.is_empty() || s.plan != plan {
                let top = self.apply(&mut s, &doc, &plan);
                s.plan = plan; s.block_of = None; Some(top)
            } else { None };
            s.plan_version = Some(doc.version());
            top
        };
        if let Some(top) = new_top { view.set_top_margin(self.base_top_margin + top); }
        self.update_cursor_hunk();
        view.queue_draw();
        sourceview5::prelude::ViewExt::gutter(&view, gtk::TextWindowType::Left).queue_draw();
        self.queue_relayout();
    }
    fn plan_for(&self, s: &mut ReviewState, view: &TexView, doc: &Document, hunks: &[Hunk]) -> Plan {
        let (line, rooted) = (view.create_pango_layout(Some("Xg")).pixel_size().1.max(1), view.root().is_some());
        let bar = match s.bar_height {
            Some((l, r, h)) if l == line && r == rooted => h,
            _ => { let h = self.bars.first().map_or(0, ReviewBar::measured_height); s.bar_height = Some((line, rooted, h)); h }
        };
        let header = ((f64::from(line) * 0.9).round() as i32).max(bar + 4);
        let (wrap, dark, reading, index) = (wrap_width(view), self.palette(s, Some(view)).dark, s.reading, doc.line_index());
        let (mut plan, mut phantom_of) = (Plan { header, wrap, ..Plan::default() }, HashMap::new());
        for (i, h) in hunks.iter().enumerate() {
            let (anchor, has_old) = (anchor_of(h, &index), !h.old_text.is_empty());
            let deleted = if reading || !has_old { 0 } else {
                let p = self.phantom(s, view, h, wrap, dark); let ph = p.height; phantom_of.insert(h.id, p); ph
            };
            let space = header + deleted;
            let (group, offset) = match plan.groups.last_mut() {
                Some(g) if g.0 == anchor => { let off = g.1; g.1 += space; g.2.end = i + 1; (plan.groups.len() - 1, off) }
                _ => { plan.groups.push(Group(anchor, space, i..i + 1)); (plan.groups.len() - 1, 0) }
            };
            plan.blocks.push(Block {
                id: h.id, index: i, count: hunks.len(), anchor, lines: h.cur_lines.clone(),
                deleted, has_old, old_lines: h.base_lines.len() as u32, touched: h.user_touched, offset, group,
            });
            if !h.cur_lines.is_empty() { plan.added.push(h.cur_lines.clone()); }
            for w in h.words.iter().filter(|w| w.side == Side::New) { plan.words.push((h.cur_lines.start + w.line, w.bytes.clone())); }
        }
        s.phantom_of = phantom_of;
        plan
    }
    fn apply(&self, s: &mut ReviewState, doc: &Document, plan: &Plan) -> i32 {
        self.applying.set(true);
        let (index, text) = (doc.line_index(), (!doc.gtk_lines_match()).then(|| crate::document::buffer_text(&self.buffer)));
        let line_count = index.line_count();
        let added = joined(plan.added.iter().map(|l| index.line_start(l.start)..line_end(&index, l.end)));
        let words = joined(plan.words.iter().filter(|(l, _)| *l < line_count).map(|(l, b)| {
            let base = index.line_start(*l); base + b.start as usize..base + b.end as usize
        }));
        let (mut top, mut lines) = (0, Vec::new());
        for g in &plan.groups {
            match g.0 {
                Anchor::Above(l) | Anchor::Below(l) if l < line_count => {
                    let below = matches!(g.0, Anchor::Below(_));
                    let mut r = index.line_start(l)..line_end(&index, l + 1);
                    if let Some(t) = &text { r = gtk_line_part(t, r, below); }
                    lines.push(((below, g.1), r));
                }
                Anchor::Top => top += g.1,
                _ => {}
            }
        }
        drop(index);
        lines.sort_by_key(|&(sp, _)| sp);
        let edits = std::mem::take(&mut s.edits);
        let edits = (!self.tags_unsure.get() && !edits.lost).then_some(&edits.spans[..]);
        let mut exact = self.retag(doc, &self.added, false, &mut s.added_ranges, added, edits)
            & self.retag(doc, &self.word, false, &mut s.word_ranges, words, edits);
        let table = self.buffer.tag_table();
        for ch in lines.chunk_by(|a, b| a.0 == b.0) {
            let (below, space) = ch[0].0;
            if !s.anchors.iter().any(|a| a.1 == below && a.2 == space) {
                let tag = gtk::TextTag::new(None);
                if below { tag.set_pixels_below_lines(space); } else { tag.set_pixels_above_lines(space); }
                table.add(&tag); tag.set_priority(table.size() - 1);
                s.anchors.push(SpaceTag(tag, below, space, Vec::new()));
            }
        }
        for a in &mut s.anchors {
            let first = lines.partition_point(|&(sp, _)| sp < (a.1, a.2));
            let want = joined(lines[first..].iter().take_while(|&&(sp, _)| sp == (a.1, a.2)).map(|(_, r)| r.clone()));
            exact &= self.retag(doc, &a.0, true, &mut a.3, want, edits);
        }
        for i in (0..s.anchors.len()).rev() {
            if s.anchors[i].3.is_empty() { remove_spacing_tag(&self.buffer, &s.anchors.remove(i).0); }
        }
        let (size, ours) = (table.size(), i32::try_from(s.anchors.len()).unwrap_or(i32::MAX));
        if s.anchors.iter().any(|a| a.0.priority() < size - ours) { s.anchors.iter().for_each(|a| a.0.set_priority(size - 1)); }
        self.applying.set(false); self.tags_unsure.set(!exact); top
    }
    fn retag(&self, doc: &Document, tag: &gtk::TextTag, sizes: bool, applied: &mut Vec<Range<usize>>, want: Vec<Range<usize>>, edits: Option<&[Changed]>) -> bool {
        let have = match edits {
            Some(spans) => {
                let (mut have, unsure) = follow(applied, spans);
                if !unsure.is_empty() {
                    unsure.into_iter().for_each(|reg| have.extend(tag_ranges(doc, tag, reg)));
                    have = joined(have.into_iter());
                }
                have
            }
            None => tag_ranges(doc, tag, 0..doc.line_index().text_len()),
        };
        let (mut exact, at) = (true, |r: &Range<usize>| Some((doc.iter_at_byte(r.start)?, doc.iter_at_byte(r.end)?)));
        let mut untag = difference(&have, &want);
        if !sizes { untag = joined_outside(untag, &want); }
        for r in untag { match at(&r) { Some((s, e)) => self.buffer.remove_tag(tag, &s, &e), None => exact = false } }
        for r in difference(&want, &have) { match at(&r) { Some((s, e)) => self.buffer.apply_tag(tag, &s, &e), None => exact = false } }
        *applied = want; exact
    }
    fn is_own_tag(&self, tag: &gtk::TextTag) -> bool {
        *tag == self.added || *tag == self.word
            || ((tag.is_pixels_above_lines_set() || tag.is_pixels_below_lines_set()) && self.st.borrow().anchors.iter().any(|a| a.0 == *tag))
    }
    fn palette(&self, s: &mut ReviewState, view: Option<&TexView>) -> Palette { *s.palette.get_or_insert_with(|| Palette::new(view, &self.buffer)) }
    fn update_tag_colors(&self) {
        let mut s = self.st.borrow_mut(); s.palette = None;
        let p = self.palette(&mut s, self.view.upgrade().as_ref());
        self.added.set_paragraph_background_rgba(Some(&p.added));
        self.word.set_background_rgba(Some(&p.added_word));
    }
    fn phantom(&self, s: &mut ReviewState, view: &TexView, hunk: &Hunk, wrap: Option<i32>, dark: bool) -> Rc<Phantom> {
        let (words, context) = (old_words(hunk), highlight::phantom_context(view, hunk.cur_lines.start));
        let mut h = DefaultHasher::new(); (&hunk.old_text, wrap, dark).hash(&mut h);
        let key = h.finish();
        if let Some(p) = s.phantoms.get(&key).and_then(|ls| ls.iter().find(|p| {
            p.wrap == wrap && p.dark == dark && p.old_text.len() == hunk.old_text.len()
                && p.words == words && p.context == context && p.old_text == hunk.old_text
        })) { return p.clone(); }
        let syn = context.as_ref().map(|c| highlight::phantom_syntax(view, &hunk.old_text, c));
        let chunks = phantom_chunks(view, &hunk.old_text, &words, wrap, dark, syn.as_ref());
        let height = chunks.last().map_or(0, |(y, h, _)| y + h);
        let p = Rc::new(Phantom { old_text: hunk.old_text.clone(), words, wrap, dark, context, chunks, height });
        s.phantoms.entry(key).or_default().push(p.clone()); p
    }
    fn update_cursor_hunk(&self) {
        let Some(doc) = self.doc.upgrade() else { return };
        let off = doc.byte_offset(&self.buffer.iter_at_mark(&self.buffer.get_insert()));
        let id = review_ui::hunk_for_line(&doc, doc.line_index().line_of(off));
        if std::mem::replace(&mut self.st.borrow_mut().cursor_hunk, id) != id && let Some(v) = self.view.upgrade() { v.queue_draw(); }
    }
    fn groups_on(&self, s: &mut ReviewState, doc: &Document, lines: Range<u32>) -> Vec<(usize, u32)> {
        if s.plan_version == Some(doc.version()) {
            let first = s.plan.groups.partition_point(|g| g.line().is_none_or(|l| l < lines.start));
            return s.plan.groups[first..].iter().map_while(|g| g.line().filter(|l| *l < lines.end))
                .enumerate().map(|(k, l)| (first + k, l)).collect();
        }
        let rev = doc.review.borrow();
        let Some(rev) = rev.as_ref() else { return Vec::new() };
        let block_of = s.block_of.get_or_insert_with(|| s.plan.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect());
        let (idx, hunks) = (doc.line_index(), rev.hunks());
        let first = hunks.partition_point(|h| h.cur_lines.end.max(h.cur_lines.start + 1) <= lines.start);
        let mut out: Vec<(usize, u32)> = Vec::new();
        for h in hunks[first..].iter().take_while(|h| h.cur_lines.start <= lines.end) {
            let Some(&bi) = block_of.get(&h.id) else { continue };
            let g = s.plan.blocks[bi].group;
            if out.last().is_some_and(|&(pg, _)| pg == g) { continue; }
            let below = matches!(s.plan.groups[g].0, Anchor::Below(_));
            if let Some(l) = moved_anchor(&s.anchors, doc, &idx, &s.plan.groups[g], h)
                && lines.contains(&l)
                && !out.iter().any(|&(pg, pl)| pl == l && matches!(s.plan.groups[pg].0, Anchor::Below(_)) == below)
            { out.push((g, l)); }
        }
        out
    }
    fn tops_locked(&self, s: &mut ReviewState, view: &TexView, doc: &Document, y0: i32, y1: i32) -> Vec<(usize, i32)> {
        let mut tops = Vec::new();
        if let Some(g) = s.plan.groups.first().filter(|g| g.0 == Anchor::Top) {
            tops.push((0, view.line_yrange(&self.buffer.start_iter()).0 - g.1));
        }
        let line_at = |y| doc.line_index().line_of(doc.byte_offset(&view.line_at_y(y).0));
        let groups = self.groups_on(s, doc, line_at(y0).saturating_sub(1)..line_at(y1) + 2);
        let idx = doc.line_index();
        for (g, l) in groups {
            let grp = &s.plan.groups[g];
            let top = match grp.0 {
                Anchor::Below(_) => last_gtk_line(doc, &idx, l).map(|it| { let (y, h) = view.line_yrange(&it); y + h - grp.1 }),
                _ => doc.iter_at_byte(idx.line_start(l)).map(|it| view.line_yrange(&it).0),
            };
            if let Some(top) = top { tops.push((g, top)); }
        }
        tops
    }
    fn paint(&self, view: &TexView, snap: &gtk::Snapshot) {
        let Some(doc) = self.doc.upgrade() else { return };
        let rev = doc.review.borrow();
        let Some(rev) = rev.as_ref() else { return };
        let mut s = self.st.borrow_mut();
        if s.plan.blocks.is_empty() { return; }
        let (vis, pal) = (view.visible_rect(), self.palette(&mut s, Some(view)));
        let (vis_top, vis_bot) = (vis.y(), vis.y() + vis.height());
        let tops = self.tops_locked(&mut s, view, &doc, vis_top, vis_bot);
        let (x, w, tx, hdr) = (vis.x() as f32, (vis.width() - view.right_margin()).max(0) as f32, view.left_margin() as f32, s.plan.header);
        let (cur_id, reading, wrap, mut cursor_vis) = (s.cursor_hunk, s.reading, s.plan.wrap, None);
        let vis_blocks: Vec<_> = tops.iter().flat_map(|&(g, t)| s.plan.groups[g].2.clone().map(move |bi| (bi, t))).collect();
        for (bi, top) in vis_blocks {
            let b = &s.plan.blocks[bi];
            let (id, off, del, has_old, old_lines) = (b.id, b.offset, b.deleted, b.has_old, b.old_lines);
            if cur_id == Some(id) { cursor_vis = Some((bi, top)); }
            let by = top + off;
            if by > vis_bot || by + hdr + del < vis_top { continue; }
            let band = rect(x, by as f32, w, hdr as f32);
            snap.append_color(&pal.base, &band); snap.append_color(&pal.band, &band);
            snap.append_color(&pal.rule, &rect(x, (by + hdr) as f32 - 1.0, w, 1.0));
            if has_old && reading {
                let lbl = s.hidden_labels.get(view, old_lines);
                draw_layout(snap, &lbl, tx, (by + (hdr - lbl.pixel_size().1) / 2) as f32, &pal.deleted_fg);
            }
            if del == 0 { continue; }
            let ph = match s.phantom_of.get(&id).filter(|p| p.dark == pal.dark) {
                Some(p) => p.clone(),
                None => match rev.hunk(id) { Some(h) => self.phantom(&mut s, view, h, wrap, pal.dark), None => continue },
            };
            let area = rect(x, (by + hdr) as f32, w, del as f32);
            snap.append_color(&pal.base, &area); snap.append_color(&pal.deleted_bg, &area); snap.push_clip(&area);
            for (y, h, layout) in &ph.chunks {
                let cy = by + hdr + y;
                if cy <= vis_bot && cy + h >= vis_top { draw_layout(snap, layout, tx, cy as f32, &pal.deleted_fg); }
            }
            snap.pop();
        }
        if let Some((bi, top)) = cursor_vis {
            let b = s.plan.blocks[bi].clone();
            let y0 = top + b.offset;
            let lines = if s.plan_version == Some(doc.version()) { b.lines.clone() }
                else { rev.hunk(b.id).map_or_else(|| b.lines.clone(), |h| h.cur_lines.clone()) };
            let y1 = match lines.end.checked_sub(1).filter(|_| !lines.is_empty()) {
                Some(last) => {
                    let (l, it) = { let idx = doc.line_index(); let l = last.min(idx.line_count().saturating_sub(1)); (l, last_gtk_line(&doc, &idx, l)) };
                    let below: i32 = self.groups_on(&mut s, &doc, l..l + 1).into_iter()
                        .filter_map(|(g, _)| matches!(s.plan.groups[g].0, Anchor::Below(_)).then_some(s.plan.groups[g].1)).sum();
                    it.map_or(y0 + hdr, |it| { let (y, h) = view.line_yrange(&it); y + h - below })
                }
                None => y0 + hdr + b.deleted,
            };
            let rr = gsk::RoundedRect::from_rect(rect(x + 1.0, y0 as f32 + 0.5, w - 3.0, (y1 - y0) as f32 - 1.0), 5.0);
            snap.append_border(&rr, &[1.5; 4], &[pal.outline; 4]);
        }
    }
    pub(crate) fn gutter_marks(&self, iter: &gtk::TextIter, line: u32) -> GutterMarks {
        let mut marks = GutterMarks { added: iter.has_tag(&self.added), ..GutterMarks::default() };
        let mut s = self.st.borrow_mut();
        let Some(doc) = self.doc.upgrade().filter(|_| !s.plan.blocks.is_empty()) else { return marks };
        marks.touched = if s.plan_version == Some(doc.version()) {
            let i = s.plan.blocks.partition_point(|b| b.lines.end <= line);
            s.plan.blocks[i..].iter().take_while(|b| b.lines.start <= line).any(|b| b.touched && b.lines.contains(&line))
        } else {
            doc.review.borrow().as_ref().is_some_and(|r| r.hunk_at_line(line).is_some_and(|h| h.user_touched && h.cur_lines.contains(&line)))
        };
        let is_first = || { let mut p = *iter; !p.backward_char() || p.char() == '\n' };
        let is_last = || { let mut n = *iter; !n.forward_line() || (n.backward_char() && n.char() == '\n') };
        let hdr = s.plan.header;
        for (g, _) in self.groups_on(&mut s, &doc, line..line + 1) {
            let grp = &s.plan.groups[g];
            let below = matches!(grp.0, Anchor::Below(_));
            if !(if below { is_last() } else { is_first() }) { continue; }
            if below { marks.below_total = grp.1; }
            marks.blocks.extend(s.plan.blocks[grp.2.clone()].iter().map(|b| GutterBlock {
                below, offset: b.offset, header: hdr, deleted: b.deleted, has_old: b.has_old, touched: b.touched,
            }));
        }
        marks
    }
    fn queue_relayout(&self) {
        if self.relayout_queued.replace(true) { return; }
        let weak = self.view.clone();
        glib::idle_add_local_once(move || if let Some(r) = weak.upgrade().and_then(|v| v.review_state()) { r.relayout(); });
    }
    fn relayout(&self) {
        self.relayout_queued.set(false);
        let (Some(view), Some(doc)) = (self.view.upgrade(), self.doc.upgrade()) else { return };
        let wrap_changed = {
            let s = self.st.borrow();
            s.plan.wrap != wrap_width(&view) && !s.plan.blocks.is_empty()
        };
        if wrap_changed { return self.sync(); }
        let vis = view.visible_rect();
        let (hdr, assigned): (i32, [Option<(Block, i32)>; BAR_POOL]) = {
            let mut s = self.st.borrow_mut();
            let mut wanted: Vec<(i32, usize, i32)> = Vec::new();
            if vis.height() > 0 {
                let (m, center) = (vis.height(), vis.y() + vis.height() / 2);
                for (g, top) in self.tops_locked(&mut s, &view, &doc, vis.y() - m, vis.y() + vis.height() + m) {
                    for i in s.plan.groups[g].2.clone() {
                        let y = top + s.plan.blocks[i].offset;
                        if y + s.plan.header >= vis.y() - m && y <= vis.y() + vis.height() + m {
                            let on_scr = y + s.plan.header > vis.y() && y < vis.y() + vis.height();
                            wanted.push((if on_scr { 0 } else { (y - center).abs() }, i, y));
                        }
                    }
                }
            }
            wanted.sort_by_key(|&(d, _, y)| (d, y));
            wanted.truncate(BAR_POOL);
            let (mut slots, mut rest) = ([const { None }; BAR_POOL], Vec::new());
            for &(_, i, y) in &wanted {
                let b = s.plan.blocks[i].clone();
                match self.bars.iter().position(|bar| bar.hunk.get() == Some(b.id)) {
                    Some(slot) if slots[slot].is_none() => slots[slot] = Some((b, y)),
                    _ => rest.push((b, y)),
                }
            }
            for item in rest { if let Some(slot) = slots.iter_mut().find(|x| x.is_none()) { *slot = Some(item); } }
            (s.plan.header, slots)
        };
        for (bar, slot) in self.bars.iter().zip(assigned) {
            let Some((b, y)) = slot else { bar.hunk.set(None); bar.at.set(None); bar.root.set_visible(false); continue; };
            bar.show(&b);
            let (w, h) = bar.size();
            let (x, y) = ((vis.x() + vis.width() - view.right_margin() - w - 6).max(vis.x()), y + (hdr - h) / 2);
            bar.at.set(Some((x, y))); view.move_overlay(&bar.root, x, y);
        }
    }
}

#[rustfmt::skip]
fn draw_layout(snap: &gtk::Snapshot, layout: &pango::Layout, x: f32, y: f32, color: &gdk::RGBA) {
    snap.save(); snap.translate(&graphene::Point::new(x, y)); snap.append_layout(layout, color); snap.restore();
}

#[rustfmt::skip]
fn moved_anchor(anchors: &[SpaceTag], doc: &Document, idx: &LineIndex, group: &Group, hunk: &Hunk) -> Option<u32> {
    let line = hunk.cur_lines.start.min(idx.line_count() - 1);
    let (below, line) = match group.0 { Anchor::Above(_) => (false, line), Anchor::Below(_) => (true, line.checked_sub(1)?), Anchor::Top => return None };
    let tag = &anchors.iter().find(|a| a.1 == below && a.2 == group.1)?.0;
    let mut it = if below { last_gtk_line(doc, idx, line)? } else { doc.iter_at_byte(idx.line_start(line))? };
    if it.has_tag(tag) { return Some(line); }
    if below || !it.forward_to_tag_toggle(Some(tag)) || !it.starts_tag(Some(tag)) { return None; }
    let off = doc.byte_offset(&it);
    let moved = idx.line_of(off);
    (moved < hunk.cur_lines.end && idx.line_start(moved) == off).then_some(moved)
}

#[derive(Clone, Debug, Default)]
#[rustfmt::skip]
pub(crate) struct GutterMarks { pub added: bool, pub touched: bool, pub blocks: Vec<GutterBlock>, pub below_total: i32 }
#[derive(Clone, Debug)]
#[rustfmt::skip]
pub(crate) struct GutterBlock { pub below: bool, pub offset: i32, pub header: i32, pub deleted: i32, pub has_old: bool, pub touched: bool }

#[rustfmt::skip]
impl ReviewBar {
    fn new(review: &Weak<ViewReview>, index: usize) -> Self {
        let root = set!(gtk::Box::new(gtk::Orientation::Horizontal, 4); add_css_class("lemma-review-bar"), set_visible(false), set_focusable(false));
        let edited = set!(gtk::Label::new(Some("Edited"));
            set_tooltip_text(Some("You edited this hunk; Reject will also revert your edit")),
            add_css_class("warning"), add_css_class("edited"), set_visible(false));
        let (accept, accept_key) = bar_button("Accept", "accept");
        let (reject, reject_key) = bar_button("Reject", "reject");
        let nav = |icon: &str, action: &str, what: &str| {
            let tip = review_ui::default_shortcut_label(action).map_or_else(|| what.to_owned(), |s| format!("{what} ({s})"));
            let b = set!(gtk::Button::from_icon_name(icon); set_tooltip_text(Some(&tip)), set_action_name(Some(action)),
                add_css_class("flat"), add_css_class("nav"), set_focus_on_click(false), set_focusable(false));
            b.update_property(&[gtk::accessible::Property::Label(what)]);
            b
        };
        let (prev, next) = (nav("go-up-symbolic", "win.review-prev", "Previous change"), nav("go-down-symbolic", "win.review-next", "Next change"));
        let position = set!(gtk::Label::new(None); add_css_class("position"), add_css_class("numeric"));
        for (btn, dec) in [(&accept, Decision::Accept), (&reject, Decision::Reject)] {
            let review = review.clone();
            btn.connect_clicked(move |_| if let Some(r) = review.upgrade() && let Some(id) = r.bars[index].hunk.get() { (r.decide)(id, dec); });
        }
        for w in [edited.upcast_ref::<gtk::Widget>(), accept.upcast_ref(), reject.upcast_ref(), prev.upcast_ref(), position.upcast_ref(), next.upcast_ref()] {
            root.append(w);
        }
        let bar = Self { root, edited, accept, reject, accept_key, reject_key, position, hunk: Cell::new(None), at: Cell::new(None) };
        bar.set_shortcuts(review_ui::default_shortcut_label("win.review-accept").as_deref(), review_ui::default_shortcut_label("win.review-reject").as_deref());
        bar
    }
    fn set_shortcuts(&self, accept: Option<&str>, reject: Option<&str>) {
        for (btn, key, sc, what) in [(&self.accept, &self.accept_key, accept, "Accept"), (&self.reject, &self.reject_key, reject, "Reject")] {
            key.set_label(sc.unwrap_or("")); key.set_visible(sc.is_some());
            btn.set_tooltip_text(Some(&sc.map_or_else(|| format!("{what} this change"), |s| format!("{what} this change ({s})"))));
        }
    }
    fn show(&self, b: &Block) {
        self.hunk.set(Some(b.id)); self.edited.set_visible(b.touched);
        self.position.set_text(&format!("{}/{}", b.index + 1, b.count)); self.root.set_visible(true);
    }
    fn size(&self) -> (i32, i32) { let w = self.root.measure(gtk::Orientation::Horizontal, -1).1; (w, self.root.measure(gtk::Orientation::Vertical, w).1) }
    fn measured_height(&self) -> i32 {
        let hidden = !self.root.is_visible();
        if hidden { self.root.set_visible(true); }
        let h = self.size().1;
        if hidden { self.root.set_visible(false); }
        h
    }
}

#[rustfmt::skip]
fn bar_button(label: &str, class: &str) -> (gtk::Button, gtk::Label) {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 5);
    let key = set!(gtk::Label::new(None); add_css_class("key"));
    content.append(&gtk::Label::new(Some(label))); content.append(&key);
    let btn = set!(gtk::Button::new(); set_child(Some(&content)), add_css_class(class), set_focus_on_click(false), set_focusable(false));
    btn.update_property(&[gtk::accessible::Property::Label(label)]);
    (btn, key)
}

#[rustfmt::skip]
pub fn paint(view: &TexView, snapshot: &gtk::Snapshot) { if let Some(r) = view.review_state() { r.paint(view, snapshot); } }
#[rustfmt::skip]
fn anchor_of(h: &Hunk, idx: &LineIndex) -> Anchor {
    let (last, line) = (idx.line_count() - 1, h.cur_lines.start.min(idx.line_count() - 1));
    if line < last || !idx.line_range(line).is_empty() { Anchor::Above(line) } else if line > 0 { Anchor::Below(line - 1) } else { Anchor::Top }
}
#[rustfmt::skip]
fn joined(ranges: impl Iterator<Item = Range<usize>>) -> Vec<Range<usize>> {
    let mut sorted: Vec<_> = ranges.filter(|r| r.start < r.end).collect();
    sorted.sort_by_key(|r| r.start);
    let mut out: Vec<Range<usize>> = Vec::with_capacity(sorted.len());
    for r in sorted { match out.last_mut() { Some(last) if r.start <= last.end => last.end = last.end.max(r.end), _ => out.push(r) } }
    out
}
#[rustfmt::skip]
fn follow(ranges: &[Range<usize>], spans: &[Changed]) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let (mut old, mut shift) = (Vec::with_capacity(spans.len()), 0);
    for s in spans { let start = shifted(s.0, -shift); shift += signed(s.1) - signed(s.2); old.push((start..start + s.2, shift)); }
    let (mut kept, mut unsure, mut i, mut before) = (Vec::new(), Vec::<Range<usize>>::new(), 0, 0);
    for r in ranges {
        while i < old.len() && old[i].0.end < r.start { before = old[i].1; i += 1; }
        let met = old[i..].iter().take_while(|(s, _)| s.start <= r.end).count();
        if met == 0 { kept.push(shifted(r.start, before)..shifted(r.end, before)); continue; }
        let (f, l) = (i, i + met - 1);
        let s = if r.start < old[f].0.start { shifted(r.start, before) } else { spans[f].0 };
        let e = if r.end > old[l].0.end { shifted(r.end, old[l].1) } else { spans[l].0 + spans[l].1 };
        match unsure.last_mut() { _ if s >= e => {} Some(reg) if s <= reg.end => reg.end = reg.end.max(e), _ => unsure.push(s..e) }
    }
    (kept, unsure)
}
#[rustfmt::skip]
fn difference(a: &[Range<usize>], b: &[Range<usize>]) -> Vec<Range<usize>> {
    let (mut out, mut j) = (Vec::new(), 0);
    for r in a {
        while j < b.len() && b[j].end <= r.start { j += 1; }
        let mut s = r.start;
        for c in b[j..].iter().take_while(|c| c.start < r.end) { if c.start > s { out.push(s..c.start); } s = s.max(c.end); }
        if s < r.end { out.push(s..r.end); }
    }
    out
}
#[rustfmt::skip]
fn joined_outside(cuts: Vec<Range<usize>>, keep: &[Range<usize>]) -> Vec<Range<usize>> {
    let (mut out, mut j): (Vec<Range<usize>>, usize) = (Vec::with_capacity(cuts.len()), 0);
    for c in cuts {
        if let Some(last) = out.last_mut() {
            while j < keep.len() && keep[j].end <= last.end { j += 1; }
            if keep.get(j).is_none_or(|k| k.start >= c.start) { last.end = c.end; continue; }
        }
        out.push(c);
    }
    out
}
#[rustfmt::skip]
fn tag_ranges(doc: &Document, tag: &gtk::TextTag, region: Range<usize>) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let Some(mut it) = doc.iter_at_byte(region.start) else { return out };
    if it.has_tag(tag) && !it.starts_tag(Some(tag)) { it.backward_to_tag_toggle(Some(tag)); }
    while it.starts_tag(Some(tag)) || it.forward_to_tag_toggle(Some(tag)) {
        let s = doc.byte_offset(&it);
        if s >= region.end && s > region.start { break; }
        it.forward_to_tag_toggle(Some(tag));
        out.push(s..doc.byte_offset(&it));
        if it.is_end() { break; }
    }
    out
}
#[rustfmt::skip]
fn signed(n: usize) -> isize { isize::try_from(n).unwrap_or(isize::MAX) }
#[rustfmt::skip]
fn shifted(n: usize, by: isize) -> usize { n.saturating_add_signed(by) }
#[rustfmt::skip]
fn line_end(idx: &LineIndex, l: u32) -> usize { if l < idx.line_count() { idx.line_start(l) } else { idx.text_len() } }
#[rustfmt::skip]
fn gtk_line_part(text: &str, range: Range<usize>, below: bool) -> Range<usize> {
    let (line, bytes) = (&text[range.clone()], text[range.clone()].as_bytes());
    let mut starts = line.char_indices().filter_map(|(i, c)| match c {
        '\r' if bytes.get(i + 1) != Some(&b'\n') => Some(i + 1), '\u{2029}' => Some(i + c.len_utf8()), _ => None,
    }).filter(|&s| s < line.len());
    if below { starts.next_back().map_or(range.clone(), |s| range.start + s..range.end) }
    else { starts.next().map_or(range.clone(), |s| range.start..range.start + s) }
}
#[rustfmt::skip]
fn last_gtk_line(doc: &Document, idx: &LineIndex, line: u32) -> Option<gtk::TextIter> {
    let mut it = doc.iter_at_byte(line_end(idx, line + 1))?;
    if line + 1 < idx.line_count() { it.backward_line(); } else { it.set_line_offset(0); }
    Some(it)
}
#[rustfmt::skip]
fn wrap_width(v: &TexView) -> Option<i32> {
    if v.wrap_mode() == gtk::WrapMode::None { return None; }
    let w = v.visible_rect().width() - v.left_margin() - v.right_margin() - 1;
    (w > 20).then_some(w)
}
#[rustfmt::skip]
fn old_words(h: &Hunk) -> Vec<(u32, Range<u32>)> {
    let mut out: Vec<_> = h.words.iter().filter(|w| w.side == Side::Old).map(|w| (w.line, w.bytes.clone())).collect();
    out.sort_by_key(|(l, r)| (*l, r.start));
    out
}
#[rustfmt::skip]
fn phantom_lines(old_text: &str) -> Vec<(Option<usize>, Cow<'_, str>)> {
    let lines: Vec<&str> = old_text.split_inclusive('\n').map(|l| { let l = l.strip_suffix('\n').unwrap_or(l); l.strip_suffix('\r').unwrap_or(l) }).collect();
    if lines.len() <= PHANTOM_MAX_LINES { return lines.into_iter().enumerate().map(|(i, l)| (Some(i), Cow::Borrowed(l))).collect(); }
    let (left_out, skip) = (lines.len() - PHANTOM_HEAD - PHANTOM_TAIL, lines.len() - PHANTOM_TAIL);
    let mut out = Vec::with_capacity(PHANTOM_HEAD + 1 + PHANTOM_TAIL);
    for (i, l) in lines.into_iter().enumerate() {
        if i == PHANTOM_HEAD { out.push((None, Cow::Owned(format!("⋯ {left_out} more deleted lines ⋯")))); }
        if i < PHANTOM_HEAD || i >= skip { out.push((Some(i), Cow::Borrowed(l))); }
    }
    out
}
#[rustfmt::skip]
fn phantom_chunks(view: &TexView, old_text: &str, words: &[(u32, Range<u32>)], wrap: Option<i32>, dark: bool, syntax: Option<&highlight::TextSyntax>) -> Vec<(i32, i32, pango::Layout)> {
    let ((lines, tabs), (r, g, b, a)) = ((phantom_lines(old_text), view.tabs()), if dark { (0xff, 0x5a, 0x4f, 0.42) } else { (0xe0, 0x1b, 0x24, 0.30) });
    let (mut chunks, mut y, mut wi) = (Vec::with_capacity(lines.len().div_ceil(PHANTOM_CHUNK_LINES)), 0, 0usize);
    let add_attr = |attrs: &pango::AttrList, mut attr: pango::Attribute, s: usize, e: usize| {
        attr.set_start_index(s as u32); attr.set_end_index(e as u32); attrs.insert(attr);
    };
    for chunk in lines.chunks(PHANTOM_CHUNK_LINES) {
        let (mut text, attrs) = (String::new(), pango::AttrList::new());
        attrs.insert(pango::AttrInt::new_insert_hyphens(false));
        for (k, (num, line)) in chunk.iter().enumerate() {
            if k > 0 { text.push('\n'); }
            let base = text.len(); text.push_str(line);
            let Some(&num) = num.as_ref() else {
                add_attr(&attrs, pango::AttrInt::new_style(pango::Style::Italic).upcast(), base, text.len()); continue;
            };
            let ln = num as u32;
            if let Some(syn) = syntax { syn.insert_attrs(&attrs, ln, line, base as u32); }
            while wi < words.len() && words[wi].0 < ln { wi += 1; }
            while wi < words.len() && words[wi].0 == ln {
                let bytes = &words[wi].1; wi += 1;
                let (s, e) = (base + (bytes.start as usize).min(line.len()), base + (bytes.end as usize).min(line.len()));
                if s < e {
                    add_attr(&attrs, pango::AttrColor::new_background(r * 257, g * 257, b * 257).upcast(), s, e);
                    add_attr(&attrs, pango::AttrInt::new_background_alpha((a * 65535.0) as u16).upcast(), s, e);
                }
            }
        }
        let layout = view.create_pango_layout(Some(&text));
        if let Some(t) = &tabs { layout.set_tabs(Some(t)); }
        if let Some(w) = wrap { layout.set_width(w * pango::SCALE); layout.set_wrap(pango::WrapMode::WordChar); }
        layout.set_attributes(Some(&attrs));
        let h = layout.pixel_size().1; chunks.push((y, h, layout)); y += h;
    }
    chunks
}
fn rect(x: f32, y: f32, w: f32, h: f32) -> graphene::Rect {
    graphene::Rect::new(x, y, w, h)
}

#[derive(Clone, Copy, Debug)]
#[rustfmt::skip]
pub(crate) struct Palette {
    pub base: gdk::RGBA, pub dark: bool, pub band: gdk::RGBA, pub rule: gdk::RGBA,
    pub deleted_bg: gdk::RGBA, pub deleted_fg: gdk::RGBA, pub deleted_mark: gdk::RGBA,
    pub added: gdk::RGBA, pub added_word: gdk::RGBA, pub added_mark: gdk::RGBA, pub touched: gdk::RGBA, pub outline: gdk::RGBA,
}
#[rustfmt::skip]
impl Palette {
    pub(crate) fn new(view: Option<&TexView>, buffer: &sourceview5::Buffer) -> Self {
        let text = buffer.style_scheme().and_then(|s| s.style("text"));
        let parse = |v: Option<glib::GString>| v.and_then(|s| gdk::RGBA::parse(&s).ok());
        let bg = text.as_ref().filter(|s| s.is_background_set()).and_then(|s| parse(s.background()));
        let dark = bg.map_or_else(|| adw::StyleManager::default().is_dark(), |b| super::rgba_luminance(&b) < 0.5);
        let base = bg.unwrap_or(if dark { gdk::RGBA::new(0.12, 0.12, 0.12, 1.0) } else { gdk::RGBA::WHITE });
        let fg = text.as_ref().filter(|s| s.is_foreground_set()).and_then(|s| parse(s.foreground()))
            .or_else(|| view.map(|v| v.color())).unwrap_or(if dark { gdk::RGBA::WHITE } else { gdk::RGBA::BLACK });
        let alpha = |c: gdk::RGBA, a: f32| gdk::RGBA::new(c.red(), c.green(), c.blue(), a);
        let (ba, dbg, dfg, dmk, add, add_w, add_mk, touched) = if dark {
            (0.05, rgba_u8(0xf6, 0x61, 0x51, 0.17), rgba_u8(0xff, 0x9e, 0x94, 1.0), rgba_u8(0xf6, 0x61, 0x51, 1.0),
             rgba_u8(0x57, 0xe3, 0x89, 0.14), rgba_u8(0x57, 0xe3, 0x89, 0.30), rgba_u8(0x57, 0xe3, 0x89, 1.0), rgba_u8(0xf8, 0xc8, 0x3c, 1.0))
        } else {
            (0.04, rgba_u8(0xe0, 0x1b, 0x24, 0.12), rgba_u8(0xa5, 0x1d, 0x2d, 1.0), rgba_u8(0xe0, 0x1b, 0x24, 1.0),
             rgba_u8(0x2e, 0xc2, 0x7e, 0.18), rgba_u8(0x2e, 0xc2, 0x7e, 0.35), rgba_u8(0x26, 0xa2, 0x69, 1.0), rgba_u8(0xe5, 0xa5, 0x0a, 1.0))
        };
        Self {
            base, dark, band: alpha(fg, ba), rule: alpha(fg, 0.08), deleted_bg: dbg, deleted_fg: dfg, deleted_mark: dmk,
            added: add, added_word: add_w, added_mark: add_mk, touched, outline: adw::StyleManager::default().accent_color_rgba(),
        }
    }
}

pub fn install_css(_display: &gdk::Display) {
    install_css_once("review-overlay", REVIEW_CSS);
}
const REVIEW_CSS: &str = "\
.lemma-review-bar { font-family: initial; font-size: 0.8rem; }
.lemma-review-bar > button { min-height: 0; min-width: 0; padding: 1px 8px; margin: 0; border-radius: 5px; font-weight: 600; box-shadow: none; }
.lemma-review-bar > button.accept { background-color: color-mix(in srgb, var(--success-color) 16%, transparent); color: var(--success-color); }
.lemma-review-bar > button.accept:hover { background-color: color-mix(in srgb, var(--success-color) 28%, transparent); }
.lemma-review-bar > button.reject { background-color: color-mix(in srgb, var(--error-color) 13%, transparent); color: var(--error-color); }
.lemma-review-bar > button.reject:hover { background-color: color-mix(in srgb, var(--error-color) 25%, transparent); }
.lemma-review-bar > button.nav { padding: 1px 3px; font-weight: normal; }
.lemma-review-bar > button.nav image { -gtk-icon-size: 12px; }
.lemma-review-bar .key { font-weight: normal; opacity: 0.75; }
.lemma-review-bar .edited { font-weight: 600; margin: 0 2px; }
.lemma-review-bar .position { opacity: 0.65; margin: 0 2px; }";

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
#[rustfmt::skip]
mod tests {
    use super::*;
    fn texts(ls: &[(Option<usize>, Cow<'_, str>)]) -> Vec<String> { ls.iter().map(|(_, l)| l.to_string()).collect() }
    fn check_follow(text: &str, ranges: &[Range<usize>], changes: &[(Range<usize>, &str)]) {
        let mut bytes: Vec<_> = text.bytes().enumerate().map(|(i, b)| (b, ranges.iter().any(|r| r.contains(&i)))).collect();
        let mut edits = Edits::default();
        for (r, ins) in changes {
            edits.record(r.clone(), ins.len()); bytes.drain(r.clone());
            let inside = r.start > 0 && r.start < bytes.len() && bytes[r.start - 1].1 && bytes[r.start].1;
            for (k, b) in ins.bytes().enumerate() { bytes.insert(r.start + k, (b, inside)); }
        }
        let mut actual: Vec<Range<usize>> = Vec::new();
        for (i, &(_, tagged)) in bytes.iter().enumerate() {
            match actual.last_mut() { Some(r) if tagged && i == r.end => r.end += 1, _ if tagged => actual.push(i..i + 1), _ => {} }
        }
        let (kept, unsure) = follow(ranges, &edits.spans);
        for r in &kept { assert!(actual.contains(r), "{r:?} not in {actual:?}"); }
        for r in &actual { assert!(kept.contains(r) || unsure.iter().any(|u| u.start <= r.start && r.end <= u.end), "{r:?} not in {unsure:?}"); }
    }
    #[test]
    fn phantom_edits_follow_and_ranges() {
        let lines = phantom_lines("a\r\nb\nc");
        assert_eq!(texts(&lines), ["a", "b", "c"]);
        assert_eq!(lines.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [Some(0), Some(1), Some(2)]);
        assert_eq!((texts(&phantom_lines("a\rb\n")), texts(&phantom_lines("\n\n"))), (vec!["a\rb".into()], vec!["".into(), "".into()]));
        let t = "a\nb\rc\u{2029}d\r\ne\r";
        assert_eq!((gtk_line_part(t, 2..11, false), gtk_line_part(t, 2..11, true)), (2..4, 8..11));
        assert_eq!((gtk_line_part(t, 0..2, false), gtk_line_part(t, 0..2, true), gtk_line_part(t, 11..13, true)), (0..2, 0..2, 11..13));
        let old: String = (0..PHANTOM_MAX_LINES + 100).map(|i| format!("l{i}\n")).collect();
        let short = phantom_lines(&old);
        assert_eq!((short.len(), &short[PHANTOM_HEAD - 1], &short[PHANTOM_HEAD]), (PHANTOM_HEAD + 1 + PHANTOM_TAIL, &(Some(299), "l299".into()), &(None, "⋯ 200 more deleted lines ⋯".into())));
        assert_eq!(phantom_lines(&(0..PHANTOM_MAX_LINES).map(|i| format!("l{i}\n")).collect::<String>()).len(), PHANTOM_MAX_LINES);
        let mut e = Edits::default(); assert!(e.is_empty());
        e.record(10..10, 1); e.record(11..11, 1); e.record(29..32, 0); assert_eq!(e.spans, [Changed(10, 2, 0), Changed(29, 0, 3)]);
        e.record(0..2, 5); assert_eq!(e.spans, [Changed(0, 5, 2), Changed(13, 2, 0), Changed(32, 0, 3)]);
        e.record(15..20, 1); assert_eq!(e.spans, [Changed(0, 5, 2), Changed(13, 3, 5), Changed(28, 0, 3)]);
        e.record(3..29, 0); assert_eq!(e.spans, [Changed(0, 3, 31)]);
        let mut over = Edits::default(); for i in 0..=MAX_EDIT_SPANS { over.record(10 * i..10 * i, 1); }
        assert!(over.lost && over.spans.is_empty() && !over.is_empty());
        let (text, ranges) = ("0123456789abcdefghijklmnopqrstuvwxyz", [2..5, 10..14, 20..22, 30..34]);
        for ch in [&[(7..7, "xy")][..], &[(12..12, "in")], &[(10..10, "at")], &[(14..14, "end")], &[(14..20, "")], &[(9..15, "")], &[(3..3, "\n"), (25..27, "ww"), (0..1, "")]] {
            check_follow(text, &ranges, ch);
        }
        assert_eq!(follow(&ranges, &[Changed(7, 2, 0)]), (vec![2..5, 12..16, 22..24, 32..36], vec![]));
        assert_eq!(follow(&ranges, &[Changed(12, 4, 2)]), (vec![2..5, 22..24, 32..36], vec![10..16]));
        assert_eq!(follow(&ranges, &[Changed(5, 1, 1)]), (vec![10..14, 20..22, 30..34], vec![2..6]));
        let mut st = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |n: usize| { st ^= st << 13; st ^= st >> 7; st ^= st << 17; (st % n as u64) as usize };
        let t2 = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        for _ in 0..3000 {
            let (mut rs, mut at) = (Vec::new(), next(4));
            while at + 1 < t2.len() && rs.len() < 6 { let end = (at + 1 + next(6)).min(t2.len()); rs.push(at..end); at = end + 1 + next(8); }
            let (mut len, mut ch) = (t2.len(), Vec::new());
            for _ in 0..1 + next(6) {
                let s = next(len + 1); let e = (s + next(4)).min(len);
                let ins = ["", "x", "yz", "\n"][next(4)]; len = len - (e - s) + ins.len(); ch.push((s..e, ins));
            }
            check_follow(t2, &rs, &ch);
        }
        for (a, b, e) in [(&[0..10][..], &[2..3, 5..7][..], &[0..2, 3..5, 7..10][..]), (&[0..10, 20..30], &[5..25], &[0..5, 25..30]), (&[0..10], &[0..10], &[]), (&[0..4, 6..8], &[], &[0..4, 6..8]), (&[], &[1..2], &[]), (&[3..6], &[0..1, 8..9], &[3..6])] {
            assert_eq!(difference(a, b), e);
        }
        let cuts = vec![0..2, 4..5, 8..10, 12..13];
        assert_eq!(joined_outside(cuts.clone(), &[]), [0..13]);
        assert_eq!(joined_outside(cuts.clone(), &[6..7]), [0..5, 8..13]);
        assert_eq!(joined_outside(cuts.clone(), &[2..3, 10..12]), [0..2, 4..10, 12..13]);
        assert_eq!(joined_outside(cuts, &[20..22]), [0..13]);
        assert_eq!(joined_outside(vec![5..6], &[0..1]), [5..6]);
    }
}
