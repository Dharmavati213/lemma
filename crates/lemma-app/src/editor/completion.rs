//! LaTeX completion provider, snippet driver integration, and project index feed.

use super::snippets::{self, Driver};
use super::{Editor, TexView, VimMode, ends_with_unescaped_backslash, keys, spell};
use crate::document::{DocRef, Document, ObserverId};
use crate::hooks::HookId;
use crate::labels::scan::{self, bibliographies};
use crate::settings::ConfigFile;
use crate::ui::Debouncer;
use crate::weak_cb;
use crate::window::WindowState;
use glib::Propagation::{self, Proceed, Stop};
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, prelude::*};
use lemma_complete::{
    Completer, CompletionDb, CompletionRequest, Insert, Item, ItemKind, WordList, document_class,
};
use lemma_snippets::Chunk;
use lemma_syntax::{
    ArgKind, AuxInfo, BibEntry, Context, FileIndex, ProjectIndex, aux_inputs,
    index_file_with_theorems, parse_aux, scan_bib,
};
use sourceview5::prelude::*;
use sourceview5::subclass::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

const REINDEX_DELAY: Duration = Duration::from_millis(300);
const WORDS_DELAY: Duration = Duration::from_millis(1500);
pub const MAX_DISK_FILES: usize = 300;
const MAX_FILE_BYTES: u64 = 4 << 20;
const NEARBY_LEVELS: usize = 2;
const MAX_NEARBY_PER_DIR: usize = 64;
const WALK_MAX_FILES: usize = 4000;
const WALK_MAX_DIRS: usize = 400;
const MAX_NAMED_DIRS: usize = 8;
const DETAIL_CHARS: usize = 48;
const COMMENT_PREVIEW_CHARS: usize = 96;
const OPEN_ENV_SCAN: usize = 256 << 10;

// ───────────── Proposals and Provider (GObjects) ─────────────

#[rustfmt::skip]
mod imp {
    use super::*;
    use sourceview5::{CompletionCell, CompletionColumn as Col, CompletionContext, CompletionProposal};

    pub struct Proposal { pub item: RefCell<Option<Item>>, pub needle: RefCell<Rc<str>> }
    impl Default for Proposal {
        fn default() -> Self { Self { item: RefCell::new(None), needle: RefCell::new(Rc::from("")) } }
    }
    #[glib::object_subclass]
    impl ObjectSubclass for Proposal {
        const NAME: &'static str = "LemmaCompletionProposal";
        type Type = super::Proposal;
        type Interfaces = (CompletionProposal,);
    }
    impl ObjectImpl for Proposal {}
    impl CompletionProposalImpl for Proposal {}

    #[derive(Default)]
    pub struct Provider { pub attached: RefCell<Weak<Attached>> }
    #[glib::object_subclass]
    impl ObjectSubclass for Provider {
        const NAME: &'static str = "LemmaCompletionProvider";
        type Type = super::Provider;
        type Interfaces = (sourceview5::CompletionProvider,);
    }
    impl ObjectImpl for Provider {}
    impl Provider {
        fn att(&self) -> Option<Rc<Attached>> { self.attached.borrow().upgrade() }
        fn model(&self, ctx: &CompletionContext) -> gio::ListModel {
            let store = gio::ListStore::new::<super::Proposal>();
            if ctx.activation() != sourceview5::CompletionActivation::Interactive && let Some(a) = self.att() {
                a.populate(&store);
            }
            store.upcast()
        }
    }
    impl CompletionProviderImpl for Provider {
        fn title(&self) -> Option<glib::GString> { Some("LaTeX".into()) }
        fn priority(&self, _: &CompletionContext) -> i32 { 0 }
        fn is_trigger(&self, _: &gtk::TextIter, _: char) -> bool { false }
        fn key_activates(&self, _: &CompletionContext, _: &CompletionProposal, _: gdk::Key, _: gdk::ModifierType) -> bool { false }
        fn populate(&self, ctx: &CompletionContext) -> Result<gio::ListModel, glib::Error> { Ok(self.model(ctx)) }
        fn populate_future(&self, ctx: &CompletionContext) -> Pin<Box<dyn std::future::Future<Output = Result<gio::ListModel, glib::Error>>>> {
            Box::pin(std::future::ready(Ok(self.model(ctx))))
        }
        fn refilter(&self, _: &CompletionContext, model: &gio::ListModel) {
            if let (Some(a), Some(s)) = (self.att(), model.downcast_ref::<gio::ListStore>()) { a.refilter(s); }
        }
        fn display(&self, _: &CompletionContext, prop: &CompletionProposal, cell: &CompletionCell) {
            let Some(p) = prop.downcast_ref::<super::Proposal>() else { return };
            let item = p.imp().item.borrow();
            let Some(it) = item.as_ref() else { return };
            match cell.column() {
                Col::Icon => cell.set_icon_name(icon_name(it.kind)),
                Col::Before => match it.glyph { Some(c) => cell.set_markup(&glyph_markup(c)), None => cell.set_text(None) },
                Col::TypedText => {
                    let n = p.imp().needle.borrow();
                    if !n.is_empty() && let Some(a) = sourceview5::Completion::fuzzy_highlight(&it.label, &n) {
                        cell.set_text_with_attributes(&it.label, &a);
                    } else { cell.set_text(Some(&it.label)); }
                }
                Col::After => match it.detail.as_deref() {
                    Some(d) => cell.set_markup(&detail_markup(it.kind, d, DETAIL_CHARS)),
                    None => cell.set_text(None),
                },
                Col::Comment => cell.set_text(comment_for(it).as_deref()),
                _ => cell.set_text(None),
            }
        }
        fn activate(&self, _: &CompletionContext, prop: &CompletionProposal) {
            let item = prop.downcast_ref::<super::Proposal>().and_then(|p| p.imp().item.borrow().clone());
            if let (Some(a), Some(it)) = (self.att(), item) { a.accept(&it); }
        }
    }
}

glib::wrapper! { pub struct Proposal(ObjectSubclass<imp::Proposal>) @implements sourceview5::CompletionProposal; }
#[rustfmt::skip]
impl Proposal {
    fn new(item: Item, needle: Rc<str>) -> Self {
        let p: Self = glib::Object::new();
        p.imp().item.replace(Some(item)); p.imp().needle.replace(needle); p
    }
    pub fn item(&self) -> Option<Item> { self.imp().item.borrow().clone() }
}
glib::wrapper! { pub struct Provider(ObjectSubclass<imp::Provider>) @implements sourceview5::CompletionProvider; }

#[rustfmt::skip]
fn icon_name(kind: ItemKind) -> &'static str {
    use ItemKind as K;
    match kind {
        K::Command => "insert-text-symbolic", K::UserMacro => "document-edit-symbolic",
        K::Environment => "format-indent-more-symbolic", K::Snippet => "completion-snippet-symbolic",
        K::Label => "user-bookmarks-symbolic", K::Citation => "x-office-address-book-symbolic",
        K::File => "text-x-generic-symbolic", K::Package => "package-x-generic-symbolic",
        K::Word => "completion-word-symbolic",
    }
}
#[rustfmt::skip]
fn preload_icons(view: &TexView) {
    use ItemKind as K;
    let th = gtk::IconTheme::for_display(&view.display());
    for k in [K::Command, K::UserMacro, K::Environment, K::Snippet, K::Label, K::Citation, K::File, K::Package, K::Word] {
        let _ = th.lookup_icon(icon_name(k), &[], 16, view.scale_factor(), gtk::TextDirection::None, gtk::IconLookupFlags::empty());
    }
}
#[rustfmt::skip]
fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max { return s.to_owned(); }
    let mut o: String = s.chars().take(max.saturating_sub(1)).collect();
    o.push('…');
    o
}
#[rustfmt::skip]
fn glyph_markup(ch: char) -> String {
    format!("<span size=\"115%\" weight=\"semibold\">{}</span>", glib::markup_escape_text(ch.encode_utf8(&mut [0u8; 4])))
}
#[rustfmt::skip]
fn detail_markup(kind: ItemKind, detail: &str, max: usize) -> String {
    let (short, esc) = (shorten(detail, max), glib::markup_escape_text);
    let dim = |s: &str| format!("<span alpha=\"55%\" size=\"smaller\">{}</span>", esc(s));
    let Some((p0, rest)) = short.split_once(" · ") else { return esc(&short).into() };
    if kind == ItemKind::Label {
        if let Some((p1, p2)) = rest.split_once(" · ") { return format!("{}{}{}", esc(p0), dim(&format!(" · {p1} · ")), esc(p2)); }
        if !p0.starts_with('(') && !p0.chars().any(|c| c.is_ascii_digit()) { return format!("{}{}", dim(&format!("{p0} · ")), esc(rest)); }
    }
    format!("{}{}", esc(p0), dim(&format!(" · {rest}")))
}
#[rustfmt::skip]
fn snippet_preview(chunks: &[Chunk]) -> String {
    let mut out = String::new();
    let push = |o: &mut String, s: &str| {
        let mut nl = false;
        for ch in s.chars() {
            match ch {
                '\r' => {}
                '\n' => { if !o.is_empty() && !o.ends_with(' ') { o.push(' '); } nl = true; }
                ' ' | '\t' if nl => {}
                c => { nl = false; o.push(c); }
            }
        }
    };
    for c in chunks {
        match c {
            Chunk::Text(t) => push(&mut out, t),
            Chunk::Stop { n: 0, default } if default.is_empty() => {}
            Chunk::Stop { default, .. } if default.is_empty() => out.push('□'),
            Chunk::Stop { default, .. } => push(&mut out, default),
            Chunk::Mirror(n) => match chunks.iter().find_map(|x| match x {
                Chunk::Stop { n: k, default } if k == n && !default.is_empty() => Some(default.as_str()),
                _ => None,
            }) { Some(d) => push(&mut out, d), None => out.push('□') },
        }
    }
    out.trim().to_owned()
}
#[rustfmt::skip]
fn comment_for(it: &Item) -> Option<String> {
    if let Some(d) = it.detail.as_deref().filter(|d| d.chars().count() > DETAIL_CHARS) { return Some(d.into()); }
    match &it.insert {
        Insert::Snippet(cs) => { let p = snippet_preview(cs); (!p.is_empty() && p != it.label).then(|| shorten(&p, COMMENT_PREVIEW_CHARS)) }
        Insert::Text(_) if it.kind == ItemKind::UserMacro => it.detail.as_deref()
            .filter(|d| !d.is_empty() && *d != "user macro").map(|d| shorten(d, COMMENT_PREVIEW_CHARS)),
        Insert::Text(_) => None,
    }
}

