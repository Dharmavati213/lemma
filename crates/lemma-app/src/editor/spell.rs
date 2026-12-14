//! Lazy LaTeX-aware spell checking via `libspelling`, edge-word backfill, and prose filtering.

use super::{
    Editor, TexView,
    highlight::{self, NO_SPELL_TAG},
};
use crate::app::{self, ShortcutGroup};
use crate::document::{Document, ObserverId};
use crate::ui::{Debouncer, IdleCoalescer, SignalGroup, add_action};
use crate::{hooks::HookId, settings::ConfigFile, weak_cb, window::WindowState};
use gtk::{gdk, prelude::*};
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::{Duration, SystemTime};

pub const TOGGLE_ACTION: &str = "toggle-spell";
pub const NEXT_ACTION: &str = "spell-next";
pub const PREV_ACTION: &str = "spell-prev";
const EDGE_DEBOUNCE: Duration = Duration::from_millis(40);
const OFFSCREEN_RECHECK_MARGIN: u32 = 500;

type Asked = (gtk::TextIter, gtk::TextIter, String);
type Late = Vec<(gtk::TextMark, gtk::TextMark, usize)>;
type Stamp = (u64, Option<SystemTime>);

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

struct SharedDict(libspelling::Dictionary);
unsafe impl Send for SharedDict {}
impl SharedDict {
    fn ignore_word(&self, word: &str) {
        self.0.ignore_word(word);
    }
    fn contains_word(&self, word: &str) -> bool {
        self.0.contains_word(word)
    }
}

#[rustfmt::skip]
fn shared_dict(c: &libspelling::Checker) -> Option<libspelling::Dictionary> {
    let (lang, p) = (c.language()?, c.provider());
    p.load_dictionary(&lang).filter(|d| p.load_dictionary(&lang).as_ref() == Some(d))
}

#[rustfmt::skip]
pub fn list_words(text: &str) -> Vec<String> {
    let (mut seen, mut out) = (HashSet::new(), Vec::new());
    let mut add = |w: String| { if seen.insert(w.clone()) { out.push(w); } };
    for part in text.split(|c: char| c.is_whitespace() || c == '-' || c == '\u{feff}') {
        let mut ch = part.chars();
        let Some(first) = ch.next() else { continue };
        if ch.next().is_none() { continue; }
        add(part.to_owned());
        if first.is_uppercase() { add(format!("{part}'s")); add(format!("{part}’s")); }
    }
    out
}

#[rustfmt::skip]
fn read_lists(lists: Vec<(PathBuf, Option<Stamp>)>) -> Vec<(PathBuf, Stamp, Vec<String>)> {
    let mut out = Vec::new();
    for (path, known) in lists {
        let Some(now) = std::fs::metadata(&path).ok().filter(|m| m.is_file()).map(|m| (m.len(), m.modified().ok())) else {
            tracing::debug!("spell: no word list at {}", path.display()); continue;
        };
        if known == Some(now) { continue; }
        if now.0 > 16 << 20 { tracing::warn!("spell: {} is too large to read as a word list", path.display()); continue; }
        match std::fs::read(&path) {
            Ok(b) => out.push((path, now, list_words(&String::from_utf8_lossy(&b)))),
            Err(e) => tracing::warn!("spell: cannot read {}: {e}", path.display()),
        }
    }
    out
}

thread_local! {
    static LOADED: RefCell<HashMap<String, HashMap<PathBuf, Stamp>>> = RefCell::new(HashMap::new());
    static WINDOWS: RefCell<Vec<Rc<WindowSpell>>> = const { RefCell::new(Vec::new()) };
}

#[rustfmt::skip]
async fn load_lists(checker: libspelling::Checker, lang: String, lists: Vec<PathBuf>) -> usize {
    let wanted: Vec<_> = LOADED.with_borrow(|m| {
        let k = m.get(&lang);
        lists.iter().map(|p| (p.clone(), k.and_then(|k| k.get(p)).copied())).collect()
    });
    let read = gio::spawn_blocking(move || read_lists(wanted)).await.unwrap_or_default();
    let words: Vec<String> = read.iter().flat_map(|(_, _, ws)| ws.iter().cloned()).collect();
    let added = words.len();
    if !words.is_empty() {
        match shared_dict(&checker).map(SharedDict) {
            Some(dict) => if gio::spawn_blocking(move || words.iter().for_each(|w| dict.ignore_word(w))).await.is_err() {
                tracing::warn!("the spelling word lists were not all taken");
            },
            None => words.iter().for_each(|w| checker.ignore_word(w)),
        }
    }
    LOADED.with_borrow_mut(|m| { let e = m.entry(lang).or_default(); read.into_iter().for_each(|(p, st, _)| { e.insert(p, st); }); });
    added
}

#[rustfmt::skip]
async fn load_and_recheck(c: libspelling::Checker, lang: String, lists: Vec<PathBuf>) {
    if load_lists(c, lang.clone(), lists).await > 0 { recheck_language(&lang); }
}

