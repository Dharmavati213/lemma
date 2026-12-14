//! Lazy, viewport-windowed LaTeX syntax highlighter backed by `lemma_syntax`.

use super::{Editor, TexView};
use crate::document::{Document, ObserverId};
use crate::{hooks::HookId, settings::ConfigFile, ui::SignalGroup, weak_cb, window::WindowState};
use gtk::{gdk, prelude::*};
use lemma_core::LineIndex;
use lemma_syntax::{
    ArgKind, Context, LineStates, Lines, ScanConfig, StrLines, Token, TokenKind as K,
};
use sourceview5::prelude::*;
use std::borrow::Cow;
use std::cell::RefCell;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const NO_SPELL_TAG: &str = "gtksourceview:context-classes:no-spell-check";
pub const MATH_TAG: &str = "lemma-syntax-math";

const UNTAGGED: u8 = 0;
const TAGGED: u8 = 1;
const STALE: u8 = 2;
const KW: &[&str] = &["def:keyword", "def:statement"];
const MATH: &[&str] = &["def:special-constant", "def:constant"];
const REF: &[&str] = &["def:identifier"];
const PRE: &[&str] = &["def:preprocessor"];
const STR: &[&str] = &["def:string", "def:constant"];
const HEAD: &[&str] = &["def:heading", "def:keyword", "def:statement"];
const SPEC: &[&str] = &["def:special-char", "def:character", "def:constant"];
const MCMD: &[&str] = &["def:function", "def:identifier"];

#[rustfmt::skip]
const SPECS: [(K, Option<&str>, &[&str]); 20] = [
    (K::Text, None, &[]), (K::Command, Some("lemma-syntax-command"), KW),
    (K::Sectioning, Some("lemma-syntax-sectioning"), HEAD), (K::Begin, Some("lemma-syntax-begin"), KW),
    (K::End, Some("lemma-syntax-end"), KW), (K::EnvName, Some("lemma-syntax-env-name"), &["def:type"]),
    (K::Brace, None, &[]), (K::Bracket, None, &[]), (K::Special, Some("lemma-syntax-special"), SPEC),
    (K::MathDelim, None, MATH), (K::Math, None, MATH), (K::MathCommand, Some("lemma-syntax-math-command"), MCMD),
    (K::Comment, Some("lemma-syntax-comment"), &["def:comment"]), (K::Verbatim, Some("lemma-syntax-verbatim"), STR),
    (K::LabelArg, Some("lemma-syntax-label"), REF), (K::RefArg, Some("lemma-syntax-ref"), REF),
    (K::CiteArg, Some("lemma-syntax-cite"), REF), (K::FileArg, Some("lemma-syntax-file"), STR),
    (K::PackageArg, Some("lemma-syntax-package"), PRE), (K::KeyArg, Some("lemma-syntax-key"), PRE),
];

#[rustfmt::skip]
const RESET_PROPS: [&str; 9] = [
    "background-set", "foreground-set", "paragraph-background-set", "style-set", "weight-set",
    "underline-set", "underline-rgba-set", "strikethrough-set", "scale-set",
];

#[rustfmt::skip]
pub fn tag_name(kind: K) -> Option<&'static str> { SPECS[kind as usize].1 }
#[rustfmt::skip]
pub fn scheme_style(s: Option<&sourceview5::StyleScheme>, k: K) -> Option<sourceview5::Style> { first_style(s, SPECS[k as usize].2) }
#[rustfmt::skip]
fn first_style(s: Option<&sourceview5::StyleScheme>, ids: &[&str]) -> Option<sourceview5::Style> { let s = s?; ids.iter().find_map(|id| s.style(id)) }
#[rustfmt::skip]
pub fn math_color(scheme: Option<&sourceview5::StyleScheme>) -> Option<gdk::RGBA> {
    let s = scheme_style(scheme, K::Math).filter(|s| s.is_foreground_set())?;
    gdk::RGBA::parse(s.foreground()?.as_str()).ok()
}
#[rustfmt::skip]
fn is_math(k: K) -> bool { matches!(k, K::Math | K::MathCommand | K::MathDelim) }
#[rustfmt::skip]
fn push_run(runs: &mut Vec<Range<u32>>, r: Range<u32>) {
    match runs.last_mut() { Some(last) if last.end == r.start => last.end = r.end, _ => runs.push(r) }
}
#[rustfmt::skip]
fn apply_style(tag: &gtk::TextTag, style: Option<&sourceview5::Style>) {
    RESET_PROPS.iter().for_each(|p| tag.set_property(p, false));
    if let Some(s) = style { s.apply(tag); }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagWindow {
    pub visible: Range<u32>,
    pub tagged: Range<u32>,
}

struct Tags {
    all: Vec<gtk::TextTag>,
    kind_idx: [u8; 20],
}
#[rustfmt::skip]
impl Tags {
    fn new(buf: &sourceview5::Buffer) -> (Self, bool) {
        let (table, mut existed) = (buf.tag_table(), false);
        let mut get = |name: &str| match table.lookup(name) {
            Some(t) => { existed = true; t }
            None => { let t = gtk::TextTag::new(Some(name)); table.add(&t); t }
        };
        let math = get(MATH_TAG);
        let (mut all, mut kind_idx) = (Vec::with_capacity(20), [u8::MAX; 20]);
        for (k, &(_, name, _)) in SPECS.iter().enumerate() {
            if let Some(name) = name { kind_idx[k] = all.len() as u8; all.push(get(name)); }
        }
        all.extend([math, get(NO_SPELL_TAG)]);
        (Self { all, kind_idx }, existed)
    }
    fn math_i(&self) -> usize { self.all.len() - 2 }
    fn no_spell_i(&self) -> usize { self.all.len() - 1 }
    fn kind(&self, k: K) -> Option<&gtk::TextTag> { self.all.get(self.kind_idx[k as usize] as usize) }
}

type SchemeAttrs = (
    Option<sourceview5::StyleScheme>,
    Rc<Vec<Vec<pango::Attribute>>>,
);

thread_local! {
    static ACTIVE: RefCell<Vec<Rc<Highlighter>>> = const { RefCell::new(Vec::new()) };
    static SPARE_STATES: RefCell<Option<LineStates>> = const { RefCell::new(None) };
    static ATTR_STYLES: RefCell<Option<SchemeAttrs>> = const { RefCell::new(None) };
}

#[rustfmt::skip]
pub fn highlighter(editor: &Editor) -> Option<Rc<Highlighter>> { highlighter_for(editor.view()) }
#[rustfmt::skip]
pub fn highlighter_for(view: &TexView) -> Option<Rc<Highlighter>> {
    ACTIVE.with_borrow(|a| a.iter().find(|h| h.view.upgrade().as_ref() == Some(view)).cloned())
}
#[rustfmt::skip]
pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    if !super::completion::is_latex(editor.document().path()) || highlighter(editor).is_some() { return; }
    let dead: Vec<_> = ACTIVE.with_borrow_mut(|a| {
        let (d, live) = a.drain(..).partition(|h| h.view.upgrade().is_none()); *a = live; d
    });
    dead.iter().for_each(|h| h.shutdown());
    let h = Highlighter::new(state, editor);
    ACTIVE.with_borrow_mut(|a| a.push(h.clone()));
    h.queue_idle(0, glib::Priority::HIGH_IDLE);
}
#[rustfmt::skip]
pub fn detach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let found = ACTIVE.with_borrow_mut(|a| {
        let i = a.iter().position(|h| h.view.upgrade().as_ref() == Some(editor.view()))?;
        Some(a.remove(i))
    });
    if let Some(h) = found { h.shutdown(); }
}