// ───────────── Triggers ─────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Command,
    Argument,
    Word,
}
#[rustfmt::skip]
fn completes_arg(k: ArgKind) -> bool { matches!(k, ArgKind::Ref | ArgKind::Cite | ArgKind::File | ArgKind::Env | ArgKind::Package) }
#[rustfmt::skip]
pub fn argument_command(line_before: &str) -> Option<&str> {
    let (b, ends) = (line_before.as_bytes(), |c| b"{},\\$% \t[]".contains(&c));
    let mut i = b.len();
    while i > 0 && !ends(b[i - 1]) { i -= 1; }
    loop {
        while i > 0 && matches!(b[i - 1], b' ' | b'\t') { i -= 1; }
        match b.get(i.checked_sub(1)?)? {
            b'{' => break,
            b',' => { i -= 1; while i > 0 && !ends(b[i - 1]) { i -= 1; } }
            _ => return None,
        }
    }
    let mut j = i - 1;
    while j > 0 && b[j - 1] == b']' {
        let open = b[..j - 1].iter().rposition(|&c| c == b'[')?;
        if b[open..j - 1].contains(&b'{') { return None; }
        j = open;
    }
    let end = j;
    if j > 0 && b[j - 1] == b'*' { j -= 1; }
    let n = b[..j].iter().rev().take_while(|c| c.is_ascii_alphabetic()).count();
    (n > 0 && ends_with_unescaped_backslash(&line_before[..j - n])).then(|| &line_before[j - n..end])
}
#[rustfmt::skip]
pub fn trigger_for(db: &CompletionDb, at_cursor: &Context, req: &CompletionRequest<'_>, c: char, auto: bool, min_word: usize) -> Option<Trigger> {
    match at_cursor {
        Context::Comment | Context::Verbatim => return None,
        Context::Arg { kind, .. } => return completes_arg(*kind).then_some(Trigger::Argument),
        _ => {}
    }
    if req.is_command() { return Some(Trigger::Command); }
    if let Some(cmd) = argument_command(req.line_before) {
        let k = if matches!(cmd.trim_end_matches('*'), "begin" | "end") { Some(ArgKind::Env) } else { db.arg_kind(cmd) };
        if k.is_some_and(completes_arg) { return Some(Trigger::Argument); }
    }
    let txt = matches!(at_cursor, Context::Text | Context::TextInMath);
    (auto && txt && c.is_alphanumeric() && req.prefix.chars().count() >= min_word.max(1)).then_some(Trigger::Word)
}

// ───────────── Per window & per editor ─────────────

#[rustfmt::skip]
struct Shared {
    state: Weak<WindowState>, db: RefCell<CompletionDb>, completer: RefCell<Completer>,
    words: RefCell<Rc<WordList>>, feed: Feed, editors: RefCell<Vec<Rc<Attached>>>, hooks: RefCell<Vec<HookId>>,
}
thread_local! { static WINDOWS: RefCell<Vec<Rc<Shared>>> = const { RefCell::new(Vec::new()) }; }
#[rustfmt::skip]
fn shared_of(state: &WindowState) -> Option<Rc<Shared>> {
    WINDOWS.with_borrow_mut(|ws| { ws.retain(|w| w.state.strong_count() > 0); ws.iter().find(|w| std::ptr::eq(w.state.as_ptr(), state)).cloned() })
}
#[rustfmt::skip]
fn shared_for(state: &Rc<WindowState>) -> Rc<Shared> {
    if let Some(s) = shared_of(state) { return s; }
    let s = Rc::new(Shared {
        state: Rc::downgrade(state), db: RefCell::new(CompletionDb::builtin()), completer: RefCell::new(Completer::new()),
        words: RefCell::new(Rc::new(WordList::default())), feed: Feed::default(), editors: RefCell::default(), hooks: RefCell::default(),
    });
    WINDOWS.with_borrow_mut(|ws| ws.push(s.clone()));
    let h1 = state.connect_config_changed(weak_cb!(&s, |s, st, f| s.config_changed(st, f)));
    let h2 = state.connect_root_changed(weak_cb!(&s, |s, st| { s.feed.s.borrow_mut().walked_dir = None; s.discover(); s.watch_outside(st); }));
    s.hooks.replace(vec![h1, h2]);
    let saved = crate::saver::connect_saved(weak_cb!(&s, |s, p, _| {
        if s.state().is_none_or(|st| st.workspace.get(p).is_none_or(|d| !d.is_open())) { s.disk_text_unread(p); }
    }));
    state.window.connect_destroy(move |_| crate::saver::disconnect_saved(saved));
    if let Some(b) = state.build.get() { b.connect_finished(weak_cb!(&s, |s, o| s.after_build(o.pdf.as_deref()))); }
    s.feed.s.borrow_mut().dict_lists = spell::configured_lists(state);
    s.load_dictionary();
    s
}
#[rustfmt::skip]
impl Shared {
    fn state(&self) -> Option<Rc<WindowState>> { self.state.upgrade() }
    fn config_changed(self: &Rc<Self>, state: &Rc<WindowState>, file: ConfigFile) {
        if file == ConfigFile::Config {
            let lists = spell::configured_lists(state);
            let diff = { let mut f = self.feed.s.borrow_mut(); let d = f.dict_lists != lists; if d { f.dict_lists = lists; } d };
            if diff { self.load_dictionary(); }
            if !state.config.typing.autosnippets || !state.config.completion.auto { self.hide_all(); }
        } else if file == ConfigFile::Snippets { self.hide_all(); }
    }
    fn hide_all(&self) { let eds = self.editors.borrow().clone(); for a in eds { a.hide(); } }
    fn macro_defined(&self, name: &str) -> bool { self.state().is_some_and(|s| index_defines(&s.workspace.index.borrow(), name)) }
}
#[rustfmt::skip]
fn index_defines(idx: &ProjectIndex, name: &str) -> bool {
    idx.files.values().any(|f| f.macros.iter().any(|m| !m.is_env && !m.is_theorem && m.name == name))
}

#[rustfmt::skip]
struct Stash { version: u64, cursor: i32, items: Vec<Item>, needle: String, exact: bool, is_word: bool }
#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Prime,
    Proposals,
}

#[rustfmt::skip]
pub struct Attached {
    shared: Weak<Shared>, editor: Weak<Editor>, view: glib::WeakRef<TexView>, doc: Weak<Document>,
    driver: Rc<Driver>, provider: Provider, key_handler: Cell<Option<keys::HandlerId>>,
    doc_observer: Cell<Option<ObserverId>>, show_handler: Cell<Option<glib::SignalHandlerId>>,
    pending_key: Cell<Option<(char, u64)>>, stash: RefCell<Option<Stash>>,
    model: RefCell<glib::WeakRef<gio::ListStore>>, showing: Cell<bool>, request: Cell<Option<Request>>,
    selecting: Cell<bool>, primed: Cell<bool>, computations: Cell<u64>,
}

#[rustfmt::skip]
pub fn is_latex(path: &Path) -> bool { crate::document::language_for(path).is_some_and(|l| l.id() == "latex") }
#[rustfmt::skip]
pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    if !is_latex(editor.document().path()) { return; }
    let shared = shared_for(state);
    if shared.editors.borrow().iter().any(|a| std::ptr::eq(a.editor.as_ptr(), Rc::as_ptr(editor))) { return; }
    let (view, doc) = (editor.view(), editor.document());
    let att = Rc::new_cyclic(|w: &Weak<Attached>| {
        let provider: Provider = glib::Object::new();
        provider.imp().attached.replace(w.clone());
        Attached {
            shared: Rc::downgrade(&shared), editor: Rc::downgrade(editor), view: view.downgrade(),
            doc: Rc::downgrade(doc), driver: Driver::new(view, doc), provider,
            key_handler: Cell::new(None), doc_observer: Cell::new(None), show_handler: Cell::new(None),
            pending_key: Cell::new(None), stash: RefCell::new(None), model: RefCell::default(),
            showing: Cell::new(false), request: Cell::new(None), selecting: Cell::new(true),
            primed: Cell::new(false), computations: Cell::new(0),
        }
    });
    let comp = view.completion();
    comp.set_page_size(10); comp.set_show_icons(true); comp.set_remember_info_visibility(true);
    comp.add_provider(&att.provider);
    att.show_handler.set(Some(comp.connect_show(weak_cb!(&att, |a, c| {
        if !a.showing.get() {
            c.set_select_on_show(true); a.selecting.set(true);
            a.request.set(Some(Request::Proposals)); a.retry_show(false);
        }
    }))));
    let w = Rc::downgrade(&att);
    att.key_handler.set(keys::register(view, keys::PRIORITY_SNIPPETS, move |ev, m| w.upgrade().map_or(Proceed, |a| a.on_key(ev, m))));
    att.doc_observer.set(Some(doc.connect_changed(weak_cb!(&shared, |s, d, _, _| s.schedule_reindex(d.path())))));
    editor.after_first_frame(weak_cb!(&att, |a, ed| { a.prime(); preload_icons(ed.view()); }));
    shared.editors.borrow_mut().push(att);
    shared.index_document(doc);
    if shared.feed.s.borrow().walked_dir.is_none() { shared.walk_files(); }
}
#[rustfmt::skip]
pub fn detach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let Some(s) = shared_of(state) else { return };
    let rem = {
        let mut eds = s.editors.borrow_mut();
        eds.iter().position(|a| std::ptr::eq(a.editor.as_ptr(), Rc::as_ptr(editor))).map(|i| eds.remove(i))
    };
    let Some(a) = rem else { return };
    a.shutdown();
    let p = editor.document().path();
    let deb = s.feed.timers.borrow_mut().remove(p).map(|(d, _)| d);
    if let Some(d) = deb { d.cancel(); }
    s.disk_text_unread(p);
    {
        let mut f = s.feed.s.borrow_mut();
        for l in keys_naming(f.unreadable.iter(), p, |k| f.real(k)) { f.unreadable.remove(&l); }
    }
    glib::idle_add_local_once(weak_cb!(&s, |s| s.index_changed(false)));
}