#[rustfmt::skip]
fn recheck_language(lang: &str) {
    let adapters: Vec<_> = WINDOWS.with_borrow(|ws| {
        ws.iter().flat_map(|w| w.live_editors()).filter_map(|e| {
            let c = e.checking.borrow(); let a = &c.as_ref()?.adapter;
            (a.is_enabled() && a.language().as_deref() == Some(lang)).then(|| a.clone())
        }).collect()
    });
    adapters.iter().for_each(|a| a.invalidate_all());
}

#[rustfmt::skip]
fn resolve_language(wanted: &str) -> Option<(String, Option<String>)> {
    let p = libspelling::Provider::default();
    if !wanted.is_empty() && p.supports_language(wanted) { return Some((wanted.to_owned(), None)); }
    let fb = p.default_code()?.to_string();
    p.supports_language(&fb)
        .then(|| (fb.clone(), Some(format!("Spell checking: no dictionary for “{wanted}” is installed; using {fb}"))))
}

#[rustfmt::skip]
fn word_char(c: char) -> bool { c.is_alphanumeric() || c == '’' }
#[rustfmt::skip]
pub(crate) fn configured_lists(state: &WindowState) -> Vec<PathBuf> {
    let home = state.paths.as_ref().map(|p| p.home.clone()).or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    state.config.spell.word_lists.iter().map(|p| home.as_ref().map_or_else(|| p.clone(), |h| lemma_config::expand_tilde(p, h))).collect()
}
#[rustfmt::skip]
fn del_mark(buf: &sourceview5::Buffer, m: &gtk::TextMark) { if !m.is_deleted() { buf.delete_mark(m); } }

#[derive(Default)]
#[rustfmt::skip]
struct EdgeState {
    no_spell: Option<gtk::TextTag>, dirty: Option<(i32, i32)>, ends: Vec<gtk::TextMark>,
    skipped: Option<gtk::TextMark>, dict: Option<(String, Option<libspelling::Dictionary>)>,
    late: HashMap<u64, Late>, passes: u64, epoch: u64, signals: SignalGroup,
}

#[rustfmt::skip]
struct EdgeWords {
    buffer: sourceview5::Buffer, adapter: glib::WeakRef<libspelling::TextBufferAdapter>,
    tag: gtk::TextTag, debounce: Debouncer, busy: Cell<bool>, st: RefCell<EdgeState>,
}