#[derive(Default)]
#[rustfmt::skip]
struct State {
    marks: Vec<u8>, tint: u8, window: Option<TagWindow>, page_sizes: [f64; 2], rows: Option<u32>,
    mapping: Option<Locator>, idles: [Option<glib::SourceId>; 3], work: Duration, passes: u64,
    scratch: Scratch, observers: Vec<ObserverId>, signals: SignalGroup, hook: Option<HookId>,
}

#[rustfmt::skip]
pub struct Highlighter {
    view: glib::WeakRef<TexView>, doc: Weak<Document>, buffer: sourceview5::Buffer,
    tags: Tags, state: Weak<WindowState>, st: RefCell<State>,
}

#[rustfmt::skip]
impl Highlighter {
    fn new(win: &Rc<WindowState>, editor: &Rc<Editor>) -> Rc<Self> {
        let (buffer, doc, view) = (editor.buffer().clone(), editor.document(), editor.view());
        let (tags, existed) = Tags::new(&buffer);
        if existed { let (s, e) = buffer.bounds(); tags.all.iter().for_each(|t| buffer.remove_tag(t, &s, &e)); }
        let st = State { marks: vec![UNTAGGED; doc.line_index().line_count() as usize], tint: win.config.editor.math_tint, ..State::default() };
        let h = Rc::new(Self { view: view.downgrade(), doc: Rc::downgrade(doc), buffer, tags, state: Rc::downgrade(win), st: RefCell::new(st) });
        h.restyle();
        let (hi, lo) = (glib::Priority::HIGH_IDLE, glib::Priority::LOW);
        let o1 = doc.connect_edit(weak_cb!(&h, |h, d, edit, _| {
            let (delta, reb) = (d.line_index().line_delta(edit), !d.has_line_states());
            h.timed(|| h.on_edit(delta, reb));
        }));
        let o2 = doc.connect_retag(weak_cb!(&h, |h, ls| h.timed(|| h.on_retag(ls))));
        let mut sigs = SignalGroup::new();
        let id = h.buffer.connect_style_scheme_notify(weak_cb!(&h, |h, _| h.restyle()));
        sigs.push(&h.buffer, id);
        if let Some(a) = view.vadjustment() {
            let id = a.connect_value_changed(weak_cb!(&h, |h, _| h.queue_idle(0, hi)));
            sigs.push(&a, id);
        }
        for (i, a) in [view.vadjustment(), view.hadjustment()].into_iter().enumerate() {
            if let Some(a) = a {
                let id = a.connect_changed(weak_cb!(&h, |h, a| {
                    let ps = a.page_size();
                    let resized = std::mem::replace(&mut h.st.borrow_mut().page_sizes[i], ps) != ps;
                    h.queue_idle(usize::from(!resized), if resized { hi } else { lo });
                }));
                sigs.push(&a, id);
            }
        }
        let id = view.connect_map(weak_cb!(&h, |h, _| h.queue_idle(0, hi)));
        sigs.push(view, id);
        let hook = win.connect_config_changed(weak_cb!(&h, |h, w, file| {
            if file == ConfigFile::Config {
                let t = w.config.editor.math_tint;
                if std::mem::replace(&mut h.st.borrow_mut().tint, t) != t { h.style_math(h.buffer.style_scheme().as_ref()); }
                h.queue_idle(1, lo);
            }
        }));
        { let mut s = h.st.borrow_mut(); (s.observers, s.signals, s.hook) = (vec![o1, o2], sigs, Some(hook)); }
        h
    }
    fn shutdown(&self) {
        let mut st = std::mem::take(&mut *self.st.borrow_mut());
        st.idles.iter_mut().filter_map(Option::take).for_each(glib::SourceId::remove);
        if let Some(d) = self.doc.upgrade() { st.observers.into_iter().for_each(|id| d.disconnect(id)); }
        st.signals.clear();
        if let (Some(hook), Some(w)) = (st.hook, self.state.upgrade()) { w.disconnect(hook); }
    }
    pub fn window(&self) -> Option<TagWindow> { self.st.borrow().window.clone() }
    pub fn is_tagged(&self, line: u32) -> bool { self.st.borrow().marks.get(line as usize).is_some_and(|&m| m != UNTAGGED) }
    pub fn is_current(&self, line: u32) -> bool { self.st.borrow().marks.get(line as usize) == Some(&TAGGED) }
    pub fn work_time(&self) -> Duration { self.st.borrow().work }
    pub fn passes(&self) -> u64 { self.st.borrow().passes }
    pub fn tag(&self, kind: K) -> Option<gtk::TextTag> { self.tags.kind(kind).cloned() }
    pub fn math_tag(&self) -> gtk::TextTag { self.tags.all[self.tags.math_i()].clone() }
    pub fn no_spell_tag(&self) -> gtk::TextTag { self.tags.all[self.tags.no_spell_i()].clone() }
    pub fn tagged_lines(&self) -> Vec<Range<u32>> {
        let mut runs = Vec::new();
        for (i, &m) in self.st.borrow().marks.iter().enumerate() {
            if m != UNTAGGED { push_run(&mut runs, i as u32..i as u32 + 1); }
        }
        runs
    }
    fn take_idle(&self, slot: usize) -> bool { self.st.borrow_mut().idles[slot].take().map(glib::SourceId::remove).is_some() }
    pub fn flush_visible(self: &Rc<Self>) { if self.take_idle(0) { self.run_visible(); } }
    pub fn flush(self: &Rc<Self>) {
        if self.take_idle(1) | self.take_idle(0) { self.run_visible(); }
        while self.st.borrow().idles[2].is_some() {
            if self.run_margin() == glib::ControlFlow::Break { self.take_idle(2); }
        }
    }
    pub fn tag_all(&self) {
        let n = self.doc.upgrade().map_or(0, |d| d.line_index().line_count());
        self.timed(|| self.tag_lines(0..n, None));
    }
    fn restyle(&self) {
        let scheme = self.buffer.style_scheme();
        let math = first_style(scheme.as_ref(), MATH);
        for &(kind, _, styles) in &SPECS {
            let Some(tag) = self.tags.kind(kind) else { continue };
            apply_style(tag, first_style(scheme.as_ref(), styles).as_ref());
            if matches!(kind, K::MathCommand | K::Special) && let Some(m) = &math {
                if (m.is_bold_set() || m.is_weight_set()) && !tag.is_weight_set() { tag.set_weight(400); }
                if m.is_italic_set() && !tag.is_style_set() { tag.set_style(pango::Style::Normal); }
            }
        }
        self.style_math(scheme.as_ref());
    }
    fn style_math(&self, scheme: Option<&sourceview5::StyleScheme>) {
        let tag = &self.tags.all[self.tags.math_i()];
        apply_style(tag, first_style(scheme, MATH).as_ref());
        let pct = self.st.borrow().tint.min(100);
        let color = math_color(scheme).or_else(|| self.view.upgrade().map(|v| v.color()));
        if pct > 0 && let Some(c) = color {
            tag.set_background_rgba(Some(&gdk::RGBA::new(c.red(), c.green(), c.blue(), c.alpha() * f32::from(pct) / 100.0)));
        }
    }
    fn on_edit(self: &Rc<Self>, (first, rem, add): (u32, u32, u32), reb: bool) {
        {
            let mut st = self.st.borrow_mut();
            st.mapping = None;
            let (f, e) = (first as usize, (first + rem) as usize);
            if e > st.marks.len() { st.marks.resize(e, STALE); }
            st.marks.splice(f..e, std::iter::repeat_n(STALE, add as usize));
            if reb { st.marks[f..].iter_mut().filter(|m| **m == TAGGED).for_each(|m| *m = STALE); }
        }
        self.queue_idle(0, glib::Priority::HIGH_IDLE);
    }
    fn on_retag(self: &Rc<Self>, lines: Range<u32>) {
        {
            let m = &mut self.st.borrow_mut().marks;
            let e = (lines.end as usize).min(m.len());
            m[(lines.start as usize).min(e)..e].iter_mut().filter(|v| **v == TAGGED).for_each(|v| *v = STALE);
        }
        self.queue_idle(0, glib::Priority::HIGH_IDLE);
    }
    fn queue_idle(self: &Rc<Self>, slot: usize, prio: glib::Priority) {
        if self.st.borrow().idles[slot].is_some() { return; }
        let weak = Rc::downgrade(self);
        let id = glib::idle_add_local_full(prio, move || {
            let Some(h) = weak.upgrade() else { return glib::ControlFlow::Break };
            if slot == 2 {
                let flow = h.run_margin();
                if flow == glib::ControlFlow::Break { h.st.borrow_mut().idles[2] = None; }
                return flow;
            }
            h.st.borrow_mut().idles[slot] = None;
            h.run_visible();
            glib::ControlFlow::Break
        });
        self.st.borrow_mut().idles[slot] = Some(id);
    }
    fn run_visible(self: &Rc<Self>) {
        self.st.borrow_mut().passes += 1;
        let pending = self.timed(|| {
            let w = self.compute_window()?;
            self.tag_lines(w.visible.clone(), None);
            let mut st = self.st.borrow_mut();
            let e = (w.tagged.end as usize).min(st.marks.len());
            let p = st.marks[(w.tagged.start as usize).min(e)..e].iter().any(|&v| v != TAGGED);
            st.window = Some(w);
            Some(p)
        });
        if pending == Some(true) { self.queue_idle(2, glib::Priority::LOW); }
    }
    fn run_margin(&self) -> glib::ControlFlow {
        self.timed(|| {
            let Some(w) = self.compute_window() else { return glib::ControlFlow::Break };
            let done = self.tag_lines(w.visible.clone(), None) && self.tag_lines(w.tagged.clone(), Some(Duration::from_millis(4)));
            self.st.borrow_mut().window = Some(w);
            if done { glib::ControlFlow::Break } else { glib::ControlFlow::Continue }
        })
    }
    fn timed<R>(&self, f: impl FnOnce() -> R) -> R {
        let t = Instant::now();
        let r = f();
        self.st.borrow_mut().work += t.elapsed();
        r
    }
    fn locator(&self, doc: &Document, index: &LineIndex) -> Locator {
        let mut st = self.st.borrow_mut();
        if doc.gtk_lines_match() { st.mapping = None; return Locator::Gtk; }
        if let Some(loc) = &st.mapping { return loc.clone(); }
        let gtk_n = u32::try_from(self.buffer.line_count()).unwrap_or(u32::MAX);
        let loc = Breaks::new(&crate::document::buffer_text(&self.buffer), index, gtk_n)
            .map_or(Locator::Doc, |b| Locator::Breaks(Rc::new(b)));
        st.mapping = Some(loc.clone());
        loc
    }
    fn compute_window(&self) -> Option<TagWindow> {
        let (view, doc) = (self.view.upgrade()?, self.doc.upgrade()?);
        let (index, rect) = (doc.line_index(), view.visible_rect());
        let (loc, count) = (self.locator(&doc, &index), index.line_count());
        let line_of = |it: &gtk::TextIter| loc.line_of(&doc, &index, it);
        let row_h = || (view.pango_context().metrics(None, None).height() / pango::SCALE).max(1);
        if rect.height() <= 0 || rect.width() <= 0 {
            let cached = self.st.borrow().rows;
            let rows = cached.unwrap_or_else(|| {
                let win = view.root().and_then(|r| r.downcast::<gtk::Window>().ok());
                let h = win.map_or(0, |w| if w.height() > 0 { w.height() } else { w.default_height() });
                let r = (if h > 0 { h } else { 1200 } / row_h()).clamp(20, 400) as u32;
                self.st.borrow_mut().rows = Some(r);
                r
            });
            let cur = line_of(&self.buffer.iter_at_mark(&self.buffer.get_insert()));
            let f = cur.saturating_sub(rows / 2).min(count.saturating_sub(1));
            let ls = f..cur.saturating_add(rows).min(count).max(f + 1);
            return Some(TagWindow { visible: ls.clone(), tagged: ls });
        }
        let a = line_of(&view.line_at_y(rect.y()).0);
        let b = line_of(&view.line_at_y(rect.y() + rect.height() - 1).0);
        let mut last = b.min(count.saturating_sub(1)).max(a.min(count));
        let mut first = a.min(last);
        if i64::from(last - first + 1) * 8 > i64::from(rect.height()) {
            let rows = u32::try_from(rect.height() / row_h()).unwrap_or(0).max(1);
            if last - first + 1 > rows * 3 / 2 {
                let cur = line_of(&self.buffer.iter_at_mark(&self.buffer.get_insert()));
                if (first..=last).contains(&cur) { first = cur.saturating_sub(rows).max(first); }
                last = first.saturating_add((rows * 3 / 2).max(10) - 1).min(last);
            }
        }
        let scr = (last - first + 1).max(10);
        Some(TagWindow { visible: first..(last + 1).min(count), tagged: first.saturating_sub(scr)..last.saturating_add(1 + scr).min(count) })
    }
    fn tag_lines(&self, lines: Range<u32>, budget: Option<Duration>) -> bool {
        let Some(doc) = self.doc.upgrade() else { return true };
        let index = doc.line_index();
        let count = index.line_count();
        let lines = lines.start.min(count)..lines.end.min(count);
        let loc = self.locator(&doc, &index);
        let mut scratch = {
            let mut st = self.st.borrow_mut();
            if st.marks.len() != count as usize { st.marks = vec![STALE; count as usize]; }
            if st.marks[lines.start as usize..lines.end as usize].iter().all(|&v| v == TAGGED) { return true; }
            std::mem::take(&mut st.scratch)
        };
        let states = doc.line_states.borrow();
        let prefix;
        let (states, lines) = match states.as_ref() {
            Some(s) => (s, lines),
            None if lines.end > 400 => { self.st.borrow_mut().scratch = scratch; return true; }
            None => {
                let end = self.buffer.iter_at_line(lines.end as i32 + 1).unwrap_or_else(|| self.buffer.end_iter());
                let text = self.buffer.slice(&self.buffer.start_iter(), &end, true);
                let idx = LineIndex::new(&text);
                let mut s = LineStates::new(doc.scan_config());
                s.rebuild(&StrLines { text: &text, index: &idx });
                let exact = text.matches('\n').count() as u32 + u32::from(end.is_end());
                prefix = s;
                (&prefix, lines.start..lines.end.min(exact))
            }
        };
        let (deadline, mut done, mut finished) = (budget.map(|b| Instant::now() + b), 0, true);
        for line in lines {
            let mark = self.st.borrow().marks[line as usize];
            if mark == TAGGED { continue; }
            if done > 0 && deadline.is_some_and(|d| Instant::now() >= d) { finished = false; break; }
            if let Some(ll) = loc.line(&doc, &self.buffer, &index, line) {
                self.tag_line(states, &loc, &ll, (line, mark == STALE), &mut scratch);
            }
            self.st.borrow_mut().marks[line as usize] = TAGGED;
            done += 1;
        }
        self.st.borrow_mut().scratch = scratch;
        finished
    }
    fn tag_line(&self, states: &LineStates, loc: &Locator, ll: &LineLoc, (line, stale): (u32, bool), sc: &mut Scratch) {
        let n = self.tags.all.len();
        sc.tokens.clear();
        states.tokens(line, &ll.text, &mut sc.tokens);
        sc.want.resize_with(n, Vec::new);
        sc.want.iter_mut().for_each(Vec::clear);
        let (mi, nsi, mut wmask, mut in_m) = (self.tags.math_i(), self.tags.no_spell_i(), 0u32, false);
        for (i, t) in sc.tokens.iter().enumerate() {
            let (r, ki) = (t.start..t.end, self.tags.kind_idx[t.kind as usize] as usize);
            if ki < n { push_run(&mut sc.want[ki], r.clone()); wmask |= 1 << ki; }
            if t.kind.no_spell() { push_run(&mut sc.want[nsi], r.clone()); wmask |= 1 << nsi; }
            let nm = sc.tokens.get(i + 1).is_some_and(|nt| is_math(nt.kind));
            in_m = is_math(t.kind) || (t.kind == K::Special && nm && (i == 0 || in_m));
            if in_m { push_run(&mut sc.want[mi], r); wmask |= 1 << mi; }
        }
        let hmask = stale.then(|| self.read_tags(ll, &mut sc.have)).flatten();
        if stale && hmask.is_none() { self.tags.all.iter().for_each(|t| self.buffer.remove_tag(t, &ll.start, &ll.end)); }
        let mut active = wmask | hmask.unwrap_or(0);
        let set = |tag: &gtk::TextTag, rs: &[Range<u32>], add: bool| {
            for r in rs {
                let (s, e) = (loc.at(ll, r.start), loc.at(ll, r.end));
                if add { self.buffer.apply_tag(tag, &s, &e); } else { self.buffer.remove_tag(tag, &s, &e); }
            }
        };
        while active != 0 {
            let i = active.trailing_zeros() as usize;
            active &= active - 1;
            let (tag, want) = (&self.tags.all[i], &sc.want[i]);
            match hmask {
                Some(_) if sc.have[i] == *want => {}
                Some(hm) if hm & (1 << i) == 0 => set(tag, want, true),
                Some(_) if wmask & (1 << i) == 0 => set(tag, &sc.have[i], false),
                Some(_) => { diff_ranges(&sc.have[i], want, &mut sc.rm, &mut sc.ap); set(tag, &sc.rm, false); set(tag, &sc.ap, true); }
                None => set(tag, want, true),
            }
        }
    }
    fn read_tags(&self, ll: &LineLoc, have: &mut Vec<Vec<Range<u32>>>) -> Option<u32> {
        if ll.split { return None; }
        let n = self.tags.all.len();
        have.resize_with(n, Vec::new);
        have.iter_mut().for_each(Vec::clear);
        let idx = |t: &gtk::TextTag| self.tags.all.iter().position(|x| x == t);
        let (mut open, mut mask) = ([None; 24], 0u32);
        for t in ll.start.tags() { if let Some(i) = idx(&t) { open[i] = Some(0); } }
        let mut it = ll.start;
        while it.forward_to_tag_toggle(None::<&gtk::TextTag>) && it < ll.end {
            let col = it.line_index() as u32;
            for t in it.toggled_tags(false) {
                if let Some(i) = idx(&t) && let Some(s) = open[i].take() { have[i].push(s..col); mask |= 1 << i; }
            }
            for t in it.toggled_tags(true) { if let Some(i) = idx(&t) { open[i] = Some(col); } }
        }
        for (i, s) in open.iter_mut().take(n).enumerate() {
            if let Some(s) = s.take() { have[i].push(s..ll.len); mask |= 1 << i; }
        }
        Some(mask)
    }
}