#[rustfmt::skip]
impl Attached {
    fn defer(self: &Rc<Self>, f: fn(&Rc<Self>)) {
        let w = Rc::downgrade(self);
        glib::idle_add_local_full(glib::Priority::HIGH, move || {
            if let Some(a) = w.upgrade() { f(&a); }
            glib::ControlFlow::Break
        });
    }
    fn shutdown(&self) {
        if let Some(v) = self.view.upgrade() {
            if let Some(id) = self.key_handler.take() { keys::unregister(&v, id); }
            let c = v.completion();
            c.hide();
            if let Some(id) = self.show_handler.take() { c.disconnect(id); }
            c.remove_provider(&self.provider);
        }
        if let (Some(d), Some(id)) = (self.doc.upgrade(), self.doc_observer.take()) { d.disconnect(id); }
        self.driver.shutdown();
        self.provider.imp().attached.replace(Weak::new());
    }
    fn on_key(self: &Rc<Self>, ev: &keys::KeyEvent, mode: VimMode) -> Propagation {
        if mode != VimMode::Insert { return Proceed; }
        self.prime();
        use gdk::{Key, ModifierType as M};
        let mods = ev.state & (M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK | M::HYPER_MASK);
        let ctrl = mods == M::CONTROL_MASK;
        if ev.keyval == Key::Escape || (ctrl && ev.keyval == Key::bracketleft) || (ctrl && ev.vim && ev.keyval == Key::c) {
            let vis = self.popup_visible();
            self.hide();
            if ev.vim { self.driver.end_sessions(); }
            else if ev.keyval == Key::Escape && !vis && self.driver.is_active() { self.driver.end_sessions(); return Stop; }
            return Proceed;
        }
        if mods.is_empty() && matches!(ev.keyval, Key::Tab | Key::KP_Tab | Key::ISO_Left_Tab) {
            self.hide();
            let back = ev.keyval == Key::ISO_Left_Tab || ev.state.contains(M::SHIFT_MASK);
            let stop = self.shared.upgrade().and_then(|s| Some((s.state()?, s)))
                .is_some_and(|(st, s)| self.driver.tab(back, &st.snippets(), |n| s.macro_defined(n)).consumes_key());
            return if stop { Stop } else { Proceed };
        }
        if ev.keyval == Key::BackSpace && mods.is_empty() && self.popup_visible() { self.defer(Self::after_backspace); return Proceed; }
        let Some(c) = snippets::typed_char(ev.keyval, ev.state) else { return Proceed };
        if self.autosnippet(c) { return Stop; }
        if let Some(doc) = self.doc.upgrade() && self.pending_key.replace(Some((c, doc.version()))).is_none() {
            self.defer(Self::after_key);
        }
        Proceed
    }
    fn autosnippet(&self, c: char) -> bool {
        let Some(s) = self.shared.upgrade() else { return false };
        let Some(st) = s.state().filter(|st| st.config.typing.autosnippets) else { return false };
        let snips = st.snippets();
        let Some(m) = self.driver.autosnippet(&snips, c) else { return false };
        self.hide();
        self.driver.type_and_expand(c, &m, |n| s.macro_defined(n))
    }
    fn prime(&self) {
        if self.primed.get() { return; }
        let Some(v) = self.view.upgrade() else { return };
        if popup_widget(&v).is_none() { self.emit_req(&v, Request::Prime); v.completion().hide(); }
        self.primed.set(popup_widget(&v).is_some());
    }
    fn after_key(self: &Rc<Self>) {
        let Some((c, ver)) = self.pending_key.take() else { return };
        let (Some(v), Some(doc), Some(s)) = (self.view.upgrade(), self.doc.upgrade(), self.shared.upgrade()) else { return };
        if doc.version() == ver { return; }
        let Some(st) = s.state() else { return };
        let buf = v.buffer();
        let mut bef = buf.iter_at_mark(&buf.get_insert());
        if !bef.backward_char() || bef.char() != c { return; }
        let Some(pos) = Position::at_cursor(&doc, &buf) else { return };
        let (cfg, req) = (&st.config.completion, CompletionRequest::new(&pos.ctx, &pos.line_before));
        let Some(trig) = trigger_for(&s.db.borrow(), &pos.at_cursor, &req, c, cfg.auto, cfg.min_word as usize) else { return };
        let cur = self.stash_is_current().then(|| self.stash.take()).flatten();
        let Some(stash) = cur.or_else(|| self.compute_with(Some(pos))) else { self.hide(); return; };
        let sel = self.should_select(&stash, trig == Trigger::Word);
        if (c.is_alphanumeric() || c == '_') && self.popup_visible() && self.selecting.get() == sel {
            self.stash.replace(Some(stash));
            return;
        }
        self.show_stash(stash, sel);
    }
    fn after_backspace(self: &Rc<Self>) {
        if !self.popup_visible() { return; }
        let stash = if self.stash_is_current() { self.stash.take() } else { self.compute_with(None) };
        let Some(stash) = stash.filter(|s| !s.items.is_empty()) else { self.hide(); return; };
        let sel = self.should_select(&stash, stash.is_word);
        if self.selecting.get() != sel { self.show_stash(stash, sel); } else { self.stash.replace(Some(stash)); }
    }
    fn should_select(&self, stash: &Stash, is_word: bool) -> bool {
        !stash.exact && !(is_word && self.shared.upgrade().is_some_and(|s| self.whole_word(&s, &stash.needle)))
    }
    /// Fast-path: checks `WordList::contains_word` before synchronous `libspelling`.
    fn whole_word(&self, s: &Shared, word: &str) -> bool {
        s.words.borrow().contains_word(word)
            || self.editor.upgrade().and_then(|e| spell::adapter(&e)).and_then(|a| a.checker()).is_none_or(|c| c.check_word(word))
    }
    fn show(self: &Rc<Self>, select_first: bool) -> bool {
        self.prime();
        match self.compute_with(None) {
            Some(st) => { let sel = select_first && !st.exact; self.show_stash(st, sel) }
            None => { self.hide(); false }
        }
    }
    fn show_stash(self: &Rc<Self>, stash: Stash, sel: bool) -> bool {
        let Some(v) = self.view.upgrade() else { return false };
        if stash.items.is_empty() { self.hide(); return false; }
        self.stash.replace(Some(stash));
        let c = v.completion();
        if self.popup_visible() { c.hide(); }
        c.set_select_on_show(sel); self.selecting.set(sel);
        self.emit_req(&v, Request::Proposals);
        self.retry_show(true);
        true
    }
    fn retry_show(self: &Rc<Self>, need_stash: bool) {
        let cv = self.cursor_and_ver().unwrap_or_default();
        glib::idle_add_local_once(weak_cb!(self, |a| {
            let Some(v) = a.view.upgrade() else { return };
            let ok = if need_stash { a.stash_is_current() } else { a.cursor_and_ver() == Some(cv) };
            if !a.popup_visible() && ok && v.has_focus() { a.emit_req(&v, Request::Proposals); }
        }));
    }
    fn cursor_and_ver(&self) -> Option<(i32, u64)> {
        let (v, d) = (self.view.upgrade()?, self.doc.upgrade()?);
        Some((v.buffer().iter_at_mark(&v.buffer().get_insert()).offset(), d.version()))
    }
    fn emit_req(&self, view: &TexView, req: Request) {
        self.request.set(Some(req)); self.showing.set(true); view.emit_show_completion(); self.showing.set(false);
    }
    fn hide(&self) {
        if let Some(v) = self.view.upgrade() && self.popup_visible() { v.completion().hide(); }
        self.stash.replace(None);
    }
    fn popup_visible(&self) -> bool { self.view.upgrade().and_then(|v| popup_widget(&v)).is_some_and(|p| p.is_visible()) }
    fn stash_is_current(&self) -> bool {
        let Some((cur, ver)) = self.cursor_and_ver() else { return false };
        self.stash.borrow().as_ref().is_some_and(|s| s.version == ver && s.cursor == cur)
    }
    fn compute_with(&self, pos: Option<Position>) -> Option<Stash> {
        self.computations.set(self.computations.get() + 1);
        let (v, doc, s) = (self.view.upgrade()?, self.doc.upgrade()?, self.shared.upgrade()?);
        let (st, buf) = (s.state()?, v.buffer());
        if buf.has_selection() { return None; }
        let pos = pos.or_else(|| Position::at_cursor(&doc, &buf))?;
        let req = CompletionRequest::new(&pos.ctx, &pos.line_before);
        if is_file_target(&s.db.borrow(), &req) { s.name_files_for(&st, &doc); }
        let mut items = Vec::new();
        {
            let (words, idx) = (s.words.borrow(), st.workspace.index.borrow());
            s.completer.borrow_mut().complete(&s.db.borrow(), &st.snippets(), &idx, &words, &req, &mut items);
        }
        let (typed, arg_cmd) = (&pos.line_before[req.replace_start()..], argument_command(&pos.line_before));
        let closing = arg_cmd == Some("end");
        if closing {
            let cur = buf.iter_at_mark(&buf.get_insert());
            let mut st_it = cur;
            st_it.set_offset((cur.offset() - i32::try_from(OPEN_ENV_SCAN).unwrap_or(i32::MAX)).max(0));
            if let Some(open) = open_environment(buf.slice(&st_it, &cur, true).rsplit('\n')) {
                promote_open_environment(&mut items, &open, typed);
            }
        }
        items.truncate(st.config.completion.max_items as usize);
        let exact = items.iter().any(|i| completes_nothing(i, typed))
            || (closing && items.iter().any(|i| i.kind == ItemKind::Environment && i.label == typed));
        let is_word = !req.is_command() && matches!(pos.at_cursor, Context::Text | Context::TextInMath) && arg_cmd.is_none();
        Some(Stash { version: doc.version(), cursor: pos.cursor_char, items, needle: req.prefix.into(), exact, is_word })
    }
    fn populate(&self, store: &gio::ListStore) { if self.request.take() == Some(Request::Proposals) { self.fill(store); } else { store.remove_all(); } }
    fn refilter(&self, store: &gio::ListStore) { if self.popup_visible() { self.fill(store); } else { store.remove_all(); } }
    fn fill(&self, store: &gio::ListStore) {
        if !self.stash_is_current() { self.stash.replace(self.compute_with(None)); }
        let objs: Vec<glib::Object> = self.stash.borrow().as_ref().map_or_else(Vec::new, |s| {
            let n: Rc<str> = Rc::from(glib::casefold(&s.needle).as_str());
            s.items.iter().map(|it| Proposal::new(it.clone(), n.clone()).upcast()).collect()
        });
        store.splice(0, store.n_items(), &objs);
        self.model.replace(store.downgrade());
    }
    fn accept(&self, item: &Item) {
        let (Some(v), Some(doc), Some(s)) = (self.view.upgrade(), self.doc.upgrade(), self.shared.upgrade()) else { return };
        if !v.is_editable() { return; }
        let buf = v.buffer();
        let Some(pos) = Position::at_cursor(&doc, &buf) else { return };
        let req = CompletionRequest::new(&pos.ctx, &pos.line_before);
        let (typed, next) = (&pos.line_before[req.replace_start()..], pos.line_after.chars().next());
        let cmd = argument_command(&pos.line_before).map(|c| c.trim_end_matches('*'));
        let rep = |txt: &str| self.driver.as_undo_step(|| replace_before_cursor(&buf, typed, txt));
        match &item.insert {
            Insert::Text(n) if item.kind == ItemKind::Environment && cmd == Some("begin") => self.accept_environment(&s, &pos, n, typed),
            Insert::Text(n) if item.kind == ItemKind::Environment && cmd == Some("end") => rep(&if next == Some('}') { n.clone() } else { format!("{n}}}") }),
            Insert::Text(t) => rep(t),
            Insert::Snippet(_) if matches!(item.kind, ItemKind::Command | ItemKind::UserMacro) && matches!(next, Some('{' | '[')) => rep(&item.label),
            Insert::Snippet(cs) => if let Err(e) = self.driver.expand_chunks(cs, typed) { tracing::warn!("cannot insert {}: {e}", item.label); },
        }
        s.completer.borrow_mut().record_accepted(&item.label);
        self.stash.replace(None);
    }
    fn accept_environment(&self, s: &Shared, pos: &Position, name: &str, typed: &str) {
        let (Some(v), Some(ed)) = (self.view.upgrade(), self.editor.upgrade()) else { return };
        let (buf, has_b) = (v.buffer(), pos.line_after.starts_with('}'));
        let linked = super::envtools::linked(&ed).is_some_and(|l| l.name.start <= pos.offset && pos.offset <= l.name.end);
        let closed = linked || !super::typing::is_env_unclosed(&ed, pos.line, pos.col, name, false);
        let Some(begin) = pos.line_before.rfind("\\begin").filter(|_| !closed) else {
            let txt = if has_b { name.to_owned() } else { format!("{name}}}") };
            self.driver.as_undo_step(|| replace_before_cursor(&buf, typed, &txt));
            return;
        };
        let mut tb = pos.line_before[begin..].to_owned();
        if has_b {
            let mut after = buf.iter_at_mark(&buf.get_insert());
            after.forward_char(); buf.place_cursor(&after); tb.push('}');
        }
        let chunks = s.db.borrow().env_snippet(name);
        if let Err(e) = self.driver.expand_chunks(&chunks, &tb) { tracing::warn!("cannot insert the environment {name}: {e}"); }
    }
}