#[rustfmt::skip]
impl EdgeWords {
    fn new(buf: &sourceview5::Buffer, adapter: &libspelling::TextBufferAdapter) -> Option<Rc<Self>> {
        let edges = Rc::new(Self {
            buffer: buf.clone(), adapter: adapter.downgrade(), tag: adapter.tag()?,
            debounce: Debouncer::new(), busy: Cell::new(false), st: RefCell::default(),
        });
        let mut s = SignalGroup::new();
        let i1 = buf.connect_insert_text(weak_cb!(&edges, |e, _, at, text| {
            let (o, len) = (at.offset(), i32::try_from(text.chars().count()).unwrap_or(i32::MAX));
            e.mark(o.saturating_sub(1), o.saturating_add(len).saturating_add(1));
        }));
        let i2 = buf.connect_delete_range(weak_cb!(&edges, |e, _, a, b| e.mark(a.offset().saturating_sub(1), b.offset().saturating_add(1))));
        let i3 = buf.connect_apply_tag(weak_cb!(&edges, |e, _, t, a, b| e.tag_changed(t, a, b)));
        let i4 = buf.connect_remove_tag(weak_cb!(&edges, |e, b, t, a, z| {
            if *t == e.tag && !e.busy.get() {
                let m = b.create_mark(None, z, true);
                e.st.borrow_mut().ends.push(m);
            }
            e.tag_changed(t, a, z);
        }));
        let i5 = buf.connect_cursor_position_notify(weak_cb!(&edges, |e, b| {
            let Some(m) = e.st.borrow().skipped.clone() else { return };
            let (a, z) = e.scan_word(&b.iter_at_mark(&m), true, true);
            if !(a.offset()..=z.offset()).contains(&b.cursor_position()) {
                { let mut st = e.st.borrow_mut(); st.skipped = None; st.ends.push(m); }
                e.mark(a.offset(), z.offset());
            }
        }));
        for id in [i1, i2, i3, i4, i5] { s.push(buf, id); }
        edges.st.borrow_mut().signals = s;
        Some(edges)
    }
    fn tag_changed(self: &Rc<Self>, tag: &gtk::TextTag, a: &gtk::TextIter, b: &gtk::TextIter) {
        if !self.busy.get() && (*tag == self.tag || self.no_spell().is_some_and(|n| n == *tag)) {
            self.mark(a.offset().saturating_sub(1), b.offset().saturating_add(1));
        }
    }
    fn no_spell(&self) -> Option<gtk::TextTag> {
        let mut st = self.st.borrow_mut();
        if st.no_spell.is_none() { st.no_spell = self.buffer.tag_table().lookup(NO_SPELL_TAG); }
        st.no_spell.clone()
    }
    fn mark(self: &Rc<Self>, first: i32, last: i32) {
        { let mut st = self.st.borrow_mut(); st.dirty = Some(match st.dirty { Some((a, b)) => (a.min(first), b.max(last)), None => (first, last) }); }
        let weak = Rc::downgrade(self);
        self.debounce.trigger(EDGE_DEBOUNCE, move || { if let Some(e) = weak.upgrade() { e.run(); } });
    }
    fn bump(&self) { let mut st = self.st.borrow_mut(); st.epoch = st.epoch.wrapping_add(1); }
    fn run(self: &Rc<Self>) {
        let Some((first, last)) = self.st.borrow_mut().dirty.take() else { return };
        let Some(checker) = self.adapter.upgrade().filter(|a| a.is_enabled()).and_then(|a| a.checker()) else {
            let ends = std::mem::take(&mut self.st.borrow_mut().ends);
            ends.iter().for_each(|m| del_mark(&self.buffer, m));
            return;
        };
        let (ns, max_off) = (self.no_spell(), self.buffer.char_count());
        let first = first.clamp(0, max_off);
        let mut it = self.buffer.iter_at_offset(first);
        while it.offset() > 0 && { let mut p = it; p.backward_char() && word_char(p.char()) } { it.backward_char(); }
        let mut end = self.buffer.iter_at_offset(last.clamp(first, max_off));
        while !end.is_end() && word_char(end.char()) { end.forward_char(); }
        if !end.is_end() { end.forward_char(); }
        let (cursor, mut asked) = (self.buffer.cursor_position(), Vec::new());
        self.busy.set(true);
        if it.offset() == 0 {
            let (a, z) = self.scan_word(&self.buffer.start_iter(), false, true);
            self.check_range(&a, &z, cursor, &mut asked);
        }
        let ends = std::mem::take(&mut self.st.borrow_mut().ends);
        for m in ends {
            if !m.is_deleted() {
                let (a, z) = self.scan_word(&self.buffer.iter_at_mark(&m), true, true);
                del_mark(&self.buffer, &m);
                self.check_range(&a, &z, cursor, &mut asked);
            }
        }
        if let Some(ns) = ns {
            while it < end {
                if !it.starts_tag(Some(&ns)) {
                    if !it.forward_to_tag_toggle(Some(&ns)) { break; }
                    continue;
                }
                let (a, z) = self.scan_word(&it, true, false);
                self.check_range(&a, &z, cursor, &mut asked);
                if !it.forward_to_tag_toggle(Some(&ns)) { break; }
            }
        }
        self.decide(asked, &checker);
        self.busy.set(false);
    }
    fn decide(self: &Rc<Self>, asked: Vec<Asked>, checker: &libspelling::Checker) {
        if asked.is_empty() { return; }
        let (mut unique, mut by_word) = (Vec::<String>::new(), HashMap::<String, usize>::new());
        let Some(dict) = self.shared_dict(checker) else {
            let mut res = Vec::new();
            for (s, e, w) in &asked {
                let i = *by_word.entry(w.clone()).or_insert_with(|| { res.push(!checker.check_word(w)); unique.push(w.clone()); unique.len() - 1 });
                self.flag(s, e, res[i]);
            }
            return;
        };
        let mut late: Late = Vec::with_capacity(asked.len());
        for (s, e, w) in asked {
            let i = *by_word.entry(w.clone()).or_insert_with(|| { unique.push(w); unique.len() - 1 });
            late.push((self.buffer.create_mark(None, &s, true), self.buffer.create_mark(None, &e, false), i));
        }
        let (pass, epoch) = { let mut st = self.st.borrow_mut(); st.passes += 1; let p = st.passes; st.late.insert(p, late); (p, st.epoch) };
        let dict = SharedDict(dict);
        let ans = gio::spawn_blocking(move || { let bad: Vec<bool> = unique.iter().map(|w| !dict.contains_word(w)).collect(); (unique, bad) });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let (unique, bad) = ans.await.unwrap_or_default();
            if let Some(e) = weak.upgrade() { e.decide_late(pass, epoch, &unique, &bad); }
        });
    }
    fn decide_late(&self, pass: u64, epoch: u64, unique: &[String], bad: &[bool]) {
        let (late, cur_epoch) = { let mut st = self.st.borrow_mut(); (st.late.remove(&pass), st.epoch) };
        let Some(late) = late else { return };
        let apply = cur_epoch == epoch && self.adapter.upgrade().is_some_and(|a| a.is_enabled());
        let (cursor, prev) = (self.buffer.cursor_position(), self.busy.replace(true));
        for (s, e, idx) in late {
            if apply && !s.is_deleted() && !e.is_deleted() && let (Some(w), Some(&is_bad)) = (unique.get(idx), bad.get(idx)) {
                let (a, z) = (self.buffer.iter_at_mark(&s), self.buffer.iter_at_mark(&e));
                if self.buffer.text(&a, &z, false) == *w {
                    if (a.offset()..=z.offset()).contains(&cursor) { self.skip(&z); } else { self.flag(&a, &z, is_bad); }
                }
            }
            del_mark(&self.buffer, &s); del_mark(&self.buffer, &e);
        }
        self.busy.set(prev);
    }
    fn shared_dict(&self, checker: &libspelling::Checker) -> Option<libspelling::Dictionary> {
        let lang = checker.language()?;
        let mut st = self.st.borrow_mut();
        if let Some((known, dict)) = &st.dict && known.as_str() == lang.as_str() { return dict.clone(); }
        let dict = shared_dict(checker);
        st.dict = Some((lang.to_string(), dict.clone()));
        dict
    }
    fn scan_word(&self, at: &gtk::TextIter, back: bool, fwd: bool) -> (gtk::TextIter, gtk::TextIter) {
        let ns = self.no_spell();
        let ok = |i: &gtk::TextIter| word_char(i.char()) && !ns.as_ref().is_some_and(|t| i.has_tag(t));
        let (mut s, mut e) = (*at, *at);
        if back { loop { let mut p = s; if !p.backward_char() || !ok(&p) { break; } s = p; } }
        if fwd { while !e.is_end() && ok(&e) { e.forward_char(); } }
        (s, e)
    }
    fn check_range(&self, start: &gtk::TextIter, end: &gtk::TextIter, cursor: i32, asked: &mut Vec<Asked>) {
        let (mut s, mut e) = (*start, *end);
        while s < e && s.char() == '’' { s.forward_char(); }
        while s < e && { let mut l = e; l.backward_char(); l.char() == '’' } { e.backward_char(); }
        if e.offset() - s.offset() < 2 { return; }
        if (s.offset()..=e.offset()).contains(&cursor) { return self.skip(&e); }
        let w = self.buffer.text(&s, &e, false).to_string();
        if w.chars().any(char::is_numeric) { self.flag(&s, &e, false); } else { asked.push((s, e, w)); }
    }
    fn skip(&self, end: &gtk::TextIter) {
        let m = self.buffer.create_mark(None, end, true);
        let old = self.st.borrow_mut().skipped.replace(m);
        if let Some(old) = old { del_mark(&self.buffer, &old); }
    }
    fn flag(&self, s: &gtk::TextIter, e: &gtk::TextIter, misspelled: bool) {
        let mut t = *s;
        let fully = s.has_tag(&self.tag) && (!t.forward_to_tag_toggle(Some(&self.tag)) || t >= *e);
        let partly = fully || { let mut t = *s; t.forward_to_tag_toggle(Some(&self.tag)) && t < *e };
        if misspelled && !fully { self.buffer.apply_tag(&self.tag, s, e); }
        else if !misspelled && partly { self.buffer.remove_tag(&self.tag, s, e); }
    }
    fn shutdown(&self) {
        self.debounce.cancel();
        let mut st = std::mem::take(&mut *self.st.borrow_mut());
        st.epoch = st.epoch.wrapping_add(1);
        st.signals.clear();
        for (s, e, _) in st.late.into_values().flatten() { del_mark(&self.buffer, &s); del_mark(&self.buffer, &e); }
        st.ends.iter().for_each(|m| del_mark(&self.buffer, m));
        if let Some(m) = st.skipped { del_mark(&self.buffer, &m); }
    }
}