#[derive(Default)]
#[rustfmt::skip]
struct Scratch { tokens: Vec<Token>, want: Vec<Vec<Range<u32>>>, have: Vec<Vec<Range<u32>>>, rm: Vec<Range<u32>>, ap: Vec<Range<u32>> }

#[rustfmt::skip]
fn opt_min(a: Option<u32>, b: Option<u32>) -> Option<u32> { match (a, b) { (Some(x), Some(y)) => Some(x.min(y)), (x, y) => x.or(y) } }

#[rustfmt::skip]
fn diff_ranges(have: &[Range<u32>], want: &[Range<u32>], rm: &mut Vec<Range<u32>>, ap: &mut Vec<Range<u32>>) {
    rm.clear(); ap.clear();
    let (mut i, mut j, mut pos) = (0, 0, 0u32);
    loop {
        while i < have.len() && have[i].end <= pos { i += 1; }
        while j < want.len() && want[j].end <= pos { j += 1; }
        let (h, w) = (have.get(i), want.get(j));
        let Some(next) = opt_min(h.map(|r| r.start), w.map(|r| r.start)) else { break };
        pos = pos.max(next);
        let (in_h, in_w) = (h.is_some_and(|r| r.start <= pos), w.is_some_and(|r| r.start <= pos));
        let bnd = |r: Option<&Range<u32>>, on| r.map(|r| if on { r.end } else { r.start });
        let end = opt_min(bnd(h, in_h), bnd(w, in_w)).unwrap();
        if in_h && !in_w { push_run(rm, pos..end); } else if !in_h && in_w { push_run(ap, pos..end); }
        pos = end;
    }
}

