//! Find and replace bar for the active editor (`win.find`, `win.find-replace`, `win.find-next`,
//! `win.find-prev`), backed by `sourceview5::SearchContext`.

use crate::editor::{Editor, envtools};
use crate::search_panel::{
    self, add_toggle_shortcuts, hbox, option_toggles, replace_toggle_button,
};
use crate::ui::{SignalGroup, install_css_once};
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::gdk;
use lemma_search::Template;
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

const CSS: &str = ".lemma-find-bar .lemma-find-count{margin:0 4px;}.lemma-find-bar .lemma-find-replace{margin-top:6px;}";

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}
macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($(#[$m:meta])* $vis:vis fn $name:ident($($arg:tt)*) $(-> $ret:ty)? { $($body:tt)* })*) => {
        $($(#[$m])* $vis fn $name($($arg)*) $(-> $ret)? { $($body)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}
macro_rules! some_or {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return,
        }
    };
    ($e:expr, $r:expr) => {
        match $e {
            Some(v) => v,
            None => return $r,
        }
    };
}

structs! {
    #[derive(Default)]
    struct FindState { query: RefCell<Option<String>>, tex_word_mode: Cell<bool>, target: RefCell<Option<Target>>, quiet_toggle: Cell<bool> }
    /// The find bar of one window.
    pub struct FindBar { state: Weak<WindowState>, bar: gtk::SearchBar, entry: gtk::SearchEntry, count: gtk::Label, previous: gtk::Button, next: gtk::Button, case: gtk::ToggleButton, word: gtk::ToggleButton, regex: gtk::ToggleButton, replace_toggle: gtk::ToggleButton, replace_revealer: gtk::Revealer, replace: gtk::Entry, replace_one: gtk::Button, replace_all: gtk::Button, settings: sourceview5::SearchSettings, s: FindState }
    struct Target { editor: Weak<Editor>, context: sourceview5::SearchContext, _signals: SignalGroup, found: Cell<Option<(u64, i32, i32)>>, pending: Cell<Option<(u64, i32)>>, counted: Cell<bool>, stepping: RefCell<Option<(gio::Cancellable, Vec<Queued>)>> }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Status { pub open: bool, pub query: Option<String>, pub total: Option<u32>, pub current: Option<u32>, pub label: String, pub replace_shown: bool, pub error: bool }
}

#[derive(Clone, Copy)]
enum Queued {
    Step(bool),
    Replace,
}

impl Target {
    fn new(find: &Rc<FindBar>, editor: &Rc<Editor>) -> Self {
        let buf = editor.buffer();
        let context = set! { sourceview5::SearchContext::new(buf, Some(&find.settings)); set_highlight(true) };
        let mut _signals = SignalGroup::new();
        body! {
            context.connect_occurrences_count_notify(weak_cb!(find, |f, _c| f.scanned()));
            context.connect_regex_error_notify(weak_cb!(find, |f, _c| f.refresh_count()));
            let id = buf.connect_mark_set(weak_cb!(find, |f, b, _it, mark| {
                let insert = *mark == b.get_insert();
                if insert || *mark == b.selection_bound() { if insert { f.cancel_pending(); } f.refresh_count(); }
            }));
            _signals.push(buf, id);
        }
        Self {
            editor: Rc::downgrade(editor),
            context,
            _signals,
            found: Cell::new(None),
            pending: Cell::new(None),
            counted: Cell::new(false),
            stepping: RefCell::new(None),
        }
    }

    one_liners! {
        fn cancel_stepping(&self) { if let Some((c, _)) = self.stepping.take() { c.cancel(); } }
        fn queue(&self, next: Queued) -> bool { let mut s = self.stepping.borrow_mut(); if let Some((_, q)) = s.as_mut() { q.push(next); } s.is_some() }
        fn match_bounds(&self, ed: &Editor) -> Option<(gtk::TextIter, gtk::TextIter)> {
            let buf = ed.buffer();
            if let Some(b) = buf.selection_bounds() { return Some(b); }
            let (_, s, e) = self.found.get().filter(|f| f.0 == ed.document().version())?;
            let c = buf.iter_at_mark(&buf.get_insert());
            (c.offset() == s).then(|| (c, buf.iter_at_offset(e)))
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.cancel_stepping();
        self.context.set_highlight(false);
    }
}

type BarSlot = (Weak<WindowState>, RefCell<Option<Rc<FindBar>>>);
thread_local! { static BARS: RefCell<Vec<BarSlot>> = const { RefCell::new(Vec::new()) }; }

one_liners! {
    fn existing_bar(state: &WindowState) -> Option<Rc<FindBar>> {
        BARS.with_borrow_mut(|bars| {
            bars.retain(|(s, _)| s.strong_count() > 0);
            bars.iter().find(|(s, _)| std::ptr::eq(s.as_ptr(), state)).and_then(|(_, slot)| slot.borrow().clone())
        })
    }
    /// The find bar of `state`'s window, built on demand on first access.
    pub fn bar(state: &WindowState) -> Option<Rc<FindBar>> {
        let res = BARS.with_borrow_mut(|bars| {
            bars.retain(|(s, _)| s.strong_count() > 0);
            let (w, slot) = bars.iter().find(|(s, _)| std::ptr::eq(s.as_ptr(), state))?;
            if let Some(ex) = slot.borrow().clone() { return Some(Err(ex)); }
            w.upgrade().map(Ok)
        })?;
        let state_rc = match res { Err(ex) => return Some(ex), Ok(rc) => rc };
        let find = build(&state_rc);
        BARS.with_borrow(|bars| if let Some((_, slot)) = bars.iter().find(|(s, _)| std::ptr::eq(s.as_ptr(), state)) { *slot.borrow_mut() = Some(find.clone()); });
        Some(find)
    }
    /// Registers a lazy slot so bar widgets are only built on first open or test access.
    pub fn install(state: &Rc<WindowState>) {
        let weak = Rc::downgrade(state);
        BARS.with_borrow_mut(|bars| { bars.retain(|(s, _)| s.strong_count() > 0); bars.push((weak.clone(), RefCell::new(None))); });
        state.window.connect_destroy(move |_| BARS.with_borrow_mut(|bars| bars.retain(|(s, slot)| {
            let dead = s.strong_count() == 0 || s.ptr_eq(&weak);
            if dead && let Some(find) = slot.borrow_mut().take() { drop(find.s.target.take()); }
            !dead
        })));
    }
    pub fn detach(state: &WindowState, editor: &Rc<Editor>) {
        let find = some_or!(existing_bar(state));
        if find.s.target.borrow().as_ref().is_some_and(|t| std::ptr::eq(t.editor.as_ptr(), Rc::as_ptr(editor))) {
            drop(find.s.target.take());
            find.retarget();
        }
    }
    pub fn show(state: &Rc<WindowState>) { open(state, false); }
    pub fn show_replace(state: &Rc<WindowState>) { open(state, true); }
    pub fn step(state: &Rc<WindowState>, forward: bool) {
        let find = some_or!(bar(state));
        if state.active_editor().is_none() { return; }
        find.bar.set_search_mode(true);
        if find.s.query.borrow().is_none() { find.focus_entry(); } else { find.step(forward); }
    }
    pub fn count_label(total: i32, position: i32) -> Option<String> {
        let total = usize::try_from(total).ok()?;
        Some(match usize::try_from(position) {
            _ if total == 0 => "No matches".to_owned(),
            Ok(p) if p > 0 => format!("{} of {}", search_panel::digits(p), search_panel::digits(total)),
            _ => search_panel::count(total, "match", "matches"),
        })
    }
    fn set_class(w: &impl WidgetExt, c: &str, on: bool) { if on { w.add_css_class(c); } else { w.remove_css_class(c); } }
    fn is_tex_control_word(q: &str) -> bool { q.starts_with('\\') && q.len() > 1 && q[1..].bytes().all(|b| b.is_ascii_alphabetic() || b == b'@') }
    fn tex_control_word_pattern(cmd: &str) -> String { format!(r"(?<!\\)\\{}(?![A-Za-z@])", &cmd[1..]) }
    fn wrap_row(children: &[&gtk::Widget]) -> adw::WrapBox {
        let row = set! { adw::WrapBox::new(); set_child_spacing(6), set_line_spacing(4), set_justify(adw::JustifyMode::Fill), set_justify_last_line(true), set_wrap_policy(adw::WrapPolicy::Minimum) };
        for c in children { row.append(*c); }
        row
    }
}

fn build(state: &Rc<WindowState>) -> Rc<FindBar> {
    body! {
        install_css_once("find-bar", CSS);
        let entry = set! { gtk::SearchEntry::new(); set_placeholder_text(Some("Find in File")), set_width_chars(6), set_max_width_chars(28), set_hexpand(true), update_property(&[gtk::accessible::Property::Label("Find in file")]) };
        let count = set! { gtk::Label::new(None); set_css_classes(&["dim-label", "numeric", "caption", "lemma-find-count"]), set_visible(false) };
        let nav = |ic, tip, a11y| set! { gtk::Button::from_icon_name(ic); set_tooltip_text(Some(tip)), set_valign(gtk::Align::Center), set_sensitive(false), update_property(&[gtk::accessible::Property::Label(a11y)]) };
        let previous = nav("go-up-symbolic", "Previous Match (Shift+F3)", "Previous Match");
        let next = nav("go-down-symbolic", "Next Match (F3)", "Next Match");
        let (case, word, regex, opts_group) = option_toggles();
        let replace_toggle = replace_toggle_button();
        let nav_group = hbox(0, Some("linked"), &[previous.upcast_ref(), next.upcast_ref()]);
        let g1 = hbox(2, None, &[entry.upcast_ref(), count.upcast_ref(), nav_group.upcast_ref()]);
        let g2 = hbox(2, None, &[opts_group.upcast_ref(), replace_toggle.upcast_ref()]);
        let find_row = wrap_row(&[g1.upcast_ref(), g2.upcast_ref()]);
        let replace = set! { gtk::Entry::new(); set_placeholder_text(Some("Replace")), set_width_chars(6), set_max_width_chars(28), set_hexpand(true), update_property(&[gtk::accessible::Property::Label("Replace with")]) };
        let mk = |l, tip| set! { gtk::Button::with_label(l); set_tooltip_text(Some(tip)), set_sensitive(false) };
        let replace_one = mk("Replace", "Replace the match and go to the next one (Enter)");
        let replace_all = mk("Replace All", "Replace every match in the file (Ctrl+Enter)");
        let rep_btns = hbox(2, None, &[replace_one.upcast_ref(), replace_all.upcast_ref()]);
        let replace_row = set! { wrap_row(&[replace.upcast_ref(), rep_btns.upcast_ref()]); add_css_class("lemma-find-replace") };
        let replace_revealer = set! { gtk::Revealer::new(); set_transition_type(gtk::RevealerTransitionType::SlideDown), set_child(Some(&replace_row)) };
        let content = set! { gtk::Box::new(gtk::Orientation::Vertical, 0); append(&find_row), append(&replace_revealer) };
        let bar = set! { gtk::SearchBar::new(); set_child(Some(&content)), set_show_close_button(true), add_css_class("lemma-find-bar") };
        state.find_slot.set_child(Some(&bar));
        let settings = set! { sourceview5::SearchSettings::new(); set_wrap_around(true) };
        let find = Rc::new(FindBar { state: Rc::downgrade(state), bar, entry, count, previous, next, case, word, regex, replace_toggle, replace_revealer, replace, replace_one, replace_all, settings, s: FindState::default() });
        find.connect_signals(state, &content);
        find
    }
}

fn open(state: &Rc<WindowState>, replace: bool) {
    body! {
        let find = some_or!(bar(state));
        if state.active_editor().is_none() { return; }
        let in_bar = gtk::prelude::GtkWindowExt::focus(&state.window).is_some_and(|f| f.is_ancestor(&find.bar));
        if replace && in_bar && find.replace_toggle.is_active() { find.replace_toggle.set_active(false); return find.focus_entry(); }
        if !in_bar && !find.selection_is_found() && let Some(sel) = search_panel::selection_text(state) {
            let text = if find.regex.is_active() { glib::Regex::escape_string(&sel).to_string() } else { sel };
            find.entry.set_text(&text);
        }
        find.bar.set_search_mode(true);
        find.search(false);
        if replace { find.s.quiet_toggle.set(true); find.replace_toggle.set_active(true); find.s.quiet_toggle.set(false); }
        if replace && !find.entry.text().is_empty() { find.replace.grab_focus(); } else { find.focus_entry(); }
    }
}

impl FindBar {
    fn connect_signals(self: &Rc<Self>, state: &Rc<WindowState>, content: &gtk::Box) {
        body! {
            self.entry.connect_search_changed(weak_cb!(self, |f, _e| f.search(false)));
            self.entry.connect_activate(weak_cb!(self, |f, e| if f.s.query.borrow().as_deref() == Some(e.text().as_str()) { f.step(true); } else { f.search(false); }));
            self.entry.connect_stop_search(weak_cb!(self, |f, _e| f.bar.set_search_mode(false)));
            on_mod_enter(&self.entry, gdk::ModifierType::SHIFT_MASK, Rc::downgrade(self), |f| f.step(false));
            on_mod_enter(&self.replace, gdk::ModifierType::CONTROL_MASK, Rc::downgrade(self), |f| f.replace_all());
            self.previous.connect_clicked(weak_cb!(self, |f, _b| f.step(false)));
            self.next.connect_clicked(weak_cb!(self, |f, _b| f.step(true)));
            for t in [&self.case, &self.word, &self.regex] { t.connect_toggled(weak_cb!(self, |f, _t| f.search(true))); }
            self.replace_toggle.connect_toggled(weak_cb!(self, |f, t| {
                f.replace_revealer.set_reveal_child(t.is_active());
                if f.s.quiet_toggle.get() { return; }
                if t.is_active() { f.replace.grab_focus(); } else if f.replace.state_flags().contains(gtk::StateFlags::FOCUS_WITHIN) { f.focus_entry(); }
            }));
            self.replace.connect_activate(weak_cb!(self, |f, _e| f.replace_one()));
            self.replace_one.connect_clicked(weak_cb!(self, |f, _b| f.replace_one()));
            self.replace_all.connect_clicked(weak_cb!(self, |f, _b| f.replace_all()));
            self.bar.connect_search_mode_enabled_notify(weak_cb!(self, |f, b| if b.is_search_mode() { f.retarget(); } else { f.closed(); }));
            // Skip retargeting/count recomputation on tab switches while hidden.
            state.tab_view.connect_selected_page_notify(weak_cb!(self, |f, _t| if f.bar.is_search_mode() || f.s.target.borrow().is_some() { f.retarget(); }));
            let ctl = set! { gtk::ShortcutController::new(); set_propagation_phase(gtk::PropagationPhase::Capture) };
            let weak = Rc::downgrade(self);
            ctl.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string("Escape"),
                Some(gtk::CallbackAction::new(move |_, _| { if let Some(f) = weak.upgrade() { f.bar.set_search_mode(false); } glib::Propagation::Stop })),
            ));
            add_toggle_shortcuts(&ctl, &[("<Alt>c", &self.case), ("<Alt>w", &self.word), ("<Alt>r", &self.regex)]);
            content.add_controller(ctl);
        }
    }

    one_liners! {
        fn current(&self) -> Option<(Rc<Editor>, sourceview5::SearchContext)> { let t = self.s.target.borrow(); let t = t.as_ref()?; Some((t.editor.upgrade()?, t.context.clone())) }
        fn match_bounds(&self, ed: &Editor) -> Option<(gtk::TextIter, gtk::TextIter)> { self.s.target.borrow().as_ref()?.match_bounds(ed) }
        fn select_match(&self, ed: &Editor, s: &gtk::TextIter, e: &gtk::TextIter) { if let Some(t) = self.s.target.borrow().as_ref() { t.found.set(Some((ed.document().version(), s.offset(), e.offset()))); } select(ed, s, e); }
        fn focus_entry(&self) { self.entry.grab_focus(); self.entry.select_region(0, -1); }
        fn cancel_pending(&self) { if let Some(t) = self.s.target.borrow().as_ref() { t.pending.set(None); } }
        fn show_step(&self, ed: &Editor, found: Option<(gtk::TextIter, gtk::TextIter)>) { match found { Some((s, e)) => { self.select_match(ed, &s, &e); self.refresh_count(); } None => self.entry.error_bell() } }
        fn report(&self, err: &glib::Error) { if let Some(s) = self.state.upgrade() { s.toast(&format!("Could not replace: {}", err.message())); } }
        fn selection_is_found(&self) -> bool {
            let t = self.s.target.borrow();
            let Some((t, ed)) = t.as_ref().and_then(|t| Some((t, t.editor.upgrade()?))) else { return false };
            t.found.get().filter(|f| f.0 == ed.document().version()).zip(ed.buffer().selection_bounds()).is_some_and(|((_, s, e), (a, b))| (a.offset(), b.offset()) == (s, e))
        }
        // Test facade
        pub fn search_bar(&self) -> &gtk::SearchBar { &self.bar }
        pub fn entry(&self) -> &gtk::SearchEntry { &self.entry }
        pub fn replace_entry(&self) -> &gtk::Entry { &self.replace }
        pub fn search_now(&self, text: &str) { self.entry.set_text(text); self.search(false); }
        pub fn set_options(&self, case_sensitive: bool, whole_word: bool, regex: bool) { self.case.set_active(case_sensitive); self.word.set_active(whole_word); self.regex.set_active(regex); }
        pub fn options(&self) -> (bool, bool, bool) { (self.case.is_active(), self.word.is_active(), self.regex.is_active()) }
        pub fn set_replacement(&self, text: Option<&str>) { self.s.quiet_toggle.set(true); self.replace_toggle.set_active(text.is_some()); self.s.quiet_toggle.set(false); self.replace.set_text(text.unwrap_or("")); }
        pub fn replace(self: &Rc<Self>) { self.replace_one(); }
        pub fn replace_every(&self) { self.replace_all(); }
        pub fn search_context(&self) -> Option<sourceview5::SearchContext> { self.current().map(|(_, c)| c) }
    }

    fn retarget(self: &Rc<Self>) {
        body! {
            if !self.bar.is_search_mode() { if self.s.target.take().is_some() { self.refresh_count(); } return; }
            let state = some_or!(self.state.upgrade());
            let Some(ed) = state.active_editor() else { return self.bar.set_search_mode(false); };
            let same = self.s.target.borrow().as_ref().is_some_and(|t| std::ptr::eq(t.editor.as_ptr(), Rc::as_ptr(&ed)));
            if !same { drop(self.s.target.take()); self.s.target.replace(Some(Target::new(self, &ed))); }
            self.refresh_count();
        }
    }

    fn closed(&self) {
        body! {
            drop(self.s.target.take());
            self.refresh_count();
            let state = some_or!(self.state.upgrade());
            let focus = gtk::prelude::GtkWindowExt::focus(&state.window);
            let lost = focus.is_none_or(|f| f.is_ancestor(&self.bar) || &f == state.window.upcast_ref::<gtk::Widget>());
            if lost && let Some(ed) = state.active_editor() { ed.view().grab_focus(); }
        }
    }

    fn search(&self, force: bool) {
        body! {
            let text = self.entry.text();
            let query = (!text.is_empty()).then_some(text.as_str());
            if !force && self.s.query.borrow().as_deref() == query { return; }
            if let Some(t) = self.s.target.borrow().as_ref() { t.counted.set(false); t.cancel_stepping(); }
            self.s.query.replace(query.map(str::to_owned));
            let (whole, regex) = (self.word.is_active(), self.regex.is_active());
            let tex_word = whole && !regex && query.is_some_and(is_tex_control_word);
            self.s.tex_word_mode.set(tex_word);
            let _ = set! { &self.settings; set_case_sensitive(self.case.is_active()), set_at_word_boundaries(whole && !tex_word), set_regex_enabled(regex || tex_word) };
            if tex_word { self.settings.set_search_text(Some(&tex_control_word_pattern(query.unwrap_or_default()))); } else { self.settings.set_search_text(query); }
            self.count.set_text("");
            if let Some((ed, _)) = self.current() && let Some(t) = self.s.target.borrow().as_ref() {
                let buf = ed.buffer();
                let from = buf.selection_bounds().map_or_else(|| buf.iter_at_mark(&buf.get_insert()), |(s, _)| s);
                t.pending.set(query.map(|_| (ed.document().version(), from.offset())));
            }
            self.refresh_count();
        }
    }

    fn scanned(&self) {
        body! {
            let pending = self.s.target.borrow().as_ref().and_then(|t| {
                let counted = t.context.occurrences_count() >= 0;
                if counted { t.counted.set(true); }
                counted.then(|| t.pending.take()).flatten()
            });
            if let Some((ver, off)) = pending && let Some((ed, ctx)) = self.current() {
                let buf = ed.buffer();
                let from = if ver == ed.document().version() { buf.iter_at_offset(off) } else { buf.iter_at_mark(&buf.get_insert()) };
                if let Some((s, e, _)) = ctx.forward(&from) {
                    let sel = self.entry.selection_bounds();
                    self.select_match(&ed, &s, &e);
                    if let Some((a, b)) = sel { self.entry.select_region(a, b); }
                }
            }
            self.refresh_count();
        }
    }

    fn step(self: &Rc<Self>, forward: bool) {
        body! {
            let (ed, ctx) = some_or!(self.current());
            if self.s.query.borrow().is_none() { return; }
            self.cancel_pending();
            let target = self.s.target.borrow();
            let target = some_or!(target.as_ref());
            if target.queue(Queued::Step(forward)) { return; }
            let (s, e) = target.match_bounds(&ed).unwrap_or_else(|| { let b = ed.buffer(); let c = b.iter_at_mark(&b.get_insert()); (c, c) });
            if target.counted.get() || ctx.regex_error().is_some() { return self.show_step(&ed, find_at_once(&ctx, &s, &e, forward)); }
            let cancel = gio::Cancellable::new();
            target.stepping.replace(Some((cancel.clone(), Vec::new())));
            let (weak, ours, ver) = (Rc::downgrade(self), cancel.clone(), ed.document().version());
            search_async(&ctx, if forward { &e } else { &s }, forward, &cancel, move |res| {
                let found = res.map(|f| f.map(|(a, b)| (a.offset(), b.offset())));
                glib::idle_add_local_once(move || if let Some(f) = weak.upgrade() { f.stepped(&ours, ver, found); });
            });
        }
    }

    fn stepped(
        self: &Rc<Self>,
        cancel: &gio::Cancellable,
        version: u64,
        found: Result<Option<(i32, i32)>, glib::Error>,
    ) {
        body! {
            let (ed, _) = some_or!(self.current());
            let queued = {
                let target = self.s.target.borrow();
                let target = some_or!(target.as_ref());
                let mut stepping = target.stepping.borrow_mut();
                if stepping.as_ref().is_none_or(|(c, _)| c != cancel) { return; }
                let Some(found) = found.ok().filter(|_| ed.document().version() == version) else { stepping.take(); return; };
                let queued = stepping.take().map(|(_, q)| q).unwrap_or_default();
                drop(stepping);
                let buf = ed.buffer();
                self.show_step(&ed, found.map(|(s, e)| (buf.iter_at_offset(s), buf.iter_at_offset(e))));
                queued
            };
            for next in queued { match next { Queued::Step(fwd) => self.step(fwd), Queued::Replace => self.replace_one() } }
        }
    }

    fn replacement(&self) -> Option<String> {
        body! {
            let text = self.replace.text();
            if self.s.tex_word_mode.get() { return Some(text.replace('\\', "\\\\")); }
            if !self.regex.is_active() { return Some(text.to_string()); }
            let re = glib::Regex::new(&self.settings.search_text()?, glib::RegexCompileFlags::MULTILINE, glib::RegexMatchFlags::empty()).ok().flatten()?;
            let groups = usize::try_from(re.capture_count()).map_or(1, |n| n + 1);
            Some(Template::for_groups(&text, groups, |n| usize::try_from(re.string_number(n)).ok()).to_glib())
        }
    }

    fn replace_one(self: &Rc<Self>) {
        body! {
            let (ed, ctx) = some_or!(self.current());
            if self.s.target.borrow().as_ref().is_some_and(|t| t.queue(Queued::Replace)) { return; }
            let Some(rep) = self.replacement() else { return self.entry.error_bell(); };
            if let Some((mut s, mut e)) = self.match_bounds(&ed) {
                match envtools::without_live_rename(|| replace_match(&ctx, &mut s, &mut e, &rep)) {
                    Ok(true) => ed.buffer().place_cursor(&e),
                    Ok(false) => {}
                    Err(err) => return self.report(&err),
                }
            }
            self.step(true);
        }
    }

    fn replace_all(&self) {
        body! {
            let (_, ctx) = some_or!(self.current());
            let Some(rep) = self.replacement() else { return self.entry.error_bell(); };
            self.cancel_pending();
            match envtools::without_live_rename(|| replace_every_match(&ctx, &rep)) {
                Ok(0) => self.entry.error_bell(),
                Ok(n) => if let Some(s) = self.state.upgrade() {
                    s.toast(&format!("Replaced {}", search_panel::count(usize::try_from(n).unwrap_or(usize::MAX), "match", "matches")));
                }
                Err(err) => self.report(&err),
            }
            self.refresh_count();
        }
    }

    fn refresh_count(&self) {
        body! {
            let (cur, query) = (self.current(), self.s.query.borrow().clone());
            let (mut error, mut total) = (None, -1);
            let label = match (&cur, &query) {
                (Some((ed, ctx)), Some(_)) => if let Some(e) = (!self.s.tex_word_mode.get()).then(|| ctx.regex_error()).flatten() {
                    error = Some(e.message().to_owned());
                    Some("Invalid expression".to_owned())
                } else {
                    total = ctx.occurrences_count();
                    let pos = self.match_bounds(ed).map_or(-1, |(s, e)| ctx.occurrence_position(&s, &e));
                    count_label(total, pos)
                },
                _ => Some(String::new()),
            };
            if let Some(l) = label && self.count.text() != l { self.count.set_text(&l); }
            self.count.set_visible(!self.count.text().is_empty());
            let failed = error.is_some() || total == 0;
            set_class(&self.entry, "error", failed);
            set_class(&self.count, "error", failed);
            set_class(&self.count, "dim-label", !failed);
            self.entry.set_tooltip_text(error.as_deref());
            let can_find = cur.is_some() && query.is_some() && error.is_none() && total != 0;
            for b in [&self.previous, &self.next, &self.replace_one, &self.replace_all] { b.set_sensitive(can_find); }
        }
    }

    pub fn status(&self) -> Status {
        body! {
            let cur = self.current();
            let u = |n: i32| u32::try_from(n).ok();
            Status {
                open: self.bar.is_search_mode(),
                query: self.s.query.borrow().clone(),
                total: cur.as_ref().and_then(|(_, c)| u(c.occurrences_count())),
                current: cur.as_ref().and_then(|(ed, c)| { let (s, e) = self.match_bounds(ed)?; u(c.occurrence_position(&s, &e)).filter(|n| *n > 0) }),
                label: if self.count.is_visible() { self.count.text().into() } else { String::new() },
                replace_shown: self.replace_revealer.reveals_child(),
                error: self.entry.has_css_class("error"),
            }
        }
    }
}

fn on_mod_enter(
    w: &impl IsA<gtk::Widget>,
    mask: gdk::ModifierType,
    weak: Weak<FindBar>,
    run: fn(&Rc<FindBar>),
) {
    body! {
        let keys = set! { gtk::EventControllerKey::new(); set_propagation_phase(gtk::PropagationPhase::Capture) };
        keys.connect_key_pressed(move |_, key, _, mods| {
            if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter) && mods.contains(mask) && let Some(f) = weak.upgrade() {
                run(&f);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        w.add_controller(keys);
    }
}

fn select(ed: &Editor, start: &gtk::TextIter, end: &gtk::TextIter) {
    body! {
        let (buf, view) = (ed.buffer(), ed.view());
        buf.select_range(start, end);
        let (vis, at, ins) = (view.visible_rect(), view.iter_location(start), buf.get_insert());
        if (at.y() >= vis.y() && at.y() + at.height() <= vis.y() + vis.height()) || vis.height() <= 0 {
            view.scroll_mark_onscreen(&ins);
        } else {
            let x = f64::from(at.x() - vis.x()) / f64::from(vis.width().max(1));
            view.scroll_to_mark(&ins, 0.0, true, x.clamp(0.0, 1.0), 0.5);
        }
    }
}

fn find_at_once(
    ctx: &sourceview5::SearchContext,
    start: &gtk::TextIter,
    end: &gtk::TextIter,
    forward: bool,
) -> Option<(gtk::TextIter, gtk::TextIter)> {
    body! {
        let go = |from| if forward { ctx.forward(from) } else { ctx.backward(from) }.map(|(s, e, _)| (s, e));
        let found = go(if forward { end } else { start });
        if found.as_ref().is_some_and(|(s, e)| s == e && s == start && e == end) {
            let mut from = if forward { *end } else { *start };
            if forward { from.forward_char(); } else { from.backward_char(); }
            return go(&from);
        }
        found
    }
}

type Searched = Result<Option<(gtk::TextIter, gtk::TextIter)>, glib::Error>;

/// Takes ownership of a non-null `GError` returned by a GTK C API.
unsafe fn check_err(err: *mut glib::ffi::GError) -> Result<(), glib::Error> {
    if err.is_null() {
        Ok(())
    } else {
        Err(unsafe { glib::translate::from_glib_full(err) })
    }
}

fn search_async(
    ctx: &sourceview5::SearchContext,
    from: &gtk::TextIter,
    forward: bool,
    cancellable: &gio::Cancellable,
    done: impl FnOnce(Searched) + 'static,
) {
    body! {
        use glib::translate::{ToGlibPtr, ToGlibPtrMut, Uninitialized};
        use sourceview5::ffi::*;
        type Done = (bool, Box<dyn FnOnce(Searched)>);
        unsafe extern "C" fn finished(src: *mut glib::gobject_ffi::GObject, res: *mut gio::ffi::GAsyncResult, data: glib::ffi::gpointer) {
            // SAFETY: `data` is the box leaked in `search_async`, reclaimed once.
            let (fwd, done) = *unsafe { Box::from_raw(data.cast::<Done>()) };
            let finish = if fwd { gtk_source_search_context_forward_finish } else { gtk_source_search_context_backward_finish };
            let mut err = std::ptr::null_mut();
            // SAFETY: valid context, result, uninit iters (read only on true), null flag, error out.
            let (found, s, e) = unsafe {
                let (mut s, mut e) = (gtk::TextIter::uninitialized(), gtk::TextIter::uninitialized());
                let ok = finish(src.cast(), res, s.to_glib_none_mut().0, e.to_glib_none_mut().0, std::ptr::null_mut(), &mut err);
                (ok, s, e)
            };
            // SAFETY: `err` came directly from `finish`.
            done(unsafe { check_err(err) }.map(|()| (found != glib::ffi::GFALSE).then_some((s, e))));
        }
        let start_fn = if forward { gtk_source_search_context_forward_async } else { gtk_source_search_context_backward_async };
        let data: Box<Done> = Box::new((forward, Box::new(done)));
        // SAFETY: valid pointers; cancellable ensures `finished` runs once and reclaims `data`.
        unsafe { start_fn(ctx.to_glib_none().0, from.to_glib_none().0, cancellable.to_glib_none().0, Some(finished), Box::into_raw(data).cast()); }
    }
}

fn replace_match(
    ctx: &sourceview5::SearchContext,
    start: &mut gtk::TextIter,
    end: &mut gtk::TextIter,
    rep: &str,
) -> Result<bool, glib::Error> {
    body! {
        use glib::translate::{ToGlibPtr, ToGlibPtrMut};
        let mut err = std::ptr::null_mut();
        // SAFETY: valid context, buffer iters, NUL-terminated replacement, and error out-pointer.
        let ok = unsafe { sourceview5::ffi::gtk_source_search_context_replace(ctx.to_glib_none().0, start.to_glib_none_mut().0, end.to_glib_none_mut().0, rep.to_glib_none().0, -1, &mut err) };
        // SAFETY: `err` came directly from `gtk_source_search_context_replace`.
        unsafe { check_err(err) }.map(|()| ok != glib::ffi::GFALSE)
    }
}

fn replace_every_match(ctx: &sourceview5::SearchContext, rep: &str) -> Result<u32, glib::Error> {
    body! {
        use glib::translate::ToGlibPtr;
        let mut err = std::ptr::null_mut();
        // SAFETY: valid context, NUL-terminated replacement, and error out-pointer.
        let n = unsafe { sourceview5::ffi::gtk_source_search_context_replace_all(ctx.to_glib_none().0, rep.to_glib_none().0, -1, &mut err) };
        // SAFETY: `err` came directly from `gtk_source_search_context_replace_all`.
        unsafe { check_err(err) }.map(|()| n)
    }
}

#[cfg(test)]
mod tests {
    use super::{count_label, is_tex_control_word, tex_control_word_pattern};

    #[test]
    fn count_labels_and_tex_word() {
        body! {
            for (tot, pos, exp) in [
                (-1, -1, None), (-1, 3, None), (0, -1, Some("No matches")), (17, 3, Some("3 of 17")),
                (17, -1, Some("17 matches")), (17, 0, Some("17 matches")), (1, -1, Some("1 match")),
                (20_000, 1_234, Some("1\u{202f}234 of 20\u{202f}000")),
            ] { assert_eq!(count_label(tot, pos).as_deref(), exp); }
            for (q, ok) in [(r"\alpha", true), (r"\@ifstar", true), (r"\", false), (r"\$", false), ("alpha", false), (r"\alpha_1", false)] {
                assert_eq!(is_tex_control_word(q), ok, "{q}");
            }
            let re = glib::Regex::new(&tex_control_word_pattern(r"\alpha"), glib::RegexCompileFlags::MULTILINE, glib::RegexMatchFlags::empty()).unwrap().unwrap();
            let hits = |s: &str| re.match_full(glib::GString::from(s).as_gstr(), 0, glib::RegexMatchFlags::empty()).unwrap().matches();
            assert!(hits(r"$\alpha_1$") && hits(r"$\alpha\beta$") && !hits(r"$\alphabeta$") && !hits(r"\\alpha"));
        }
    }
}