#[rustfmt::skip]
struct ProseFilter {
    editor: Weak<Editor>, doc: Weak<Document>, buffer: sourceview5::Buffer,
    tokens: RefCell<(u64, u32, Vec<lemma_syntax::Token>)>, pending: Cell<Option<(u32, u32)>>,
    idle: IdleCoalescer, signals: RefCell<SignalGroup>, observers: RefCell<Vec<ObserverId>>,
}

#[rustfmt::skip]
impl ProseFilter {
    fn new(editor: &Rc<Editor>, tag: gtk::TextTag) -> Option<Rc<Self>> {
        highlight::highlighter(editor)?;
        let doc = editor.document();
        let f = Rc::new(Self {
            editor: Rc::downgrade(editor), doc: Rc::downgrade(doc), buffer: editor.buffer().clone(),
            tokens: RefCell::new((u64::MAX, 0, Vec::new())), pending: Cell::new(None),
            idle: IdleCoalescer::new(), signals: RefCell::default(), observers: RefCell::default(),
        });
        let weak = Rc::downgrade(&f);
        let id = f.buffer.connect_apply_tag(move |buf, t, s, e| {
            if *t == tag && weak.upgrade().is_some_and(|f| !f.is_prose(s, e)) { buf.stop_signal_emission_by_name("apply-tag"); }
        });
        f.signals.borrow_mut().push(&f.buffer, id);
        f.observers.replace(vec![
            doc.connect_lines_changed(weak_cb!(&f, |f, a, r, add| f.lines_changed(a, r, add))),
            doc.connect_retag(weak_cb!(&f, |f, ls| f.retagged(ls))),
        ]);
        Some(f)
    }
    fn is_prose(&self, start: &gtk::TextIter, end: &gtk::TextIter) -> bool {
        let Some(doc) = self.doc.upgrade().filter(|d| d.gtk_lines_match()) else { return true };
        let Ok(states) = doc.line_states.try_borrow() else { return true };
        let Some(states) = states.as_ref() else { return true };
        let count = doc.line_index().line_count();
        let (first, last) = (start.line().max(0) as u32, end.line().max(0) as u32);
        let mut cached = self.tokens.borrow_mut();
        for line in first..=last.min(count.saturating_sub(1)) {
            let from = if line == first { start.line_index().max(0) as u32 } else { 0 };
            let to = if line == last { end.line_index().max(0) as u32 } else { u32::MAX };
            if cached.0 != doc.version() || cached.1 != line {
                let Some(text) = doc.line_text(line) else { return true };
                cached.2.clear(); states.tokens(line, &text, &mut cached.2); (cached.0, cached.1) = (doc.version(), line);
            }
            if cached.2.iter().any(|t| t.kind.no_spell() && t.start < to && from < t.end) { return false; }
        }
        true
    }
    fn lines_changed(&self, first: u32, rem: u32, add: u32) {
        let Some((s, e)) = self.pending.get() else { return };
        let map = |l: u32, p: u32| if l >= first + rem { l - rem + add } else if l > first { p } else { l };
        self.pending.set(Some((map(s, first), map(e, first + add))));
    }
    fn retagged(self: &Rc<Self>, lines: Range<u32>) {
        if lines.contains(&self.tokens.borrow().1) { self.tokens.borrow_mut().0 = u64::MAX; }
        let r = match self.pending.get() { Some((s, e)) => (s.min(lines.start), e.max(lines.end)), None => (lines.start, lines.end) };
        self.pending.set(Some(r));
        let weak = Rc::downgrade(self);
        self.idle.schedule(glib::Priority::DEFAULT_IDLE, move || { if let Some(f) = weak.upgrade() { f.recheck(); } });
    }
    fn recheck(&self) {
        let Some((start, end)) = self.pending.take() else { return };
        let (Some(ed), Some(doc)) = (self.editor.upgrade(), self.doc.upgrade()) else { return };
        let (Some(h), Some(ns)) = (highlight::highlighter(&ed), self.buffer.tag_table().lookup(NO_SPELL_TAG)) else { return };
        if !doc.gtk_lines_match() { return; }
        let (count, win) = (doc.line_index().line_count(), h.window().map_or(0..0, |w| w.tagged));
        let lo = start.max(win.start.saturating_sub(OFFSCREEN_RECHECK_MARGIN));
        let hi = end.min(count).min(win.end.saturating_add(OFFSCREEN_RECHECK_MARGIN));
        let mut line = lo.min(hi);
        while line < hi {
            let skip = |l: u32| win.contains(&l) || h.is_current(l);
            if skip(line) { line += 1; continue; }
            let run = line;
            while line < hi && !skip(line) { line += 1; }
            let Some(from) = self.buffer.iter_at_line(run as i32) else { break };
            let to = self.buffer.iter_at_line(line as i32).filter(|_| line < count).unwrap_or_else(|| self.buffer.end_iter());
            self.buffer.apply_tag(&ns, &from, &to);
            self.buffer.remove_tag(&ns, &from, &to);
        }
    }
    fn shutdown(&self) {
        self.signals.borrow_mut().clear(); self.idle.cancel();
        if let Some(d) = self.doc.upgrade() { self.observers.take().into_iter().for_each(|id| d.disconnect(id)); }
    }
}