#[rustfmt::skip]
pub fn completes_nothing(item: &Item, typed: &str) -> bool {
    if item.kind == ItemKind::Environment { return false; }
    match &item.insert {
        Insert::Text(t) => t == typed,
        Insert::Snippet(cs) => {
            let mut txt = String::new();
            for c in cs {
                match c {
                    Chunk::Text(t) => txt.push_str(t),
                    Chunk::Stop { n: 0, default } if default.is_empty() => {}
                    _ => return false,
                }
            }
            txt.trim_end() == typed
        }
    }
}
#[rustfmt::skip]
fn replace_before_cursor(buf: &gtk::TextBuffer, typed: &str, text: &str) {
    let (mut start, mut end) = (buf.iter_at_mark(&buf.get_insert()), buf.iter_at_mark(&buf.get_insert()));
    start.backward_chars(i32::try_from(typed.chars().count()).unwrap_or(0));
    if buf.slice(&start, &end, true) != typed { return; }
    buf.begin_user_action();
    if start != end { buf.delete(&mut start, &mut end); }
    buf.insert(&mut start, text);
    buf.end_user_action();
}
#[rustfmt::skip]
fn promote_open_environment(items: &mut Vec<Item>, open: &str, typed: &str) {
    if !open.starts_with(typed) { return; }
    let best = items.first().map_or(0, |i| i.score);
    let mut it = match items.iter().position(|i| i.kind == ItemKind::Environment && i.label == open) {
        Some(at) => items.remove(at),
        None => Item { label: open.into(), insert: Insert::Text(open.into()), kind: ItemKind::Environment, detail: Some("open environment".into()), glyph: None, score: best },
    };
    it.score = it.score.max(best) + 1;
    items.insert(0, it);
}
#[rustfmt::skip]
pub fn open_environment<S: AsRef<str>>(lines: impl IntoIterator<Item = S>) -> Option<String> {
    let (mut left, mut closed) = (OPEN_ENV_SCAN, Vec::<String>::new());
    for line in lines {
        let line = line.as_ref();
        let from = line.ceil_char_boundary(line.len().saturating_sub(left));
        for (begin, name) in env_tokens(&line[from..]).into_iter().rev() {
            if !begin { closed.push(name.into()); }
            else if let Some(i) = closed.iter().rposition(|n| n == name) { closed.truncate(i); }
            else { return Some(name.into()); }
        }
        left = left.checked_sub(line.len() + 1)?;
    }
    None
}
#[rustfmt::skip]
fn env_tokens(line: &str) -> Vec<(bool, &str)> {
    let (mut out, b, mut i) = (Vec::new(), line.as_bytes(), 0);
    while i < b.len() {
        match b[i] {
            b'%' => break,
            b'\\' => {
                let r = &line[i + 1..];
                let w = r.bytes().take_while(u8::is_ascii_alphabetic).count();
                if w == 0 { i += 2; continue; }
                let bg = match &r[..w] { "begin" => Some(true), "end" => Some(false), _ => None };
                if let Some(bg) = bg && let Some(a) = r[w..].trim_start_matches([' ', '\t']).strip_prefix('{')
                    && let Some(c) = a.find('}').filter(|&c| c > 0 && !a[..c].contains(['{', '\\', '%']))
                { out.push((bg, &a[..c])); }
                i += 1 + w;
            }
            _ => i += 1,
        }
    }
    out
}

#[rustfmt::skip]
struct Position {
    offset: usize, cursor_char: i32, line: u32, col: usize,
    line_before: String, line_after: String, at_cursor: Context, ctx: Context,
}
#[rustfmt::skip]
impl Position {
    fn at_cursor(doc: &Document, buf: &gtk::TextBuffer) -> Option<Self> {
        let cur = buf.iter_at_mark(&buf.get_insert());
        let offset = doc.byte_offset(&cur);
        let (line, col) = doc.line_index().position(offset);
        let mut text = doc.line_text(line)?;
        if text.ends_with('\r') { text.pop(); }
        let col = (col as usize).min(text.len());
        if !text.is_char_boundary(col) { return None; }
        let at_cursor = doc.context_at_line_col(line, &text, col as u32);
        let ctx = match &at_cursor {
            Context::CommandName { start } => doc.context_at_line_col(line, &text, *start),
            Context::Arg { cmd, kind: ArgKind::Env, start, .. } if &**cmd == "begin" => {
                match text.get(..(*start as usize).min(col)).and_then(|h| h.rfind("\\begin")) {
                    Some(bs) => doc.context_at_line_col(line, &text, bs as u32),
                    None => at_cursor.clone(),
                }
            }
            _ => at_cursor.clone(),
        };
        let line_after = text.split_off(col);
        Some(Self { offset, cursor_char: cur.offset(), line, col, line_before: text, line_after, at_cursor, ctx })
    }
}
#[rustfmt::skip]
fn popup_widget(view: &TexView) -> Option<gtk::Widget> {
    let mut ch = view.first_child();
    while let Some(w) = ch {
        if w.is::<gtk::Popover>() && w.type_().name().starts_with("GtkSourceCompletion") { return Some(w); }
        ch = w.next_sibling();
    }
    None
}

// ───────────── Public API ─────────────

#[rustfmt::skip]
fn att_of(state: &WindowState, ed: &Editor) -> Option<Rc<Attached>> {
    shared_of(state)?.editors.borrow().iter().find(|a| std::ptr::eq(a.editor.as_ptr(), ed)).cloned()
}
#[rustfmt::skip]
pub fn show(state: &WindowState, editor: &Editor) -> bool { att_of(state, editor).is_some_and(|a| a.show(true)) }
#[rustfmt::skip]
pub fn hide(state: &WindowState, editor: &Editor) { if let Some(a) = att_of(state, editor) { a.hide(); } }
#[rustfmt::skip]
pub fn popup_visible(editor: &Editor) -> bool { popup_widget(editor.view()).is_some_and(|p| p.is_visible()) }
#[rustfmt::skip]
pub fn popup(editor: &Editor) -> Option<gtk::Widget> { popup_widget(editor.view()) }
#[rustfmt::skip]
pub fn shown_items(state: &WindowState, editor: &Editor) -> Vec<Item> {
    let Some(s) = att_of(state, editor).and_then(|a| a.model.borrow().upgrade()) else { return Vec::new() };
    (0..s.n_items()).filter_map(|i| s.item(i)?.downcast::<Proposal>().ok()?.item()).collect()
}
#[rustfmt::skip]
pub fn items_at_cursor(state: &WindowState, editor: &Editor) -> Vec<Item> {
    att_of(state, editor).and_then(|a| a.compute_with(None)).map(|s| s.items).unwrap_or_default()
}
#[rustfmt::skip]
pub fn proposal_computations(state: &WindowState, editor: &Editor) -> u64 { att_of(state, editor).map_or(0, |a| a.computations.get()) }
#[rustfmt::skip]
pub fn accept(state: &WindowState, editor: &Editor, item: &Item) { if let Some(a) = att_of(state, editor) { a.accept(item); } }
#[rustfmt::skip]
pub fn trigger_at_cursor(state: &WindowState, editor: &Editor, c: char) -> Option<Trigger> {
    let (s, p, cfg) = (shared_of(state)?, Position::at_cursor(editor.document(), editor.buffer().upcast_ref())?, &state.config.completion);
    trigger_for(&s.db.borrow(), &p.at_cursor, &CompletionRequest::new(&p.ctx, &p.line_before), c, cfg.auto, cfg.min_word as usize)
}
#[rustfmt::skip]
pub fn popup_selects_first(state: &WindowState, editor: &Editor) -> bool { att_of(state, editor).is_some_and(|a| a.selecting.get()) }
#[rustfmt::skip]
pub fn snippet_active(state: &WindowState, editor: &Editor) -> bool { att_of(state, editor).is_some_and(|a| a.driver.is_active()) }
#[rustfmt::skip]
pub fn type_and_replace(state: &WindowState, editor: &Editor, c: char, typed: &str, with: &str) -> bool {
    let Some(a) = att_of(state, editor) else { return false };
    a.hide(); a.driver.type_and_replace(c, typed, with)
}
#[rustfmt::skip]
pub fn as_undo_step<R>(state: &WindowState, editor: &Editor, f: impl FnOnce() -> R) -> R {
    match att_of(state, editor) { Some(a) => a.driver.as_undo_step(f), None => f() }
}
#[rustfmt::skip]
pub fn macro_defined(state: &WindowState, name: &str) -> bool { index_defines(&state.workspace.index.borrow(), name) }
#[rustfmt::skip]
pub fn refresh_project(state: &Rc<WindowState>) {
    let Some(s) = shared_of(state) else { return };
    for d in state.workspace.documents() { if d.is_open() { s.index_document(&d); } }
}
#[rustfmt::skip]
pub fn project_busy(state: &WindowState) -> bool { shared_of(state).is_some_and(|s| s.feed.busy()) }
#[rustfmt::skip]
pub fn index_capped(state: &WindowState) -> bool { shared_of(state).is_some_and(|s| s.feed.capped.get()) }
#[rustfmt::skip]
pub fn index_busy(state: &WindowState) -> bool { shared_of(state).is_some_and(|s| s.feed.index_busy()) }
#[rustfmt::skip]
pub fn disk_changed(state: &Rc<WindowState>, path: &Path, own_write: bool) -> bool {
    if !shared_of(state).is_some_and(|s| s.disk_changed(state, path, own_write)) { return false; }
    crate::labels::index_changing(state); crate::outline_panel::refresh(state); true
}
#[rustfmt::skip]
pub fn files_moved(state: &WindowState, moved: &[(PathBuf, bool)]) { if let Some(s) = shared_of(state) { s.files_moved(state, moved); } }
#[rustfmt::skip]
pub fn file_walks(state: &WindowState) -> u64 { shared_of(state).map_or(0, |s| s.feed.walks.get()) }
#[rustfmt::skip]
pub fn base_word_builds(state: &WindowState) -> u64 { shared_of(state).map_or(0, |s| s.feed.base_gen.get()) }
#[rustfmt::skip]
pub fn refresh_after_build(state: &WindowState, pdf: Option<&Path>) { if let Some(s) = shared_of(state) { s.after_build(pdf); } }
#[rustfmt::skip]
pub fn project_feed_state(state: &WindowState) -> String { shared_of(state).map_or_else(|| "no completion".into(), |s| s.feed.describe()) }
#[rustfmt::skip]
pub fn loaded_packages(state: &WindowState) -> Vec<&'static str> { shared_of(state).map(|s| s.db.borrow().loaded_packages()).unwrap_or_default() }

// ───────────── Project Feed ─────────────

type Theorems = Arc<Vec<String>>;
type WordInputs = (Arc<WordList>, Vec<(PathBuf, u64)>);