#[rustfmt::skip]
struct LineLoc { start: gtk::TextIter, end: gtk::TextIter, text: String, len: u32, split: bool }
#[derive(Clone)]
enum Locator {
    Gtk,
    Breaks(Rc<Breaks>),
    Doc,
}
struct Breaks(Vec<usize>, Vec<u32>);

#[rustfmt::skip]
impl Breaks {
    fn new(text: &str, index: &LineIndex, gtk_lines: u32) -> Option<Self> {
        let b = text.as_bytes();
        let mut at: Vec<usize> = text.match_indices(['\r', '\u{2029}']).map(|(i, _)| i)
            .filter(|&i| b[i] != b'\r' || b.get(i + 1) != Some(&b'\n')).collect();
        at.sort_unstable();
        if index.line_count().checked_add(u32::try_from(at.len()).ok()?) != Some(gtk_lines) { return None; }
        let after = at.iter().zip(0u32..).map(|(&p, k)| index.line_of(p) + k + 1).collect();
        Some(Self(at, after))
    }
}

#[rustfmt::skip]
impl Locator {
    fn line(&self, doc: &Document, buf: &sourceview5::Buffer, idx: &LineIndex, line: u32) -> Option<LineLoc> {
        if line >= idx.line_count() { return None; }
        let (off, next) = (idx.line_start(line), if line + 1 < idx.line_count() { idx.line_start(line + 1) } else { idx.text_len() });
        let (start, end, split) = match self {
            Self::Gtk => {
                let s = buf.iter_at_line(i32::try_from(line).ok()?)?;
                let mut e = s;
                if !e.forward_line() { e = buf.end_iter(); }
                (s, e, false)
            }
            Self::Breaks(b) => {
                let gtk = |l, at| i32::try_from(l + b.0.partition_point(|&p| p < at) as u32).ok().and_then(|g| buf.iter_at_line(g));
                let e = if line + 1 < idx.line_count() { gtk(line + 1, next)? } else { buf.end_iter() };
                let sp = b.0.get(b.0.partition_point(|&p| p < off)).is_some_and(|&p| p < next);
                (gtk(line, off)?, e, sp)
            }
            Self::Doc => (doc.iter_at_byte(off)?, doc.iter_at_byte(next)?, true),
        };
        let mut text = buf.slice(&start, &end, true).to_string();
        let len = text.len() as u32;
        if text.ends_with('\n') { text.pop(); }
        Some(LineLoc { start, end, text, len, split })
    }
    fn at(&self, ll: &LineLoc, col: u32) -> gtk::TextIter {
        if col >= ll.len || (ll.split && col as usize > ll.text.len()) { return ll.end; }
        let mut it = ll.start;
        if !ll.split { it.set_line_index(col as i32); }
        else { let n = ll.text.get(..col as usize).map_or(0, |t| t.chars().count()); it.forward_chars(i32::try_from(n).unwrap_or(i32::MAX)); }
        it
    }
    fn line_of(&self, doc: &Document, idx: &LineIndex, it: &gtk::TextIter) -> u32 {
        let (g, max) = (u32::try_from(it.line()).unwrap_or(0), idx.line_count().saturating_sub(1));
        match self {
            Self::Gtk => g.min(max),
            Self::Breaks(b) => (g - b.1.partition_point(|&s| s <= g) as u32).min(max),
            Self::Doc => idx.line_of(doc.byte_offset(it)),
        }
    }
}