#[rustfmt::skip]
struct Checking {
    adapter: libspelling::TextBufferAdapter, menu: gio::MenuModel, controllers: [gtk::EventController; 2],
    signals: SignalGroup, edges: Option<Rc<EdgeWords>>, filter: Option<Rc<ProseFilter>>,
}
#[rustfmt::skip]
struct EditorSpell {
    editor: Weak<Editor>, view: glib::WeakRef<TexView>, checking: RefCell<Option<Checking>>,
    wait_retag: RefCell<Option<(Weak<Document>, ObserverId)>>, epoch: Cell<u64>,
}
#[rustfmt::skip]
struct WindowSpell {
    window: Weak<WindowState>, action: gio::SimpleAction, enabled: Cell<bool>,
    applied: RefCell<lemma_config::SpellCfg>, reported: RefCell<HashSet<String>>,
    editors: RefCell<Vec<Rc<EditorSpell>>>, hook: Cell<Option<HookId>>,
}

#[rustfmt::skip]
fn window_spell(state: &WindowState) -> Option<Rc<WindowSpell>> {
    WINDOWS.with_borrow_mut(|ws| { ws.retain(|w| w.window.strong_count() > 0); ws.iter().find(|w| std::ptr::eq(w.window.as_ptr(), state)).cloned() })
}