/// Unified per-path metadata (replaces 6 parallel maps).
#[derive(Default)]
#[rustfmt::skip]
struct FileMeta { disk: bool, class: Option<String>, hash: u64, theorems: Option<Theorems>, real: Option<PathBuf>, merged_gen: u64 }

#[derive(Default)]
#[rustfmt::skip]
struct FeedState {
    meta: HashMap<PathBuf, FileMeta>, unreadable: HashSet<PathBuf>, searched: HashSet<PathBuf>,
    candidates: BTreeMap<PathBuf, (Arc<FileIndex>, Option<String>)>, stale: HashSet<PathBuf>,
    followed: Option<(Option<PathBuf>, HashSet<PathBuf>)>, disk_dirs: BTreeSet<PathBuf>,
    aux_root: Option<PathBuf>, aux_hint: Option<PathBuf>, walked_dir: Option<PathBuf>,
    walked_files: Vec<String>, walked_real: Option<PathBuf>, files_base: Option<PathBuf>,
    bases: HashMap<PathBuf, (Option<PathBuf>, PathBuf)>, named: HashMap<PathBuf, Vec<String>>,
    indexing: HashSet<PathBuf>, index_again: HashSet<PathBuf>, theorems: Theorems, packages: Vec<String>,
    dict_lists: Vec<PathBuf>, dict: Arc<WordList>, base_words: Arc<WordList>,
    base_inputs: Option<WordInputs>, words_inputs: Option<WordInputs>,
}

#[derive(Default)]
#[rustfmt::skip]
struct Feed {
    timers: RefCell<HashMap<PathBuf, (Debouncer, Rc<PathBuf>)>>, words_deb: Debouncer, jobs: Cell<u32>,
    discovering: Cell<bool>, again: Cell<bool>, capped: Cell<bool>, walks: Cell<u64>,
    bases_hash: Cell<u64>, index_gen: Cell<u64>, base_stale: Cell<bool>, base_gen: Cell<u64>,
    words_gen: Cell<u64>, s: RefCell<FeedState>,
}
#[rustfmt::skip]
impl Feed {
    fn pending_timers(&self) -> usize { self.timers.borrow().values().filter(|(d, _)| d.is_pending()).count() }
    fn describe(&self) -> String {
        let s = self.s.borrow();
        format!("{} jobs, {} re-indexing, discovering {}, {} re-index timers, words timer {}",
            self.jobs.get(), s.indexing.len(), self.discovering.get(), self.pending_timers(), self.words_deb.is_pending())
    }
    fn busy(&self) -> bool { self.index_busy() || self.jobs.get() > 0 || self.words_deb.is_pending() }
    fn index_busy(&self) -> bool {
        let s = self.s.borrow();
        self.pending_timers() > 0 || !s.indexing.is_empty() || !s.index_again.is_empty() || self.discovering.get()
    }
}

#[rustfmt::skip]
struct ReadFile { path: PathBuf, key: PathBuf, real: PathBuf, read: Option<(FileIndex, Option<String>)>, listed: bool, hash: u64 }
#[derive(Default)]
#[rustfmt::skip]
struct Discovered { files: Vec<ReadFile>, bibs: Vec<(PathBuf, PathBuf, Option<Vec<BibEntry>>)>, aux: Option<(PathBuf, AuxInfo)>, searched: Vec<PathBuf>, theorems: Theorems }
#[derive(Default)]
#[rustfmt::skip]
struct Wanted {
    files: Vec<PathBuf>, bibs: Vec<PathBuf>, aux: Option<(PathBuf, Vec<PathBuf>)>, dirs: Vec<PathBuf>,
    known: HashSet<PathBuf>, open_stems: Vec<String>, theorems: Theorems, budget: usize, capped: bool,
}

#[rustfmt::skip]
fn bump(c: &Cell<u64>) -> u64 { let n = c.get() + 1; c.set(n); n }
fn is_tex(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "tex")
}
fn read_bounded(p: &Path) -> Option<String> {
    crate::fsutil::read_regular_bounded(p, MAX_FILE_BYTES)
}