#[rustfmt::skip]
pub fn phantom_context(view: &TexView, line: u32) -> Option<Context> {
    highlighter_for(view)?;
    let doc = view.document()?;
    let idx = doc.line_index();
    if line < idx.line_count() {
        return Some(doc.line_states.borrow().as_ref().map_or(Context::Text, |s| s.context_at(line, "", 0)));
    }
    let len = idx.text_len();
    drop(idx);
    Some(doc.context_at_byte(len))
}
#[rustfmt::skip]
pub fn phantom_syntax(view: &TexView, text: &str, start_ctx: &Context) -> TextSyntax {
    let cfg = view.document().map_or_else(|| Arc::new(ScanConfig::default()), |d| d.scan_config());
    let sc = view.buffer().downcast::<sourceview5::Buffer>().ok().and_then(|b| b.style_scheme());
    TextSyntax::new(text, start_ctx, cfg, sc.as_ref())
}
#[rustfmt::skip]
pub fn attrs_for(text: &str, start_ctx: &Context, scheme: Option<&sourceview5::StyleScheme>) -> pango::AttrList {
    let (syn, attrs, idx) = (TextSyntax::new(text, start_ctx, Arc::default(), scheme), pango::AttrList::new(), LineIndex::new(text));
    for l in 0..idx.line_count() { let r = idx.line_range(l); syn.insert_attrs(&attrs, l, &text[r.clone()], r.start as u32); }
    attrs
}