#[rustfmt::skip]
fn window_spell_for(state: &Rc<WindowState>) -> Rc<WindowSpell> {
    if let Some(ws) = window_spell(state) { return ws; }
    let on = state.config.spell.enabled;
    let action = gio::SimpleAction::new_stateful(TOGGLE_ACTION, None, &on.to_variant());
    let ws = Rc::new(WindowSpell {
        window: Rc::downgrade(state), action: action.clone(), enabled: Cell::new(on),
        applied: RefCell::new(state.config.spell.clone()), reported: RefCell::default(),
        editors: RefCell::default(), hook: Cell::new(None),
    });
    action.connect_activate(weak_cb!(&ws, |w, _, _| w.set_enabled(!w.enabled.get())));
    action.connect_change_state(weak_cb!(&ws, |w, _, v| if let Some(on) = v.and_then(|v| v.get::<bool>()) { w.set_enabled(on); }));
    state.window.add_action(&action);
    for &(name, lbl, fwd) in &[(NEXT_ACTION, "Next Misspelling", true), (PREV_ACTION, "Previous Misspelling", false)] {
        add_action(&state.window, name, weak_cb!(state, |st| { jump_misspelling(&st, fwd); }));
        app::describe_action(&format!("win.{name}"), lbl, ShortcutGroup::Editing, None);
    }
    app::set_default_accels(state, &[("win.spell-next", &["F7"]), ("win.spell-prev", &["<Shift>F7"])]);
    state.header.menu_view.append(Some("Check Spelling"), Some(&format!("win.{TOGGLE_ACTION}")));
    ws.hook.set(Some(state.connect_config_changed(|st, file| {
        if file == ConfigFile::Config && let Some(w) = window_spell(st) { w.config_changed(st); }
    })));
    state.window.connect_destroy(weak_cb!(&ws, |w, _| w.shutdown()));
    WINDOWS.with_borrow_mut(|l| l.push(ws.clone()));
    ws
}

#[rustfmt::skip]
pub fn attach_after_first_frame(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let is_bib = editor.buffer().language().is_some_and(|l| l.id() == "bibtex")
        || editor.document().path().extension().is_some_and(|e| e.eq_ignore_ascii_case("bib"));
    if is_bib { return; }
    let ws = window_spell_for(state);
    if ws.find(editor).is_some() { return; }
    let entry = Rc::new(EditorSpell {
        editor: Rc::downgrade(editor), view: editor.view().downgrade(),
        checking: RefCell::default(), wait_retag: RefCell::default(), epoch: Cell::new(0),
    });
    ws.editors.borrow_mut().push(entry.clone());
    if ws.enabled.get() { ws.start(state, &entry); }
}

#[rustfmt::skip]
pub fn detach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let Some(ws) = window_spell(state) else { return };
    let removed = {
        let mut eds = ws.editors.borrow_mut();
        eds.iter().position(|e| std::ptr::eq(e.editor.as_ptr(), Rc::as_ptr(editor))).map(|i| eds.remove(i))
    };
    if let Some(e) = removed { stop(&e, Some(editor)); }
}

#[rustfmt::skip]
impl WindowSpell {
    fn find(&self, ed: &Editor) -> Option<Rc<EditorSpell>> { self.editors.borrow().iter().find(|e| std::ptr::eq(e.editor.as_ptr(), ed)).cloned() }
    fn live_editors(&self) -> Vec<Rc<EditorSpell>> { self.editors.borrow_mut().retain(|e| e.editor.strong_count() > 0); self.editors.borrow().clone() }
    fn set_enabled(&self, on: bool) {
        self.action.set_state(&on.to_variant());
        if self.enabled.replace(on) == on { return; }
        let Some(st) = self.window.upgrade() else { return };
        for e in self.live_editors() { if on { self.start(&st, &e); } else { stop(&e, None); } }
    }
    fn config_changed(&self, state: &Rc<WindowState>) {
        let (new, old) = (state.config.spell.clone(), self.applied.replace(state.config.spell.clone()));
        if new.enabled != old.enabled { self.set_enabled(new.enabled); }
        if !self.enabled.get() { return; }
        if new.language != old.language {
            for e in self.live_editors() { stop(&e, None); self.start(state, &e); }
            return;
        }
        let (lists, mut langs) = (configured_lists(state), HashSet::new());
        for e in self.live_editors() {
            let Some(c) = e.checking.borrow().as_ref().and_then(|c| c.adapter.checker()) else { continue };
            let lang = c.language().map(|l| l.to_string()).unwrap_or_default();
            if langs.insert(lang.clone()) { glib::spawn_future_local(load_and_recheck(c, lang, lists.clone())); }
        }
    }
    fn start(&self, state: &Rc<WindowState>, entry: &Rc<EditorSpell>) {
        let (Some(editor), Some(view)) = (entry.editor.upgrade(), entry.view.upgrade()) else { return };
        if entry.checking.borrow().is_some() { return; }
        let Some((lang, msg)) = resolve_language(&state.config.spell.language) else {
            let first = self.reported.borrow_mut().insert(String::new());
            if first { state.toast("Spell checking: no dictionary is installed"); }
            return;
        };
        if let Some(msg) = msg {
            let first = self.reported.borrow_mut().insert(state.config.spell.language.clone());
            if first { tracing::warn!("{msg}"); state.toast(&msg); }
        }
        let (checker, buf) = (libspelling::Checker::new(Some(&libspelling::Provider::default()), Some(&lang)), editor.buffer());
        let adapter = libspelling::TextBufferAdapter::new(buf, &checker);
        adapter.set_enabled(false);
        let menu = adapter.menu_model();
        view.insert_action_group("spelling", Some(&adapter));
        editor.extra_menu().insert_section(0, None, &menu);

        let click = set!(gtk::GestureClick::new(); set_button(gdk::BUTTON_SECONDARY), set_propagation_phase(gtk::PropagationPhase::Capture));
        click.connect_pressed(weak_cb!(&editor, |ed, _, _, x, y| {
            let v = ed.view();
            let (bx, by) = v.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
            prepare_context_menu(&ed, v.iter_at_location(bx, by).as_ref());
        }));
        let mkey = set!(gtk::EventControllerKey::new(); set_name(Some("lemma-spell-menu-key")), set_propagation_phase(gtk::PropagationPhase::Capture));
        let wed = Rc::downgrade(&editor);
        mkey.connect_key_pressed(move |_, k, _, s| { if let Some(ed) = wed.upgrade() { menu_key_pressed(&ed, k, s); } glib::Propagation::Proceed });
        view.add_controller(click.clone()); view.add_controller(mkey.clone());

        let (filter, edges, mut signals) = (adapter.tag().and_then(|t| ProseFilter::new(&editor, t)), EdgeWords::new(buf, &adapter), SignalGroup::new());
        let (win, ew) = (Rc::downgrade(state), edges.as_ref().map(Rc::downgrade));
        let id = adapter.connect_language_notify(move |a| {
            if let Some(e) = ew.as_ref().and_then(Weak::upgrade) { e.bump(); }
            if let (Some(c), Some(l), Some(st)) = (a.checker(), a.language(), win.upgrade()) {
                glib::spawn_future_local(load_and_recheck(c, l.to_string(), configured_lists(&st)));
            }
        });
        signals.push(&adapter, id);
        if let Some(e) = &edges {
            let id = adapter.connect_enabled_notify(weak_cb!(e, |e, a| { e.bump(); if a.is_enabled() { e.mark(0, e.buffer.char_count()); } }));
            signals.push(&adapter, id);
        }
        let epoch = entry.epoch.replace(entry.epoch.get() + 1) + 1;
        entry.checking.replace(Some(Checking { adapter: adapter.clone(), menu, controllers: [click.upcast(), mkey.upcast()], signals, edges, filter }));
        let (lists, weak, doc, aw) = (configured_lists(state), Rc::downgrade(entry), Rc::downgrade(editor.document()), adapter.downgrade());
        glib::spawn_future_local(async move { load_and_recheck(checker, lang, lists).await; enable_when_ready(weak, doc, aw, epoch); });
    }
    fn shutdown(&self) {
        self.editors.take().iter().for_each(|e| stop(e, None));
        if let (Some(st), Some(id)) = (self.window.upgrade(), self.hook.take()) { st.disconnect(id); }
    }
}