#[rustfmt::skip]
impl FeedState {
    fn is_disk(&self, p: &Path) -> bool { self.meta.get(p).is_some_and(|m| m.disk) }
    fn class_of(&self, p: &Path) -> Option<&str> { self.meta.get(p).and_then(|m| m.class.as_deref()) }
    fn real(&self, p: &Path) -> Option<&Path> { self.meta.get(p).and_then(|m| m.real.as_deref()) }
    fn current_theorems(&mut self, idx: &ProjectIndex) -> Theorems {
        let names = idx.theorem_names();
        if *self.theorems != names { self.theorems = Arc::new(names); }
        self.theorems.clone()
    }
    fn base_inputs(&self) -> WordInputs {
        let mut fs: Vec<_> = self.meta.iter().filter(|(p, m)| m.disk && is_tex(p)).map(|(p, m)| (p.clone(), m.hash)).collect();
        fs.sort_unstable();
        (self.dict.clone(), fs)
    }
    fn wanted(&mut self, st: &WindowState) -> Wanted {
        let idx = st.workspace.index.borrow();
        let disk_count = self.meta.values().filter(|m| m.disk).count();
        let mut w = Wanted { theorems: self.current_theorems(&idx), budget: MAX_DISK_FILES.saturating_sub(disk_count), ..Wanted::default() };
        let (open, mut seen) = (open_docs(st, false), HashSet::new());
        let mut push = |p: PathBuf, out: &mut Vec<PathBuf>| {
            if (!idx.files.contains_key(&p) || self.stale.contains(&p)) && !self.unreadable.contains(&p)
                && !open.contains(&p) && seen.insert(p.clone()) { out.push(p); }
        };
        for (p, file) in &idx.files {
            for inc in idx.project_files(p).into_iter().skip(1) { push(inc, &mut w.files); }
            if let Some(r) = magic_root(p, file) { push(r, &mut w.files); }
        }
        let inc_set: HashSet<PathBuf> = w.files.iter().cloned().collect();
        for p in self.stale.iter().filter(|p| idx.files.contains_key(*p) && is_tex(p)) { push(p.clone(), &mut w.files); }
        let rdirs = root_dirs(&idx);
        for (p, file) in &idx.files {
            for s in local_styles(p, file, self.class_of(p), &rdirs) { push(s, &mut w.files); }
        }
        w.files.sort_by_key(|p| !self.is_disk(p));
        w.budget += w.files.iter().take_while(|p| self.is_disk(p)).count();
        w.capped = w.files.iter().skip(w.budget).any(|p| inc_set.contains(p));
        let mut bseen = HashSet::new();
        for (p, file) in &idx.files {
            for b in bibliographies(p, file) {
                if scan::is_bibtex_file(&b) && (!idx.bibs.contains_key(&b) || self.stale.contains(&b))
                    && !self.unreadable.contains(&b) && bseen.insert(b.clone()) { w.bibs.push(b); }
            }
        }
        w.known.extend(idx.files.keys().cloned().chain(self.candidates.keys().cloned()));
        drop(idx);
        if let Some(root) = project_root(st) && (self.aux_root.as_ref() != Some(&root) || self.stale.contains(&root)) {
            let dir = root.parent().unwrap_or(Path::new("/"));
            let mut aux = PathBuf::from(root.file_stem().unwrap_or_default());
            aux.set_extension("aux");
            let mut cs: Vec<_> = self.aux_hint.iter().cloned().collect();
            cs.extend([dir.join(&st.config.build.outdir).join(&aux), dir.join(&aux)]);
            w.aux = Some((root, cs));
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        for doc in st.workspace.documents() {
            w.known.insert(doc.path().to_path_buf());
            if doc.is_open() && let Some(s) = doc.path().file_stem().and_then(|s| s.to_str()) && !w.open_stems.iter().any(|x| x == s) {
                w.open_stems.push(s.into());
            }
            for d in doc.path().parent().into_iter().flat_map(|d| d.ancestors().take(NEARBY_LEVELS + 1)) {
                if d.parent().is_none() || home.as_deref().is_some_and(|h| h.starts_with(d) && h != d) { break; }
                if !self.searched.contains(d) && !w.dirs.iter().any(|x| x == d) { w.dirs.push(d.to_path_buf()); }
                if home.as_deref() == Some(d) { break; }
            }
        }
        w
    }
    fn merge_discovered(&mut self, st: &WindowState, found: Discovered) -> bool {
        let (mut chg, open) = (false, open_docs(st, false));
        self.searched.extend(found.searched);
        for ReadFile { path, key, real, read, listed, hash } in found.files {
            self.stale.remove(&path);
            let m = self.meta.entry(path.clone()).or_default();
            m.real = Some(real);
            if open.contains(&key) { if key != path { self.unreadable.insert(path); } continue; }
            match read {
                Some((idx, cls)) => {
                    m.hash = hash; m.theorems = Some(found.theorems.clone());
                    if listed { self.candidates.insert(path, (Arc::new(idx), cls)); }
                    else { m.disk = true; m.class = cls; st.workspace.index.borrow_mut().update_file(path, Arc::new(idx)); chg = true; }
                }
                None => {
                    m.hash = 0;
                    if st.workspace.index.borrow_mut().files.remove(&path).is_some() {
                        m.disk = false; m.class = None; m.theorems = None; chg = true;
                    }
                    self.unreadable.insert(path);
                }
            }
        }
        chg |= self.promote_candidates(st);
        for (p, real, entries) in found.bibs {
            self.stale.remove(&p);
            self.meta.entry(p.clone()).or_default().real = Some(real);
            let mut idx = st.workspace.index.borrow_mut();
            match entries {
                Some(e) => { idx.bibs.insert(p, Arc::new(e)); chg = true; }
                None => { chg |= idx.bibs.remove(&p).is_some(); self.unreadable.insert(p); }
            }
        }
        if let Some((root, aux)) = found.aux {
            self.stale.remove(&root);
            let is_new = *st.workspace.index.borrow().aux != aux;
            if is_new { st.workspace.index.borrow_mut().aux = Arc::new(aux); }
            self.aux_root = Some(root);
            chg |= is_new;
        }
        chg
    }
    fn promote_candidates(&mut self, st: &WindowState) -> bool {
        let mut moved = false;
        while !self.candidates.is_empty() {
            let proj = open_docs(st, true);
            let mut all = st.workspace.index.borrow().clone();
            for (p, (file, _)) in &self.candidates { all.update_file(p.clone(), file.clone()); }
            let prom: Vec<_> = self.candidates.keys().filter(|c| all.project_files(c).iter().skip(1).any(|x| proj.contains(x))).cloned().collect();
            if prom.is_empty() { break; }
            for p in prom {
                if let Some((file, cls)) = self.candidates.remove(&p) {
                    let m = self.meta.entry(p.clone()).or_default();
                    m.disk = true; m.class = cls;
                    st.workspace.index.borrow_mut().update_file(p, file);
                    moved = true;
                }
            }
        }
        moved
    }
    fn prune(&mut self, st: &WindowState) -> bool {
        let open = open_docs(st, true);
        let mut idx = st.workspace.index.borrow_mut();
        let mut roots: Vec<_> = idx.files.keys().filter(|p| open.contains(*p) || idx.project_files(p).iter().any(|x| open.contains(x))).cloned().collect();
        let magic: Vec<_> = roots.iter().filter_map(|p| magic_root(p, idx.files.get(p)?)).collect();
        roots.extend(magic);
        let mut keep = open.clone();
        for r in &roots { keep.extend(idx.project_files(r)); }
        let (rdirs, mut q) = (root_dirs(&idx), keep.iter().cloned().collect::<Vec<_>>());
        while let Some(p) = q.pop() {
            let Some(file) = idx.files.get(&p) else { continue };
            for s in local_styles(&p, file, self.class_of(&p), &rdirs) {
                if idx.files.contains_key(&s) && !keep.contains(&s) {
                    for inc in idx.project_files(&s) { if keep.insert(inc.clone()) { q.push(inc); } }
                }
            }
        }
        let before = idx.files.len();
        idx.files.retain(|p, _| keep.contains(p));
        let dropped = idx.files.len() < before;
        let bibs: HashSet<_> = idx.files.iter().flat_map(|(p, f)| bibliographies(p, f)).collect();
        idx.bibs.retain(|p, _| bibs.contains(p));
        drop(idx);
        self.disk_dirs = keep.iter().filter(|p| !open.contains(*p)).chain(&bibs)
            .filter_map(|p| self.real(p).unwrap_or(p).parent().map(Path::to_path_buf)).collect();
        let root = project_root(st);
        if self.aux_root.as_ref().is_some_and(|a| !keep.contains(a) && root.as_ref() != Some(a)) {
            st.workspace.index.borrow_mut().aux = Arc::default();
            self.aux_root = None;
        }
        let near: Vec<_> = open.iter().filter_map(|p| p.parent()).flat_map(|d| d.ancestors().take(NEARBY_LEVELS + 1)).map(Path::to_path_buf).collect();
        let mut gone = Vec::new();
        self.candidates.retain(|p, _| {
            let ok = p.parent().is_some_and(|d| near.iter().any(|n| n == d));
            if !ok && let Some(d) = p.parent() { gone.push(d.to_path_buf()); }
            ok
        });
        self.searched.retain(|d| near.iter().any(|n| n == d) && !gone.contains(d));
        let cs = &self.candidates;
        self.meta.retain(|p, m| {
            if keep.contains(p) { return true; }
            let (ic, ib) = (cs.contains_key(p), bibs.contains(p));
            if !ic && !ib { return false; }
            m.disk = false; m.class = None; m.merged_gen = 0;
            if !ic { m.theorems = None; m.hash = 0; }
            true
        });
        dropped
    }
    fn collect_theorem_reindexes(&mut self, st: &WindowState) -> Vec<DocRef> {
        let (mut open, idx) = (Vec::new(), st.workspace.index.borrow());
        let names = self.current_theorems(&idx);
        for (p, file) in &idx.files {
            let Some(with) = self.meta.get_mut(p).and_then(|m| m.theorems.as_mut()) else { continue };
            if Arc::ptr_eq(with, &names) { continue; }
            let chg = |n: &str| with.iter().any(|x| x == n) != names.iter().any(|x| x == n);
            let uses = file.envs.iter().any(|e| chg(&e.name) || e.name.strip_suffix('*').is_some_and(chg));
            if !uses { *with = names.clone(); }
            else if let Some(d) = st.workspace.get(p).filter(|d| d.is_open()) { if !self.indexing.contains(p) { open.push(d); } }
            else { self.stale.insert(p.clone()); }
        }
        open
    }
    fn name_files(&mut self, st: &WindowState, doc: &DocRef) -> Option<Vec<String>> {
        let walked = self.walked_real.clone()?;
        let broot = st.build.get().and_then(|b| b.root());
        let known = self.bases.get(doc.path()).filter(|(r, _)| *r == broot).map(|(_, b)| b.clone());
        if known.is_some() && self.files_base == known { return None; }
        let base = known.unwrap_or_else(|| {
            let b = crate::paste::known_path_base(st, doc).unwrap_or_else(|| walked.clone());
            self.bases.insert(doc.path().to_path_buf(), (broot, b.clone())); b
        });
        if self.files_base.as_ref() == Some(&base) { return None; }
        let files = if base == walked { self.walked_files.clone() } else {
            if self.named.len() >= MAX_NAMED_DIRS && !self.named.contains_key(&base) { self.named.clear(); }
            let wf = &self.walked_files;
            self.named.entry(base.clone()).or_insert_with(|| {
                wf.iter().filter_map(|x| listed_name(&crate::paste::relative_path(&base, &walked.join(x)))).collect()
            }).clone()
        };
        self.files_base = Some(base);
        Some(files)
    }
}

#[rustfmt::skip]
impl Shared {
    fn spawn_job<T: Send + 'static>(self: &Rc<Self>, work: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(Rc<Self>, Option<T>) + 'static) {
        let w = Rc::downgrade(self);
        self.feed.jobs.set(self.feed.jobs.get() + 1);
        glib::spawn_future_local(async move {
            let res = gio::spawn_blocking(work).await.ok();
            if let Some(s) = w.upgrade() { s.feed.jobs.set(s.feed.jobs.get() - 1); done(s, res); }
        });
    }
    /// Zero GLib timer churn per keystroke via deadline-based [`Debouncer`].
    fn schedule_reindex(self: &Rc<Self>, path: &Path) {
        let (deb, key) = {
            let mut map = self.feed.timers.borrow_mut();
            map.get(path).cloned().unwrap_or_else(|| {
                let pb = path.to_path_buf();
                let slot = (Debouncer::new(), Rc::new(pb.clone()));
                map.insert(pb, slot.clone()); slot
            })
        };
        deb.trigger(REINDEX_DELAY, weak_cb!(self, |s| if let Some(d) = s.state().and_then(|st| st.workspace.get(&key)) { s.index_document(&d); }));
    }
    fn index_document(self: &Rc<Self>, doc: &DocRef) {
        let Some(st) = self.state() else { return };
        if !is_latex(doc.path()) { return; }
        let deb = self.feed.timers.borrow().get(doc.path()).map(|(d, _)| d.clone());
        if let Some(d) = deb { d.cancel(); }
        let path = doc.path().to_path_buf();
        let th = {
            let mut f = self.feed.s.borrow_mut();
            if !f.indexing.insert(path.clone()) { f.index_again.insert(path); return; }
            f.current_theorems(&st.workspace.index.borrow())
        };
        let (g, text, used) = (bump(&self.feed.index_gen), doc.text(), th.clone());
        let old = st.workspace.index.borrow().files.get(&path).cloned();
        self.spawn_job(
            move || {
                let cls = document_class(&text).map(str::to_owned);
                let idx = index_file_with_theorems(&text, &used);
                let same = old.filter(|o| **o == idx);
                (idx, cls, same)
            },
            move |s, res| {
                let open = s.state().and_then(|st| st.workspace.get(&path)).filter(|d| d.is_open());
                let (again, act) = {
                    let mut f = s.feed.s.borrow_mut();
                    f.indexing.remove(&path);
                    let again = f.index_again.remove(&path);
                    let newer = f.meta.get(&path).is_some_and(|m| m.merged_gen > g);
                    let act = if let (Some((idx, cls, same)), Some(st)) = (res, s.state()) && open.is_some() && !newer {
                        let unchanged = same.as_ref().is_some_and(|sm| {
                            st.workspace.index.borrow().files.get(&path).is_some_and(|n| Arc::ptr_eq(n, sm))
                                && f.class_of(&path) == cls.as_deref()
                                && Arc::ptr_eq(&th, &f.theorems)
                                && f.followed.as_ref() == Some(&(project_root(&st), open_docs(&st, true)))
                        });
                        let m = f.meta.entry(path.clone()).or_default();
                        m.merged_gen = g; m.theorems = Some(th);
                        if unchanged { Some(true) } else {
                            m.class = cls;
                            st.workspace.index.borrow_mut().update_file(path.clone(), Arc::new(idx));
                            Some(false)
                        }
                    } else { None };
                    (again, act)
                };
                match act { Some(true) => s.schedule_words(), Some(false) => s.index_changed(false), None => {} }
                if again && let Some(d) = open { s.index_document(&d); }
            },
        );
    }
    fn index_changed(self: &Rc<Self>, disk: bool) {
        let Some(st) = self.state() else { return };
        let (reopen, need_walk, disk, base_ok) = {
            let mut f = self.feed.s.borrow_mut();
            let disk = f.promote_candidates(&st) | f.prune(&st) || disk;
            let h = bases_hash(&st.workspace.index.borrow());
            if self.feed.bases_hash.replace(h) != h { f.bases.clear(); }
            let mut pkgs = st.workspace.index.borrow().packages();
            if let Some(c) = project_root(&st).and_then(|r| f.class_of(&r).map(str::to_owned)) { pkgs.push(format!("class-{c}")); }
            {
                let mut db = self.db.borrow_mut();
                if f.packages.iter().any(|p| !pkgs.contains(p)) { *db = CompletionDb::builtin(); }
                db.load_packages(&pkgs);
            }
            f.packages = pkgs;
            let reopen = f.collect_theorem_reindexes(&st);
            let need_walk = f.walked_dir.as_ref().is_none_or(|d| d != &root_dir(&st));
            let base_ok = !self.feed.base_stale.get() && {
                let now = f.base_inputs();
                f.base_inputs.as_ref().is_some_and(|b| Arc::ptr_eq(&b.0, &now.0) && b.1 == now.1)
            };
            f.followed = Some((project_root(&st), open_docs(&st, true)));
            (reopen, need_walk, disk, base_ok)
        };
        for d in reopen { self.index_document(&d); }
        if need_walk { self.walk_files(); }
        self.discover();
        self.watch_outside(&st);
        if !disk { self.schedule_words(); } else if base_ok { self.rebuild_words(); } else { self.rebuild_base_words(); }
    }
    fn watch_outside(&self, st: &Rc<WindowState>) {
        let dirs: BTreeSet<_> = {
            let root_ref = st.workspace.root();
            let root = root_ref.path();
            self.feed.s.borrow().disk_dirs.iter().filter(|d| !d.starts_with(root)).cloned().collect()
        };
        crate::agent::watcher::watch_outside(st, &dirs);
    }
    fn discover(self: &Rc<Self>) {
        if self.feed.discovering.get() { self.feed.again.set(true); return; }
        let Some(st) = self.state() else { return };
        let w = self.feed.s.borrow_mut().wanted(&st);
        self.feed.capped.set(w.capped);
        if w.files.is_empty() && w.bibs.is_empty() && w.aux.is_none() && w.dirs.is_empty() { return; }
        self.feed.discovering.set(true);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let found = gio::spawn_blocking(move || read_wanted(w)).await.ok();
            let Some(s) = weak.upgrade() else { return };
            s.feed.discovering.set(false);
            let chg = found.is_some_and(|f| s.state().is_some_and(|st| s.feed.s.borrow_mut().merge_discovered(&st, f)));
            if chg || s.feed.again.replace(false) { s.index_changed(true); }
        });
    }
    fn after_build(self: &Rc<Self>, pdf: Option<&Path>) {
        let Some(st) = self.state() else { return };
        {
            let mut f = self.feed.s.borrow_mut();
            f.stale.extend(st.workspace.index.borrow().bibs.keys().cloned());
            if let Some(r) = project_root(&st) { f.stale.insert(r); }
            f.aux_hint = pdf.map(|p| p.with_extension("aux"));
            f.aux_root = None; f.unreadable.clear();
        }
        self.walk_files(); self.discover();
    }
    fn disk_changed(self: &Rc<Self>, st: &WindowState, path: &Path, own_write: bool) -> bool {
        let hit = {
            let mut f = self.feed.s.borrow_mut();
            let idx_keys = if own_write { Vec::new() } else {
                let idx = st.workspace.index.borrow();
                let mut ks = keys_naming(idx.files.keys(), path, |k| f.real(k));
                ks.retain(|k| st.workspace.get(k).is_none_or(|d| !d.is_open()));
                ks.extend(keys_naming(idx.bibs.keys(), path, |k| f.real(k)));
                ks
            };
            let unread = keys_naming(f.unreadable.iter(), path, |k| f.real(k));
            if idx_keys.is_empty() && unread.is_empty() { false } else {
                for k in &unread { f.unreadable.remove(k); }
                f.stale.extend(idx_keys); true
            }
        };
        if hit { self.discover(); }
        hit
    }
    fn files_moved(self: &Rc<Self>, st: &WindowState, moved: &[(PathBuf, bool)]) {
        let need = {
            let f = self.feed.s.borrow();
            f.walked_dir.as_ref().is_none_or(|dir| {
                let (skip, listed) = (dir.join(&st.config.build.outdir), f.walked_files.iter().map(String::as_str).collect::<HashSet<_>>());
                moved.iter().any(|(p, exists)| {
                    let Some(rel) = p.strip_prefix(dir).ok().filter(|_| !p.starts_with(&skip)).and_then(listed_name) else { return false };
                    listed.contains(rel.as_str()) != *exists
                        || (!exists && listed.iter().any(|x| x.strip_prefix(rel.as_str()).is_some_and(|r| r.starts_with('/'))))
                })
            })
        };
        if need { self.walk_files(); }
    }
    fn name_files_for(&self, st: &WindowState, doc: &DocRef) {
        let files = self.feed.s.borrow_mut().name_files(st, doc);
        if let Some(files) = files { self.completer.borrow_mut().set_files(files); }
    }
    fn walk_files(self: &Rc<Self>) {
        let Some(st) = self.state() else { return };
        let rdir = root_dir(&st);
        if rdir.parent().is_none() { return; }
        self.feed.s.borrow_mut().walked_dir = Some(rdir.clone());
        let (walk, skip) = (bump(&self.feed.walks), vec![rdir.join(&st.config.build.outdir)]);
        self.spawn_job(
            move || {
                let w = crate::workspace::walk_project(&rdir, &skip, WALK_MAX_FILES, WALK_MAX_DIRS);
                let files: Vec<_> = w.files.iter().filter_map(|f| listed_name(f.strip_prefix(&rdir).ok()?)).collect();
                (files, crate::workspace::normalize(&rdir))
            },
            move |s, res| {
                if let Some((files, real)) = res && s.feed.walks.get() == walk {
                    s.completer.borrow_mut().set_files(files.clone());
                    let mut f = s.feed.s.borrow_mut();
                    f.walked_files = files; f.files_base = Some(real.clone()); f.walked_real = Some(real);
                    f.bases.clear(); f.named.clear();
                }
            },
        );
    }
    fn load_dictionary(self: &Rc<Self>) {
        let lists = self.feed.s.borrow().dict_lists.clone();
        self.spawn_job(
            move || {
                let ts: Vec<_> = lists.iter().filter_map(|p| read_bounded(p)).filter(|t| !t.contains(['\\', '$'])).collect();
                WordList::from_text(&ts.iter().map(String::as_str).collect::<Vec<_>>())
            },
            |s, res| { if let Some(d) = res { s.feed.s.borrow_mut().dict = Arc::new(d); s.rebuild_base_words(); } },
        );
    }
    fn disk_text_unread(&self, path: &Path) {
        let f = self.feed.s.borrow();
        let tex = f.meta.iter().filter(|(p, m)| m.disk && is_tex(p)).map(|(p, _)| p);
        if !keys_naming(tex, path, |k| f.real(k)).is_empty() { self.feed.base_stale.set(true); }
    }
    fn rebuild_base_words(self: &Rc<Self>) {
        let (dict, files) = {
            let mut f = self.feed.s.borrow_mut();
            let inp = f.base_inputs();
            let (d, fs) = (inp.0.clone(), inp.1.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>());
            f.base_inputs = Some(inp);
            (d, fs)
        };
        self.feed.base_stale.set(false);
        let g = bump(&self.feed.base_gen);
        self.spawn_job(
            move || WordList::with_project_texts(dict, files.iter().filter_map(|p| read_bounded(p))),
            move |s, res| {
                if let Some(b) = res && s.feed.base_gen.get() == g {
                    s.feed.s.borrow_mut().base_words = Arc::new(b);
                    s.rebuild_words();
                }
            },
        );
    }
    fn schedule_words(self: &Rc<Self>) { self.feed.words_deb.trigger(WORDS_DELAY, weak_cb!(self, |s| s.rebuild_words())); }
    fn rebuild_words(self: &Rc<Self>) {
        let Some(st) = self.state() else { return };
        self.feed.words_deb.cancel();
        let mut docs: Vec<_> = st.workspace.documents().into_iter().filter(|d| d.is_open() && is_tex(d.path())).collect();
        docs.sort_by(|a, b| a.path().cmp(b.path()));
        let vers: Vec<_> = docs.iter().map(|d| (d.path().to_path_buf(), d.version())).collect();
        let base = {
            let mut f = self.feed.s.borrow_mut();
            let b = f.base_words.clone();
            if f.words_inputs.as_ref().is_some_and(|(bb, vv)| Arc::ptr_eq(bb, &b) && *vv == vers) { return; }
            f.words_inputs = Some((b.clone(), vers));
            b
        };
        let (texts, g) = (docs.iter().map(|d| d.text()).collect::<Vec<_>>(), bump(&self.feed.words_gen));
        self.spawn_job(
            move || WordList::with_project_texts(base, &texts),
            move |s, res| { if let Some(w) = res && s.feed.words_gen.get() == g { s.words.replace(Rc::new(w)); } },
        );
    }
}