pub struct TextSyntax {
    states: Option<LineStates>,
    styles: Rc<Vec<Vec<pango::Attribute>>>,
    tokens: RefCell<Vec<Token>>,
}
#[rustfmt::skip]
impl TextSyntax {
    pub fn new(text: &str, start_ctx: &Context, cfg: Arc<ScanConfig>, scheme: Option<&sourceview5::StyleScheme>) -> Self {
        let (prefix, index) = (context_prefix(start_ctx), LineIndex::new(text));
        let mut states = SPARE_STATES.with_borrow_mut(Option::take)
            .filter(|s| Arc::ptr_eq(s.config(), &cfg) || **s.config() == *cfg)
            .unwrap_or_else(|| LineStates::new(cfg));
        states.rebuild(&Prefixed(&prefix, text, &index));
        let cached = ATTR_STYLES.with_borrow(|c| c.as_ref().filter(|(s, _)| s.as_ref() == scheme).map(|(_, v)| v.clone()));
        let styles = cached.unwrap_or_else(|| {
            let v = Rc::new(SPECS.iter().map(|s| style_attrs(first_style(scheme, s.2).as_ref())).collect());
            ATTR_STYLES.with_borrow_mut(|c| *c = Some((scheme.cloned(), Rc::clone(&v))));
            v
        });
        Self { states: Some(states), styles, tokens: RefCell::default() }
    }
    pub fn insert_attrs(&self, attrs: &pango::AttrList, line: u32, text: &str, base: u32) {
        let Some(states) = &self.states else { return };
        let mut toks = self.tokens.borrow_mut();
        toks.clear();
        states.tokens(line + 1, text, &mut toks);
        let len = text.len() as u32;
        for t in toks.iter() {
            let (s, e) = (t.start.min(len), t.end.min(len));
            if s < e {
                for a in &self.styles[t.kind as usize] {
                    let mut a = a.clone(); a.set_start_index(base + s); a.set_end_index(base + e); attrs.insert(a);
                }
            }
        }
    }
}
#[rustfmt::skip]
impl Drop for TextSyntax {
    fn drop(&mut self) {
        if let Some(s) = self.states.take().filter(|s| s.line_count() <= 10_000) { SPARE_STATES.with_borrow_mut(|sp| *sp = Some(s)); }
    }
}