#[rustfmt::skip]
fn enable_when_ready(weak: Weak<EditorSpell>, doc: Weak<Document>, adapter: glib::WeakRef<libspelling::TextBufferAdapter>, epoch: u64) {
    let ok = move |w: &Weak<EditorSpell>| w.upgrade().is_some_and(|e| e.epoch.get() == epoch && e.checking.borrow().is_some());
    let Some(doc_rc) = doc.upgrade().filter(|_| ok(&weak)) else { return };
    if !doc_rc.is_open() || doc_rc.has_line_states() {
        if let Some(a) = adapter.upgrade() { a.set_enabled(true); }
        return;
    }
    let slot: Rc<Cell<Option<ObserverId>>> = Rc::default();
    let (sc, dw, wc, ac) = (slot.clone(), doc.clone(), weak.clone(), adapter);
    let id = doc_rc.connect_retag(move |_| {
        let Some(d) = dw.upgrade() else { return };
        let cur = ok(&wc);
        if !cur || !d.is_open() || d.has_line_states() {
            if let Some(id) = sc.take() { d.disconnect(id); }
            if let Some(e) = wc.upgrade() { e.wait_retag.replace(None); }
            if cur && d.has_line_states() {
                let (w2, a2) = (wc.clone(), ac.clone());
                glib::idle_add_local_once(move || { if ok(&w2) && let Some(a) = a2.upgrade() { a.set_enabled(true); } });
            }
        }
    });
    slot.set(Some(id));
    if let Some(e) = weak.upgrade() { e.wait_retag.replace(Some((doc, id))); }
}

#[rustfmt::skip]
fn stop(entry: &EditorSpell, editor: Option<&Rc<Editor>>) {
    entry.epoch.set(entry.epoch.get() + 1);
    if let Some((d, id)) = entry.wait_retag.take() && let Some(d) = d.upgrade() { d.disconnect(id); }
    let Some(mut c) = entry.checking.take() else { return };
    c.signals.clear();
    if let Some(e) = &c.edges { e.shutdown(); }
    if let Some(f) = &c.filter { f.shutdown(); }
    c.adapter.set_enabled(false);
    if let (Some(tag), Some(buf)) = (c.adapter.tag(), c.adapter.buffer()) {
        let buf = buf.downgrade();
        c.adapter.add_weak_ref_notify_local(move || {
            glib::idle_add_local_once(move || { if let Some(b) = buf.upgrade() { b.tag_table().remove(&tag); } });
        });
    }
    if let Some(v) = entry.view.upgrade() {
        c.controllers.iter().for_each(|ctrl| v.remove_controller(ctrl));
        v.insert_action_group("spelling", None::<&gio::ActionGroup>);
    }
    if let Some(ed) = editor.cloned().or_else(|| entry.editor.upgrade()) {
        let menu = ed.extra_menu();
        if let Some(i) = (0..menu.n_items()).find(|&i| menu.item_link(i, "section").as_ref() == Some(&c.menu)) { menu.remove(i); }
    }
}