#[rustfmt::skip]
fn project_root(st: &WindowState) -> Option<PathBuf> {
    let idx = st.workspace.index.borrow();
    if let Some(r) = st.build.get().and_then(|b| b.root())
        && (idx.files.contains_key(&r) || r.parent().is_some_and(|d| st.workspace.documents().iter().any(|x| x.is_open() && x.path().starts_with(d))))
    { return Some(r); }
    let roots: Vec<_> = idx.files.iter().filter(|(_, f)| f.has_documentclass).map(|(p, _)| p).collect();
    if let Some(act) = st.active_editor().map(|e| e.document().path().to_path_buf())
        && let Some(r) = roots.iter().find(|r| idx.project_files(r).iter().any(|p| p == &act))
    { return Some((*r).clone()); }
    roots.iter().find(|r| st.workspace.get(r).is_some()).or(roots.first()).map(|r| (*r).clone())
}
#[rustfmt::skip]
fn root_dir(st: &WindowState) -> PathBuf {
    project_root(st).and_then(|r| r.parent().map(Path::to_path_buf)).unwrap_or_else(|| st.workspace.root().path().to_path_buf())
}
#[rustfmt::skip]
fn listed_name(rel: &Path) -> Option<String> {
    let n = rel.to_str()?;
    #[cfg(windows)] let n = n.replace('\\', "/");
    #[cfg(not(windows))] let n = n.to_owned();
    (!crate::paste::unsafe_in_latex(&n)).then_some(n)
}
fn lexical_join(dir: &Path, rel: impl AsRef<Path>) -> PathBuf {
    crate::fsutil::clean_path(&dir.join(rel))
}
#[rustfmt::skip]
fn is_file_target(db: &CompletionDb, req: &CompletionRequest<'_>) -> bool {
    match req.ctx {
        Context::Arg { kind, .. } => *kind == ArgKind::File,
        Context::Comment | Context::Verbatim | Context::CommandName { .. } => false,
        _ => !req.is_command() && argument_command(req.line_before).and_then(|c| db.arg_kind(c)) == Some(ArgKind::File),
    }
}
#[rustfmt::skip]
fn keys_naming<'a, 'b>(keys: impl Iterator<Item = &'a PathBuf>, path: &Path, real: impl Fn(&Path) -> Option<&'b Path>) -> Vec<PathBuf> {
    keys.filter(|k| k.starts_with(path) || real(k).is_some_and(|r| r.starts_with(path))
        || (k.file_name() == path.file_name() && crate::workspace::normalize(k) == path)).cloned().collect()
}
#[rustfmt::skip]
fn open_docs(st: &WindowState, latex: bool) -> HashSet<PathBuf> {
    st.workspace.documents().iter().filter(|d| d.is_open() && (!latex || is_latex(d.path()))).map(|d| d.path().to_path_buf()).collect()
}
#[rustfmt::skip]
fn bases_hash(idx: &ProjectIndex) -> u64 {
    let mut h = DefaultHasher::new();
    for (p, f) in &idx.files {
        (p, &f.magic.root, &f.magic.subfiles_parent, f.has_documentclass, f.has_begin_document, f.includes.len()).hash(&mut h);
        for inc in &f.includes { (std::mem::discriminant(&inc.kind), &inc.target).hash(&mut h); }
    }
    h.finish()
}
#[rustfmt::skip]
fn root_dirs(idx: &ProjectIndex) -> Vec<PathBuf> {
    let mut d: Vec<_> = idx.files.iter().filter(|(_, f)| f.has_documentclass).filter_map(|(p, _)| p.parent().map(Path::to_path_buf)).collect();
    d.sort_unstable(); d.dedup(); d
}
#[rustfmt::skip]
fn local_styles(path: &Path, file: &FileIndex, class: Option<&str>, rdirs: &[PathBuf]) -> Vec<PathBuf> {
    let Some(dir) = path.parent() else { return Vec::new() };
    let mut out = Vec::new();
    for pkg in &file.packages {
        let n = format!("{pkg}.sty");
        out.push(lexical_join(dir, &n));
        for r in rdirs.iter().filter(|r| r.as_path() != dir) { out.push(lexical_join(r, &n)); }
    }
    if let Some(c) = class { out.push(lexical_join(dir, format!("{c}.cls"))); }
    out
}
#[rustfmt::skip]
fn magic_root(path: &Path, file: &FileIndex) -> Option<PathBuf> {
    let mut r = lexical_join(path.parent()?, file.magic.root.as_ref()?);
    if r.extension().is_none() { r.set_extension("tex"); }
    Some(r)
}
#[rustfmt::skip]
fn read_wanted(w: Wanted) -> Discovered {
    let (mut found, mut budget) = (Discovered { theorems: w.theorems.clone(), ..Discovered::default() }, w.budget);
    let mut files: Vec<_> = w.files.into_iter().map(|p| (p, false)).collect();
    for dir in &w.dirs {
        found.searched.push(dir.clone());
        let Ok(es) = std::fs::read_dir(dir) else { continue };
        let mut tex: Vec<_> = es.flatten().map(|e| e.path())
            .filter(|p| is_tex(p) && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))).collect();
        tex.sort(); tex.truncate(MAX_NEARBY_PER_DIR);
        for p in tex { if !w.known.contains(&p) && !files.iter().any(|(x, _)| *x == p) { files.push((p, true)); } }
    }
    for (path, listed) in files {
        if budget == 0 { break; }
        budget -= 1;
        let text = read_bounded(&path);
        if listed && text.as_deref().is_none_or(|t| !w.open_stems.iter().any(|s| t.contains(s.as_str()))) { continue; }
        let hash = text.as_deref().map_or(0, |t| { let mut h = DefaultHasher::new(); t.hash(&mut h); h.finish() });
        let real = crate::workspace::normalize(&path);
        let key = if text.is_some() { real.clone() } else { path.clone() };
        let read = text.map(|t| (index_file_with_theorems(&t, &w.theorems), document_class(&t).map(str::to_owned)));
        found.files.push(ReadFile { path, key, real, read, listed, hash });
    }
    for path in w.bibs {
        found.bibs.push((path.clone(), crate::workspace::normalize(&path), read_bounded(&path).map(|t| scan_bib(&t))));
    }
    if let Some((root, cands)) = w.aux {
        let mut aux = AuxInfo::default();
        if let Some((p, t)) = cands.iter().find_map(|p| read_bounded(p).map(|t| (p.clone(), t))) {
            aux = parse_aux(&t);
            let dir = p.parent().unwrap_or(Path::new("/"));
            let (mut q, mut seen) = (aux_inputs(&t).iter().map(|r| lexical_join(dir, r)).collect::<Vec<_>>(), HashSet::new());
            while let Some(inp) = q.pop() {
                if !seen.insert(inp.clone()) || seen.len() > 256 { continue; }
                if let Some(t) = read_bounded(&inp) {
                    aux.labels.extend(parse_aux(&t).labels);
                    q.extend(aux_inputs(&t).iter().map(|r| lexical_join(dir, r)));
                }
            }
        }
        found.aux = Some((root, aux));
    }
    found
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    #[test]
    fn completion_helpers() {
        let oe = |t: &str| open_environment(t.rsplit('\n'));
        for (t, w) in [
            ("\\begin{align}\n  a &= b\n\\end{al", Some("align")), ("\\begin{equation}\n  a = b\n", Some("equation")),
            ("\\begin{itemize}\n\\item a\n\\begin{enumerate}\n\\item b\n", Some("enumerate")),
            ("\\begin{proof}\nWe have\n\\begin{align*}\na\n\\end{align*}\nhence\n\n", Some("proof")),
            ("\\begin{a}\\begin{b}x\\end{b} y", Some("a")), ("\\begin{itemize}\n\\item a % \\end{itemize}\n", Some("itemize")),
            ("\\begin{a}\n\\begin{b}\n\\end{c}\n", Some("b")), ("\\begin{a}\n\\end{a}\n", None), ("plain text", None), ("", None),
        ] { assert_eq!(oe(t).as_deref(), w); }
        let (fl, e) = ("x".repeat(99) + "\n", "é".repeat(OPEN_ENV_SCAN));
        let n = OPEN_ENV_SCAN / fl.len();
        assert_eq!(oe(&format!("\\begin{{near}}\n{}", fl.repeat(n - 1))).as_deref(), Some("near"));
        assert_eq!(oe(&format!("\\begin{{far}}\n{}", fl.repeat(n + 1))), None);
        assert_eq!(oe(&format!("\\begin{{a}}{e}\\begin{{b}}")).as_deref(), Some("b"));
        assert_eq!(oe(&format!("\\begin{{a}}{e}")), None);
        for (s, w) in [
            (r"\ref{eq:co", Some("ref")), (r"see \cite[p.~3]{a,b, c", Some("cite")), (r"\cref*{", Some("cref*")),
            (r"\begin{al", Some("begin")), (r"\\{x", None), (r"{x", None), (r"\frac{a", Some("frac")),
            (r"\frac{a}{b", None), (r"\ref{a}", None), ("", None),
        ] { assert_eq!(argument_command(s), w); }
        let mut db = CompletionDb::builtin();
        db.load_packages(&["hyperref".into()]);
        let (txt, math) = (Context::Text, Context::Math { display: false, env: None });
        let tf = |ctx: &Context, l: &str, c| trigger_for(&db, ctx, &CompletionRequest::new(ctx, l), c, true, 2);
        let arg = |cmd: &str, kind, start| Context::Arg { cmd: cmd.into(), idx: 0, kind, start };
        for (ctx, l, c, w) in [
            (&math, r"$\", '\\', Some(Trigger::Command)), (&math, r"$\fr", 'r', Some(Trigger::Command)),
            (&txt, r"a\\", '\\', None), (&Context::Comment, r"% \fr", 'r', None), (&Context::Verbatim, r"\fr", 'r', None),
            (&arg("ref", ArgKind::Ref, 5), r"\ref{", '{', Some(Trigger::Argument)), (&arg("label", ArgKind::Label, 7), r"\label{", '{', None),
            (&txt, r"see \autoref{", '{', Some(Trigger::Argument)), (&math, r"\frac{", '{', None), (&txt, "a t", 't', None),
            (&txt, "a th", 'h', Some(Trigger::Word)), (&math, "$ab", 'b', None), (&txt, "th.", '.', None),
        ] { assert_eq!(tf(ctx, l, c), w); }
        let req = CompletionRequest::new(&txt, "a th");
        assert_eq!((trigger_for(&db, &txt, &req, 'h', false, 2), trigger_for(&db, &txt, &req, 'h', true, 3)), (None, None));
        assert_eq!((lexical_join(Path::new("/p/ch"), "../refs"), lexical_join(Path::new("/p"), "./a/b.tex")),
            (PathBuf::from("/p/refs"), PathBuf::from("/p/a/b.tex")));
        assert_eq!((shorten("abc", 3), shorten("abcd", 3)), ("abc".into(), "ab…".into()));
        let mk = |k, ins| Item { label: String::new(), insert: ins, kind: k, detail: None, glyph: None, score: 0 };
        let sn = |b| Insert::Snippet(lemma_snippets::parse_body(b).unwrap());
        assert!(completes_nothing(&mk(ItemKind::Command, Insert::Text("\\alpha".into())), "\\alpha"));
        assert!(!completes_nothing(&mk(ItemKind::Command, Insert::Text("\\alpha".into())), "\\alp"));
        assert!(completes_nothing(&mk(ItemKind::Command, sn("\\item $0")), "\\item"));
        assert!(!completes_nothing(&mk(ItemKind::Command, sn("\\frac{$1}{$2}")), "\\frac"));
        assert!(!completes_nothing(&mk(ItemKind::Environment, Insert::Text("align".into())), "align"));
        assert!(completes_nothing(&mk(ItemKind::Label, Insert::Text("eq:a".into())), "eq:a"));
        let dm = |k, s| detail_markup(k, s, DETAIL_CHARS);
        let d = |s| format!("<span alpha=\"55%\" size=\"smaller\">{s}</span>");
        assert_eq!((glyph_markup('α'), glyph_markup('<')),
            ("<span size=\"115%\" weight=\"semibold\">α</span>".into(), "<span size=\"115%\" weight=\"semibold\">&lt;</span>".into()));
        assert_eq!(dm(ItemKind::Command, "{num}{den} · LaTeX"), format!("{{num}}{{den}}{}", d(" · LaTeX")));
        assert_eq!(dm(ItemKind::Command, "a < b · amsmath"), format!("a &lt; b{}", d(" · amsmath")));
        assert_eq!(dm(ItemKind::Command, "LaTeX"), "LaTeX");
        assert_eq!(dm(ItemKind::Label, "3.2 · theorem · Main result"), format!("3.2{}Main result", d(" · theorem · ")));
        assert_eq!(dm(ItemKind::Label, "(1) · equation"), format!("(1){}", d(" · equation")));
        assert_eq!(dm(ItemKind::Label, "theorem · Main result"), format!("{}Main result", d("theorem · ")));
        let fc = lemma_snippets::parse_body("\\frac{$1}{$2}$0").unwrap();
        assert_eq!(snippet_preview(&fc), "\\frac{□}{□}");
        assert_eq!(snippet_preview(&lemma_snippets::parse_body("\\begin{align}\n  $1\n\\end{align}$0").unwrap()), "\\begin{align} □ \\end{align}");
        let cm = |l: &str, ins, k, det: &str, g| comment_for(&Item { label: l.into(), insert: ins, kind: k, detail: Some(det.into()), glyph: g, score: 0 });
        assert_eq!(cm("\\frac", Insert::Snippet(fc), ItemKind::Command, "{num}{den} · LaTeX", None).as_deref(), Some("\\frac{□}{□}"));
        assert_eq!(cm("\\R", Insert::Text("\\R".into()), ItemKind::UserMacro, "\\mathbb{R}", Some('ℝ')).as_deref(), Some("\\mathbb{R}"));
        assert_eq!(cm("\\item", sn("\\item $0"), ItemKind::Command, "LaTeX", None), None);
    }
    #[test]
    fn keys_naming_changed() {
        let dir = crate::fsutil::private_temp_dir("lemma-keys-naming-").unwrap();
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::write(dir.join("real/ch1.tex"), "").unwrap();
        let dir = crate::workspace::normalize(&dir);
        let mut ks = vec![dir.join("real/ch1.tex"), dir.join("real/ch2.tex"), dir.join("other/ch1.tex")];
        #[cfg(unix)] std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        if cfg!(unix) { ks.push(dir.join("link/ch1.tex")); }
        let no_real = |_: &Path| -> Option<&Path> { None };
        let (mut got, mut want) = (keys_naming(ks.iter(), &dir.join("real/ch1.tex"), no_real), vec![dir.join("real/ch1.tex")]);
        if cfg!(unix) { want.push(dir.join("link/ch1.tex")); }
        got.sort(); want.sort();
        assert_eq!(got, want);
        assert_eq!(keys_naming(ks.iter(), &dir.join("real"), no_real), [dir.join("real/ch1.tex"), dir.join("real/ch2.tex")]);
        assert!(keys_naming(ks.iter(), &dir.join("re"), no_real).is_empty());
        std::fs::remove_dir_all(dir.join("real")).unwrap();
        let (link, ren) = (dir.join("link/ch1.tex"), dir.join("refs.bib"));
        let ks = [link.clone(), dir.join("other/ch1.tex"), ren.clone()];
        let rp = HashMap::from([(link.clone(), dir.join("real/ch1.tex")), (ren.clone(), dir.join("central/export.bib"))]);
        let get = |k: &Path| rp.get(k).map(PathBuf::as_path);
        assert_eq!(keys_naming(ks.iter(), &dir.join("real"), get), std::slice::from_ref(&link));
        assert_eq!(keys_naming(ks.iter(), &dir.join("real/ch1.tex"), get), [link]);
        assert!(keys_naming(ks.iter(), &dir.join("real"), no_real).is_empty());
        assert!(keys_naming(ks.iter(), &dir.join("real/ch3.tex"), get).is_empty());
        assert_eq!(keys_naming(ks.iter(), &dir.join("central/export.bib"), get), [ren]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