#[rustfmt::skip]
fn style_attrs(style: Option<&sourceview5::Style>) -> Vec<pango::Attribute> {
    let Some(s) = style else { return Vec::new() };
    let (mut out, ch) = (Vec::new(), |v: f32| (v.clamp(0.0, 1.0) * 65535.0).round() as u16);
    if s.is_foreground_set() && let Some(c) = s.foreground().and_then(|c| gdk::RGBA::parse(c.as_str()).ok()) {
        out.push(pango::AttrColor::new_foreground(ch(c.red()), ch(c.green()), ch(c.blue())).upcast());
    }
    let w = s.is_weight_set().then(|| s.weight())
        .or_else(|| s.is_bold_set().then(|| if s.is_bold() { pango::Weight::Bold } else { pango::Weight::Normal }));
    if let Some(w) = w { out.push(pango::AttrInt::new_weight(w).upcast()); }
    if s.is_italic_set() {
        out.push(pango::AttrInt::new_style(if s.is_italic() { pango::Style::Italic } else { pango::Style::Normal }).upcast());
    }
    if s.is_underline_set() { out.push(pango::AttrInt::new_underline(s.pango_underline()).upcast()); }
    if s.is_strikethrough_set() { out.push(pango::AttrInt::new_strikethrough(s.is_strikethrough()).upcast()); }
    out
}

struct Prefixed<'a>(&'a str, &'a str, &'a LineIndex);
#[rustfmt::skip]
impl Lines for Prefixed<'_> {
    fn line_count(&self) -> u32 { self.2.line_count() + 1 }
    fn line(&self, i: u32) -> Cow<'_, str> { Cow::Borrowed(i.checked_sub(1).map_or(self.0, |l| &self.1[self.2.line_range(l)])) }
}