#[rustfmt::skip]
pub fn prepare_context_menu(editor: &Editor, at: Option<&gtk::TextIter>) {
    let Some(a) = adapter(editor) else { return };
    if let Some(at) = at {
        let buf = editor.buffer();
        if !buf.selection_bounds().is_some_and(|(s, e)| at.in_range(&s, &e) || *at == e) { buf.place_cursor(at); }
    }
    a.update_corrections();
}
#[rustfmt::skip]
pub fn menu_key_pressed(editor: &Editor, key: gdk::Key, state: gdk::ModifierType) -> bool {
    let menu = key == gdk::Key::Menu || (key == gdk::Key::F10 && state.contains(gdk::ModifierType::SHIFT_MASK));
    if menu { prepare_context_menu(editor, None); }
    menu
}
#[rustfmt::skip]
pub fn adapter(editor: &Editor) -> Option<libspelling::TextBufferAdapter> {
    let e = WINDOWS.with_borrow(|ws| ws.iter().find_map(|w| w.find(editor)))?;
    e.checking.borrow().as_ref().map(|c| c.adapter.clone())
}
#[rustfmt::skip]
pub fn is_checking(editor: &Editor) -> bool { adapter(editor).is_some_and(|a| a.is_enabled()) }

#[rustfmt::skip]
pub fn jump_misspelling(state: &WindowState, forward: bool) -> bool {
    let Some(ed) = state.active_editor() else { return false };
    let Some(a) = adapter(&ed).filter(|a| a.is_enabled()) else { state.toast("Spell checking is off"); return false; };
    let Some(tag) = a.tag() else { state.toast("No misspellings found"); return false; };
    let buf = ed.buffer();
    let mut it = match buf.selection_bounds() { Some((s, e)) => if forward { e } else { s }, None => buf.iter_at_mark(&buf.get_insert()) };
    if it.has_tag(&tag) {
        if forward { let _ = it.forward_to_tag_toggle(Some(&tag)); }
        else if !it.starts_tag(Some(&tag)) { let _ = it.backward_to_tag_toggle(Some(&tag)); }
    }
    let scan = |mut it: gtk::TextIter| -> Option<gtk::TextIter> {
        loop {
            if forward && it.starts_tag(Some(&tag)) { return Some(it); }
            if !(if forward { it.forward_to_tag_toggle(Some(&tag)) } else { it.backward_to_tag_toggle(Some(&tag)) }) { return None; }
            if !forward && it.starts_tag(Some(&tag)) { return Some(it); }
        }
    };
    let found = scan(it).map(|t| (t, false)).or_else(|| scan(if forward { buf.start_iter() } else { buf.end_iter() }).map(|t| (t, true)));
    let Some((mut target, wrapped)) = found else { state.toast("No misspellings found"); return false; };
    buf.place_cursor(&target);
    ed.view().scroll_to_iter(&mut target, 0.15, false, 0.0, 0.5);
    if wrapped { state.toast(if forward { "Wrapped to first misspelling" } else { "Wrapped to last misspelling" }); }
    true
}

pub fn set_edge_wait(_wait: Option<Duration>) {}
#[rustfmt::skip]
pub fn language(editor: &Editor) -> Option<String> { adapter(editor)?.language().map(|l| l.to_string()) }
#[rustfmt::skip]
pub fn misspelled(editor: &Editor) -> Vec<String> {
    let Some(tag) = adapter(editor).and_then(|a| a.tag()) else { return Vec::new() };
    let (buf, mut out, mut it) = (editor.buffer(), Vec::new(), editor.buffer().start_iter());
    loop {
        if it.starts_tag(Some(&tag)) {
            let mut end = it; end.forward_to_tag_toggle(Some(&tag)); out.push(buf.text(&it, &end, true).to_string());
        }
        if !it.forward_to_tag_toggle(Some(&tag)) { break; }
    }
    out
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    #[test]
    fn word_lists_and_missing_files() {
        assert_eq!(list_words("Barr-Beck\nMac Lane\ncolimit\nA-infinity\nétale\nČech\n\nx\r\nBarr\n"), [
            "Barr", "Barr's", "Barr’s", "Beck", "Beck's", "Beck’s", "Mac", "Mac's", "Mac’s",
            "Lane", "Lane's", "Lane’s", "colimit", "infinity", "étale", "Čech", "Čech's", "Čech’s",
        ]);
        assert_eq!(list_words("\u{feff}Barr\r\ncolimit\r\n"), ["Barr", "Barr's", "Barr’s", "colimit"]);
        let dir = crate::fsutil::private_temp_dir("lemma-spell-").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let list = dir.join("words.txt");
        std::fs::write(&list, "qqword\n").unwrap();
        let read = read_lists(vec![(dir.join("missing.txt"), None), (list.clone(), None)]);
        assert_eq!((read.len(), read[0].2.as_slice()), (1, &["qqword".to_owned()][..]));
        assert!(read_lists(vec![(list, Some(read[0].1))]).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