#[rustfmt::skip]
fn context_prefix(ctx: &Context) -> String {
    match ctx {
        Context::Text | Context::CommandName { .. } => String::new(),
        Context::Math { env: Some(e), .. } => format!("\\begin{{{e}}}"),
        Context::Math { display: true, env: None } => "\\[".into(),
        Context::Math { display: false, env: None } => "$".into(),
        Context::TextInMath => "$\\text{".into(),
        Context::Comment => "\\begin{comment}".into(),
        Context::Verbatim => "\\begin{verbatim}".into(),
        Context::Arg { cmd, idx, kind, .. } => format!("\\{cmd}{}{}", "{}".repeat(usize::from(*idx)), if *kind == ArgKind::Key { "[" } else { "{" }),
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
#[rustfmt::skip]
mod tests {
    use super::*;
    fn tokens_of(line: &str, ctx: &Context) -> Vec<Token> {
        let (idx, pre, mut st, mut out) = (LineIndex::new(line), context_prefix(ctx), LineStates::new(Arc::default()), Vec::new());
        st.rebuild(&Prefixed(&pre, line, &idx)); st.tokens(1, line, &mut out); out
    }
    #[test]
    fn specs_breaks_spans_diff_and_syntax() {
        for (i, &(k, tag, st)) in SPECS.iter().enumerate() {
            let m = matches!(k, K::Math | K::MathDelim);
            assert!(k as usize == i && tag.is_none() == (st.is_empty() || m) && (!m || st == MATH));
        }
        let names: Vec<_> = SPECS.iter().filter_map(|s| s.1).collect();
        let mut uniq = names.clone(); uniq.sort_unstable(); uniq.dedup();
        assert_eq!(uniq.len(), names.len());
        assert!(!names.contains(&MATH_TAG) && !names.contains(&NO_SPELL_TAG));

        let text = "a\rb\nc\u{2029}d\r\ne";
        let idx = LineIndex::new(text);
        assert!(Breaks::new(text, &idx, 4).is_none());
        let b = Breaks::new(text, &idx, 5).unwrap();
        assert_eq!(b.0, [1, 5]);
        assert_eq!((0..5).map(|g| g - b.1.partition_point(|&s| s <= g) as u32).collect::<Vec<_>>(), [0, 0, 1, 1, 2]);
        assert_eq!((0..3).map(|l| l + b.0.partition_point(|&p| p < idx.line_start(l)) as u32).collect::<Vec<_>>(), [0, 2, 4]);

        let runs = |line: &str, ctx: &Context| {
            let (toks, mut ns, mut m, mut in_m) = (tokens_of(line, ctx), Vec::new(), Vec::new(), false);
            for (i, t) in toks.iter().enumerate() {
                if t.kind.no_spell() { push_run(&mut ns, t.start..t.end); }
                let nm = toks.get(i + 1).is_some_and(|n| is_math(n.kind));
                in_m = is_math(t.kind) || (t.kind == K::Special && nm && (i == 0 || in_m));
                if in_m { push_run(&mut m, t.start..t.end); }
            }
            (ns, m)
        };
        let line = r"Let $x &= \alpha$ by \cite{k}~\ref{a}.";
        let (ns, m) = runs(line, &Context::Text);
        let sl = |rs: Vec<Range<u32>>| rs.into_iter().map(|r| &line[r.start as usize..r.end as usize]).collect::<Vec<_>>();
        assert_eq!((sl(ns), sl(m)), (vec![r"$x &= \alpha$", r"\cite{k}~\ref{a}"], vec![r"$x &= \alpha$"]));
        let math = |d, e: Option<&str>| Context::Math { display: d, env: e.map(Into::into) };
        assert_eq!((runs(r"  &= x \\", &math(true, Some("align"))).1, runs(r"a & b~$y$", &Context::Text).1), (vec![0..9], vec![6..9]));

        let (mut rm, mut ap) = (Vec::new(), Vec::new());
        for (h, w, er, ea) in [
            (&[0..5][..], &[0..5][..], &[][..], &[][..]), (&[0..5], &[0..2, 2..5], &[], &[]),
            (&[0..6], &[0..7], &[], &[6..7]), (&[4..7], &[4..7, 8..12], &[], &[8..12]),
            (&[2..10], &[4..6, 8..12], &[2..4, 6..8], &[10..12]), (&[0..3, 5..8], &[0..8], &[], &[3..5]),
        ] { diff_ranges(h, w, &mut rm, &mut ap); assert_eq!((rm.as_slice(), ap.as_slice()), (er, ea)); }

        for ctx in [Context::Text, math(true, Some("align*")), math(true, None), math(false, None), Context::TextInMath, Context::Verbatim, Context::Comment] {
            let t = format!("{}\nx", context_prefix(&ctx));
            let (idx, mut st) = (LineIndex::new(&t), LineStates::new(Arc::default()));
            st.rebuild(&StrLines { text: &t, index: &idx });
            assert_eq!(st.context_at(1, "x", 0), ctx);
        }
        let cite = Context::Arg { cmd: "cite".into(), idx: 0, kind: ArgKind::Cite, start: 0 };
        assert_eq!(tokens_of("key1,key2}", &cite)[0].kind, K::CiteArg);
        let syn = TextSyntax::new("a \\emph{b}\n$x$ % c\n", &Context::Text, Arc::default(), None);
        let attrs = pango::AttrList::new();
        syn.insert_attrs(&attrs, 0, "a \\emph{b}", 0);
        assert!(attrs.attributes().is_empty());
        let syn = TextSyntax::new("x$ y", &math(false, None), Arc::default(), None);
        let mut toks = Vec::new();
        syn.states.as_ref().unwrap().tokens(1, "x$ y", &mut toks);
        assert_eq!(toks.iter().map(|t| t.kind).collect::<Vec<_>>(), [K::Math, K::MathDelim, K::Text]);
    }
}
