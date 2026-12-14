//! Main window: layout, actions, editor tabs, saving, session triggers, and status bar.

mod layout;

use crate::agent::{self, AgentController};
use crate::build_ui::{self, BuildController, Reason};
use crate::document::{DocRef, Document};
use crate::editor::vim::{self, FileCommand, parse_file_command};
use crate::editor::{
    self, Editor, VimMode, annotations, completion, goto, highlight, hover, keys, math_preview,
    pairs, spell, typing,
};
use crate::hooks::{HookId, Hooks};
use crate::pdf::pdf_controller::{self, PdfController};
use crate::review_ui::{self, ReviewController};
use crate::saver::SaveError;
use crate::settings::{self, ConfigFile, LiveConfig, Settings, SettingsFiles};
use crate::ui::{Debouncer, IdleCoalescer, add_action};
use crate::weak_cb;
use crate::workspace::{Workspace, normalize};
use crate::{
    changes_panel, diagnostics_panel, file_commands, find_bar, git_gutter, history_ui, labels,
    lint, outline_panel, palette, pdf, prefs, quick_open, review_persist, search_panel, session,
    shortcuts, wordcount,
};
use adw::prelude::*;
use lemma_config::{Config, Paths, PromptTemplate};
use lemma_snippets::SnippetSet;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const PAGE_FILES: &str = "files";
pub const PAGE_OUTLINE: &str = "outline";
pub const PAGE_REFERENCES: &str = "references";
pub const PAGE_CHANGES: &str = "changes";
pub const PAGE_PROBLEMS: &str = "problems";
pub const PAGE_SEARCH: &str = "search";

pub const SESSION_DEBOUNCE: Duration = Duration::from_secs(2);
pub const CLOSED_TAB_TRIM_DELAY: Duration = Duration::from_secs(1);
pub const INACTIVE_TRIM_DELAY: Duration = Duration::from_secs(60);

const PDF_SEARCH_ACTION: &str = "pdf-search";
const EDITOR_ACTIONS: [&str; 5] = [
    "find",
    "find-replace",
    "find-next",
    "find-prev",
    "goto-line",
];

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

macro_rules! pub_structs {
    ($($(#[$m:meta])* $vis:vis struct $name:ident { $($fvis:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $name { $($fvis $f: $t),* })*
    };
}

macro_rules! one_liners {
    ($($it:tt)*) => { $($it)* };
}

macro_rules! run_all {
    ($($s:tt)*) => { $($s)* };
}

macro_rules! ed_cb {
    ($self:expr, $ed:expr, |$s:ident, $e:ident $(, $a:ident)*| $body:expr) => {{
        let ew = Rc::downgrade($ed);
        weak_cb!($self, |$s $(, $a)*| { if let Some($e) = ew.upgrade() { $body } })
    }};
}

type ConfigChangedFn = dyn Fn(&Rc<WindowState>, ConfigFile);
type RootChangedFn = dyn Fn(&Rc<WindowState>);
pub type NotificationHook = dyn Fn(&str, &gio::Notification);

pub_structs! {
    pub struct Header {
        pub bar: adw::HeaderBar, pub title: adw::WindowTitle, pub open_button: adw::SplitButton,
        pub save_button: gtk::Button, pub build_button: adw::SplitButton, pub build_indicator: adw::Bin,
        pub review_summary: adw::Bin, pub menu: gio::Menu, pub menu_files: gio::Menu,
        pub menu_go: gio::Menu, pub menu_view: gio::Menu,
    }
    pub struct Sidebar {
        pub split: adw::OverlaySplitView, pub stack: adw::ViewStack, pub files: adw::Bin,
        pub outline: adw::Bin, pub references: adw::Bin, pub changes: adw::Bin,
        pub problems: adw::Bin, pub search: adw::Bin,
    }
    pub struct PdfSidebar { pub split: adw::OverlaySplitView, pub slot: adw::Bin, pub toggle: gtk::ToggleButton }
    pub struct AgentPane { pub split: adw::OverlaySplitView, pub slot: adw::Bin, pub controller: OnceCell<Rc<AgentController>> }
    pub struct StatusBar {
        pub bar: gtk::Box, pub file: gtk::Label, pub vim_command: gtk::Label, pub mode: gtk::Label,
        pub selection: gtk::Label, pub latex_context: gtk::Label, pub spell_language: gtk::Label,
        pub word_count: adw::Bin, pub position: gtk::Label, pub build: gtk::Label,
    }
    pub(crate) struct WelcomeRecent {
        pub group: adw::PreferencesGroup, pub list: gtk::ListBox,
        pub open_button: gtk::Button, pub shortcuts: Vec<(&'static str, adw::ShortcutLabel)>,
    }
    struct OverwriteOffer { toast: adw::Toast, doc: Weak<Document>, rebuild: Rc<Cell<Option<Reason>>> }
    #[derive(Default)]
    struct StatusCache {
        pos: Cell<Option<(u32, u32)>>, sel: Cell<(i32, u32)>,
        latex_ctx: RefCell<Option<(String, bool)>>, ctx_idle: IdleCoalescer,
    }
    #[derive(Default)]
    struct Inner {
        editors: RefCell<Vec<Rc<Editor>>>, opening: Cell<bool>, vim_enabled: Cell<bool>,
        editor_focused: Cell<bool>, close_confirmed: Cell<bool>, asking: Cell<u32>,
        snippets: RefCell<Option<Rc<SnippetSet>>>, prompts: RefCell<Option<Rc<Vec<PromptTemplate>>>>,
        config_hooks: Hooks<ConfigChangedFn>, root_hooks: Hooks<RootChangedFn>,
        notification_hook: RefCell<Option<Box<NotificationHook>>>, focus_override: Cell<Option<bool>>,
        root_pinned: Cell<bool>, overwrite_offers: RefCell<HashMap<PathBuf, OverwriteOffer>>,
        trim_timer: RefCell<Option<glib::SourceId>>, trim_delay: Cell<Duration>,
        heap_trim: RefCell<Option<glib::SourceId>>, closed_tab_trim_delay: Cell<Duration>,
        settings_files: RefCell<Option<SettingsFiles>>, session_debouncer: Debouncer,
        session_autosave: Cell<Option<bool>>, session_debounce: Cell<Duration>,
        closed_tabs: RefCell<Vec<PathBuf>>, focus_saved_panes: Cell<Option<(bool, bool, bool)>>,
        status_cache: StatusCache,
    }
    pub struct WindowState {
        pub app: adw::Application, pub window: adw::ApplicationWindow, pub config: LiveConfig,
        pub paths: Option<Paths>, pub workspace: Rc<Workspace>, pub toasts: adw::ToastOverlay,
        pub banner: adw::Banner, pub header: Header, pub sidebar: Sidebar, pub agent: AgentPane,
        pub paned: gtk::Paned, pub pdf_pane: adw::Bin, pub pdf_sidebar: PdfSidebar,
        pub tab_view: adw::TabView, pub tab_bar: adw::TabBar, pub tab_overview: adw::TabOverview,
        pub find_slot: adw::Bin, pub status: StatusBar, pub scripted: bool,
        pub build: OnceCell<BuildController>, pub review: OnceCell<ReviewController>,
        pub pdf: OnceCell<PdfController>, pub editor_menu: gio::Menu,
        editor_pdf_menu: gio::Menu, editor_stack: gtk::Stack,
        pub(crate) welcome_recent: WelcomeRecent, inner: Inner,
    }
}

impl Sidebar {
    one_liners! {
        pub fn show_page(&self, name: &str) { self.stack.set_visible_child_name(name); self.split.set_show_sidebar(true) }
        pub fn dismiss_overlay(&self) { if self.split.is_collapsed() { self.split.set_show_sidebar(false); } }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveChoice {
    Save,
    Discard,
    Cancel,
}

struct Asking<'a>(&'a Cell<u32>);
impl<'a> Asking<'a> {
    fn begin(c: &'a Cell<u32>) -> Self {
        c.set(c.get() + 1);
        Self(c)
    }
}
impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

struct Versions(Vec<(Weak<Document>, u64)>);
impl Versions {
    fn of(docs: &[DocRef]) -> Self {
        Self(
            docs.iter()
                .map(|d| (Rc::downgrade(d), d.version()))
                .collect(),
        )
    }
    fn edited_since(&self, docs: &[DocRef]) -> bool {
        docs.iter().filter(|d| d.is_dirty()).any(|d| {
            !self
                .0
                .iter()
                .any(|(w, v)| std::ptr::eq(w.as_ptr(), Rc::as_ptr(d)) && *v == d.version())
        })
    }
}

impl WindowState {
    one_liners! {
        pub fn new(app: &adw::Application, cfg: Rc<Config>, paths: Option<Paths>, ws: Rc<Workspace>, sc: bool) -> Rc<Self> { Self::build(app, cfg, None, paths, ws, sc) }
        pub fn new_with_settings(app: &adw::Application, st: &Settings, paths: Option<Paths>, ws: Rc<Workspace>, sc: bool) -> Rc<Self> { Self::build(app, st.config.clone(), Some(st), paths, ws, sc) }
        pub fn agent_controller(&self) -> Option<&Rc<AgentController>> { self.agent.controller.get() }
        pub fn pin_root(&self) { self.inner.root_pinned.set(true) }
        pub fn unpin_root(&self) { self.inner.root_pinned.set(false) }
        pub(crate) fn is_root_pinned(&self) -> bool { self.inner.root_pinned.get() }
        pub fn opens_inside_root(&self, p: &Path) -> bool { normalize(p).starts_with(self.workspace.root().path()) || self.workspace.is_empty() }
        pub fn editors(&self) -> Vec<Rc<Editor>> { self.inner.editors.borrow().clone() }
        pub fn active_editor(&self) -> Option<Rc<Editor>> { self.editor_for_widget(&self.tab_view.selected_page()?.child()) }
        pub fn editor_for(&self, doc: &DocRef) -> Option<Rc<Editor>> { self.inner.editors.borrow().iter().find(|e| Rc::ptr_eq(e.document(), doc)).cloned() }
        fn editor_for_widget(&self, w: &gtk::Widget) -> Option<Rc<Editor>> { self.inner.editors.borrow().iter().find(|e| e.widget().upcast_ref::<gtk::Widget>() == w).cloned() }
        pub fn editor_page(&self) -> Option<glib::GString> { self.editor_stack.visible_child_name() }
        pub(crate) fn page_of(&self, ed: &Editor) -> Option<adw::TabPage> { ed.widget().is_ancestor(&self.tab_view).then(|| self.tab_view.page(ed.widget())) }
        fn is_active(&self, ed: &Rc<Editor>) -> bool { self.active_editor().is_some_and(|a| Rc::ptr_eq(&a, ed)) }
        fn is_workspace_doc(&self, d: &DocRef) -> bool { self.workspace.get(d.path()).is_some_and(|x| Rc::ptr_eq(&x, d)) }
        pub fn save_active(self: &Rc<Self>) { if let Some(ed) = self.active_editor() { self.save_document(ed.document()); } }
        pub fn save_document(self: &Rc<Self>, doc: &DocRef) { self.user_save(doc, false) }
        pub fn save_all(self: &Rc<Self>) { self.save_all_then(|_| {}) }
        pub fn offer_overwrite(self: &Rc<Self>, doc: &DocRef) { self.offer_overwrite_with(doc, None) }
        pub fn offer_overwrite_and_build(self: &Rc<Self>, doc: &DocRef, r: Reason) { self.offer_overwrite_with(doc, Some(r)) }
        pub fn request_build(&self, r: Reason) { if let Some(b) = self.build.get() { b.request(r); } }
        pub fn toast(&self, msg: &str) { self.toasts.add_toast(set! { adw::Toast::new(msg); set_use_markup(false) }) }
        pub fn snippets(&self) -> Rc<SnippetSet> { self.inner.snippets.borrow_mut().get_or_insert_with(|| Rc::new(SnippetSet::defaults())).clone() }
        pub fn set_snippets(self: &Rc<Self>, s: Rc<SnippetSet>) { self.inner.snippets.replace(Some(s)); self.notify_config_changed(ConfigFile::Snippets) }
        pub fn prompts(&self) -> Rc<Vec<PromptTemplate>> { self.inner.prompts.borrow_mut().get_or_insert_with(|| Rc::new(lemma_config::default_prompts())).clone() }
        pub fn set_prompts(self: &Rc<Self>, p: Rc<Vec<PromptTemplate>>) { if self.inner.prompts.borrow().as_ref() != Some(&p) { self.inner.prompts.replace(Some(p)); self.notify_config_changed(ConfigFile::Prompts); } }
        pub fn connect_config_changed(&self, f: impl Fn(&Rc<WindowState>, ConfigFile) + 'static) -> HookId { self.inner.config_hooks.add(Rc::new(f)) }
        pub fn connect_root_changed(&self, f: impl Fn(&Rc<WindowState>) + 'static) -> HookId { self.inner.root_hooks.add(Rc::new(f)) }
        pub fn disconnect(&self, id: HookId) { let _ = self.inner.config_hooks.remove(id) || self.inner.root_hooks.remove(id); }
        fn notify_config_changed(self: &Rc<Self>, f: ConfigFile) { self.inner.config_hooks.snapshot().iter().for_each(|h| h(self, f)) }
        pub fn set_closed_tab_trim_delay(&self, d: Duration) { self.inner.closed_tab_trim_delay.set(d) }
        pub fn set_trim_delay(&self, d: Duration) { self.inner.trim_delay.set(d) }
        pub fn window_focused(&self) -> bool { self.inner.focus_override.get().unwrap_or_else(|| self.window.is_active()) }
        pub fn set_focus_override(&self, f: Option<bool>) { self.inner.focus_override.set(f) }
        pub fn set_notification_hook(&self, h: Option<Box<NotificationHook>>) { self.inner.notification_hook.replace(h); }
        pub fn vim_enabled(&self) -> bool { self.inner.vim_enabled.get() }
        pub fn session_saves_enabled(&self) -> bool { self.inner.session_autosave.get().unwrap_or(!self.scripted && self.paths.is_some()) && self.config.session.restore }
        pub fn set_session_autosave(&self, on: Option<bool>) { self.inner.session_autosave.set(on); if on == Some(false) { self.cancel_session_save(); } }
        pub fn set_session_debounce(&self, d: Duration) { self.inner.session_debounce.set(d) }
        pub fn session_save_pending(&self) -> bool { self.inner.session_debouncer.is_pending() }
        pub fn save_session_now(self: &Rc<Self>) { self.cancel_session_save(); if self.session_saves_enabled() { session::save(self); } }
        fn cancel_session_save(&self) { self.inner.session_debouncer.cancel() }
        pub fn set_settings_files(&self, f: Option<SettingsFiles>) { self.inner.settings_files.replace(f); }
        pub fn config_file(&self) -> Option<PathBuf> { self.inner.settings_files.borrow().as_ref().map(|f| f.config.clone()) }
        pub fn is_closing(&self) -> bool { self.inner.close_confirmed.get() }
        pub fn is_asking(&self) -> bool { self.inner.asking.get() > 0 }
        fn relative_path(&self, p: &Path) -> String { self.workspace.root().relative(p).unwrap_or(p).display().to_string() }
        fn root_display(&self) -> String { crate::fsutil::tilde_path(self.workspace.root().path()) }
        pub fn set_opening(&self, opening: bool) { self.inner.opening.set(opening); self.show_editor_page() }
        pub fn select_editor(&self, ed: &Editor) { if let Some(p) = self.page_of(ed) { self.tab_view.set_selected_page(&p); ed.view().grab_focus(); } }
        pub fn set_sidebar_badge(&self, name: &str, count: u32, attn: bool) { if let Some(c) = self.sidebar.stack.child_by_name(name) { set! { self.sidebar.stack.page(&c); set_badge_number(count), set_needs_attention(attn) }; } }
        fn lookup_simple(&self, name: &str) -> Option<gio::SimpleAction> { self.window.lookup_action(name)?.downcast().ok() }
        fn set_action_enabled(&self, name: &str, on: bool) { if let Some(a) = self.lookup_simple(name) { a.set_enabled(on); } }
        fn set_action_state(&self, name: &str, on: bool) { if let Some(a) = self.lookup_simple(name) { a.set_state(&on.into()); } }
        fn after_saves(&self) { if self.build.get().map_or(self.config.build.on_save, BuildController::auto_build_enabled) { self.request_build(Reason::Save); } }
        fn after_user_save(self: &Rc<Self>, doc: &DocRef, r: Result<(), SaveError>) { if self.report_user_save(doc, r) { self.after_saves(); } }
        fn withdraw_overwrite_at(&self, p: &Path) { let o = self.inner.overwrite_offers.borrow_mut().remove(p); if let Some(o) = o { o.toast.dismiss(); } }
        fn withdraw_overwrite(&self, d: &Document) { let m = self.inner.overwrite_offers.borrow().get(d.path()).is_some_and(|o| std::ptr::eq(o.doc.as_ptr(), d)); if m { self.withdraw_overwrite_at(d.path()); } }
        fn spell_enabled(&self) -> bool { self.window.action_state(spell::TOGGLE_ACTION).and_then(|v| v.get::<bool>()).unwrap_or(self.config.spell.enabled) }
        fn refresh_editor_actions(&self) { let on = self.inner.editor_focused.get() && !self.vim_enabled(); EDITOR_ACTIONS.iter().for_each(|n| self.set_action_enabled(n, on)); }
        pub fn send_notification(&self, id: &str, n: &gio::Notification) { if let Some(h) = self.inner.notification_hook.borrow().as_ref() { h(id, n); } else if !self.scripted && !offscreen() { self.app.send_notification(Some(id), n); } }
        pub fn close_other_tabs(&self) { if let Some(sel) = self.tab_view.selected_page() { self.close_pages(|p| p != &sel && !p.is_pinned()); } }
        fn close_pages(&self, pred: impl Fn(&adw::TabPage) -> bool) { let ps: Vec<_> = (0..self.tab_view.n_pages()).map(|i| self.tab_view.nth_page(i)).filter(pred).collect(); ps.iter().for_each(|p| self.tab_view.close_page(p)); }
        fn other_file(&self, doc: &Document, path: Option<&str>) -> Option<PathBuf> { let t = normalize(&self.workspace.root().path().join(path.filter(|p| !p.is_empty())?)); (t != doc.path()).then_some(t) }
        pub fn show_document(self: &Rc<Self>, doc: &DocRef) -> Option<Rc<Editor>> { let ed = self.tab_for(doc)?; self.select_editor(&ed); self.refresh_status(); Some(ed) }
        pub fn replace_tab(self: &Rc<Self>, old: &Editor, new: &Editor) { if let (Some(op), Some(np)) = (self.page_of(old), self.page_of(new)) { self.tab_view.reorder_page(&np, self.tab_view.page_position(&op)); } self.select_editor(new); self.close_editor(old, true) }
        pub fn trim_memory(&self) { if let Some(pdf) = self.pdf.get() && !crate::pdf::detach::window(self).is_some_and(|w| w.is_active()) { pdf.view().trim_cache(); pdf.trim(); } crate::heap::trim() }
        fn close_under_dialogs(&self) -> bool { let open: Vec<adw::Dialog> = self.window.dialogs().iter::<adw::Dialog>().flatten().collect(); open.iter().for_each(adw::Dialog::force_close); self.window.close(); !self.window.is_visible() }
        pub fn session_changed(self: &Rc<Self>) { if self.session_saves_enabled() && self.inner.focus_saved_panes.get().is_none() { self.inner.session_debouncer.trigger(self.inner.session_debounce.get(), weak_cb!(self, |s| if s.session_saves_enabled() { session::save(&s); })); } }
        fn schedule_latex_context(self: &Rc<Self>) { self.inner.status_cache.ctx_idle.schedule(glib::Priority::DEFAULT_IDLE, weak_cb!(self, |s| s.apply_latex_context(s.active_editor().as_deref().and_then(latex_context_info)))); }
        pub(crate) fn offer_switch_project_for_file(&self, path: &Path) { let t = format!("“{}” is outside the current project folder — the agent cannot edit it here", crate::fsutil::display_name(path)); self.toasts.add_toast(set! { toast_btn(&t, "_Switch Project Here", 10); set_action_name(Some("win.switch-project-to-file")) }); }
        fn on_status_click(self: &Rc<Self>, w: &impl IsA<gtk::Widget>, f: fn(&Rc<WindowState>)) { let c = set! { gtk::GestureClick::new(); set_button(gtk::gdk::BUTTON_PRIMARY) }; c.connect_released(weak_cb!(self, |s, g, n, x, y| if n == 1 && g.widget().is_some_and(|w| w.contains(x, y)) { f(&s); })); w.add_controller(c) }
        fn spawn_toast<T: 'static>(self: &Rc<Self>, fut: impl Future<Output = Result<T, String>> + 'static) { let w = Rc::downgrade(self); glib::spawn_future_local(async move { if let Err(e) = fut.await && let Some(s) = w.upgrade() { s.toast(&e); } }); }
        pub fn revert(self: &Rc<Self>, doc: &DocRef) { let d = doc.clone(); self.spawn_toast(async move { d.reload().await }) }
        fn user_save(self: &Rc<Self>, doc: &DocRef, ow: bool) { let (s, d) = (self.clone(), doc.clone()); glib::spawn_future_local(async move { let r = if ow { d.save_overwriting().await } else { d.save().await }; s.after_user_save(&d, r); }); }
        fn save_all_then(self: &Rc<Self>, then: impl FnOnce(&Rc<Self>) + 'static) { let (s, saves) = (self.clone(), self.workspace.save_all_dirty()); glib::spawn_future_local(async move { match saves.await { Ok(()) => { s.after_saves(); then(&s); } Err(f) => s.report_save_failures(f) } }); }
        pub fn save_documents(self: &Rc<Self>, docs: &[DocRef]) { let saves: Vec<_> = docs.iter().map(|d| (d.clone(), d.save())).collect(); let s = self.clone(); glib::spawn_future_local(async move { let mut ok = false; for (d, f) in saves { ok |= s.report_user_save(&d, f.await); } if ok { s.after_saves(); } }); }
        pub fn switch_project_root(self: &Rc<Self>, root: lemma_core::ProjectRoot) -> bool { let moved = root.path() != self.workspace.root().path(); self.workspace.set_root(root); if moved { self.refresh_status(); self.inner.root_hooks.snapshot().iter().for_each(|f| f(self)); } moved }
        pub fn step_tab(&self, fwd: bool) { let n = self.tab_view.n_pages(); if let Some(sel) = (n > 1).then(|| self.tab_view.selected_page()).flatten() { let p = self.tab_view.page_position(&sel); self.tab_view.set_selected_page(&self.tab_view.nth_page(if fwd { (p + 1) % n } else { (p + n - 1) % n })); if let Some(e) = self.active_editor() { e.view().grab_focus(); } } }
        fn show_editor_page(&self) { let p = if self.tab_view.n_pages() > 0 { "tabs" } else if self.inner.opening.get() { "opening" } else { "empty" }; let ch = self.editor_stack.visible_child_name().as_deref() != Some(p); self.editor_stack.set_visible_child_name(p); if p == "empty" && ch { self.focus_welcome(); } }
        fn refresh_welcome_shortcuts(&self) { for (a, l) in &self.welcome_recent.shortcuts { let k = self.app.accels_for_action(a).into_iter().next().map(|s| s.to_string()).or_else(|| crate::app::default_accels(a).and_then(|v| v.into_iter().next())).unwrap_or_default(); l.set_accelerator(&k); } }
        fn refresh_tab_titles(&self) { let eds = self.inner.editors.borrow(); let ps: Vec<&Path> = eds.iter().map(|e| e.document().path()).collect(); for (e, n) in eds.iter().zip(disambiguated_tab_names(&ps)) { if let Some(p) = self.page_of(e) { let t = if e.document().is_dirty() { format!("• {n}") } else { n }; if p.title().as_str() != t { p.set_title(&t); } } } }
        fn trim_heap_soon(self: &Rc<Self>) { if self.inner.heap_trim.borrow().is_none() { let w = Rc::downgrade(self); self.inner.heap_trim.replace(Some(glib::timeout_add_local_once(self.inner.closed_tab_trim_delay.get(), move || { if let Some(s) = w.upgrade() { s.inner.heap_trim.take(); } crate::heap::trim(); }))); } }
        fn activity_changed(self: &Rc<Self>, active: bool) {
            if let Some(t) = self.inner.trim_timer.take() { t.remove(); }
            if !active { self.inner.trim_timer.replace(Some(glib::timeout_add_local_once(self.inner.trim_delay.get(), weak_cb!(self, |s| { s.inner.trim_timer.take(); s.trim_memory(); })))); }
        }
        pub fn set_vim_enabled(self: &Rc<Self>, on: bool) { self.inner.vim_enabled.set(on); self.set_action_state("toggle-vim", on); for ed in self.editors() { if on { self.enable_vim_on(&ed); } else { ed.disable_vim(); } } self.refresh_vim_status(); self.refresh_editor_actions(); }
        fn focus_moved(&self, focus: Option<&gtk::Widget>) { if let Some(f) = focus && f.ancestor(gtk::Popover::static_type()).is_none() && f.ancestor(adw::Dialog::static_type()).is_none() { self.set_action_enabled(PDF_SEARCH_ACTION, f == self.pdf_pane.upcast_ref::<gtk::Widget>() || f.is_ancestor(&self.pdf_pane)); self.inner.editor_focused.set(f.is_ancestor(&self.tab_view) || f.is_ancestor(&self.find_slot)); self.refresh_editor_actions(); } }
    }

    fn build(
        app: &adw::Application,
        config: Rc<Config>,
        settings: Option<&Settings>,
        paths: Option<Paths>,
        workspace: Rc<Workspace>,
        scripted: bool,
    ) -> Rc<Self> {
        workspace.set_scan_config(settings::scan_config(&config.editor));
        editor::guard_input_methods();
        let state = crate::ui::batch_css(|| {
            let s = Rc::new(layout::build(
                app, config, settings, paths, workspace, scripted,
            ));
            run_all! { s.install_actions(); s.install_tab_context_menu(); s.connect_signals(); s.install_hooks(); }
            s
        });
        state.refresh_welcome_shortcuts();
        state.connect_config_changed(|s, f| {
            if f == ConfigFile::Config {
                s.refresh_welcome_shortcuts();
            }
        });
        state.refresh_status();
        state
    }

    fn install_hooks(self: &Rc<Self>) {
        run_all! {
            let _ = self.build.set(build_ui::install(self));
            let _ = self.pdf.set(pdf_controller::install(self));
            let _ = self.review.set(review_ui::install(self));
            let _ = self.agent.controller.set(AgentController::new(self));
            diagnostics_panel::install(self); changes_panel::install(self); review_persist::install(self);
            agent::panel::install(self); agent::inline::install(self); agent::quick::install(self);
            agent::watcher::install(self); agent::history::install(self); keys::install_window(self);
            goto::install(self); crate::files_panel::install(self); outline_panel::install(self);
            labels::install(self); math_preview::install(self); pdf::links::install(self);
            pdf::search::install(self); pdf::sidebar::install(self); pdf::detach::install(self);
            crate::references::install(self, &self.sidebar.references);
            if let Some(pdf) = self.pdf.get() { pdf.wire_extras(); pdf.view().connect_changed(weak_cb!(self, |s, _v| s.session_changed())); }
            search_panel::install(self); find_bar::install(self); lint::install(self);
            wordcount::install(self); git_gutter::install(self); history_ui::install(self);
            crate::editor::envtools::install(self); crate::editor::align::install(self);
            crate::format::install(self); crate::templates::install(self); crate::bibimport::install(self);
            crate::autosave::install(self); crate::recovery::install(self); crate::editor::editing::install(self);
            crate::projects::install(self); crate::quick_open::install(self); crate::palette::preload_recent(self);
        }
    }

    pub async fn open_user_file(
        self: &Rc<Self>,
        path: &Path,
    ) -> Result<Option<Rc<Editor>>, String> {
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
        {
            crate::references::open_pdf(self, path, None);
            return Ok(None);
        }
        let (norm, cur) = (normalize(path), self.workspace.root().path().to_path_buf());
        if norm.starts_with(&cur) || self.workspace.is_empty() {
            if !norm.starts_with(&cur) {
                self.unpin_root();
            }
            return self.open_file(path).await.map(Some);
        }
        let det = crate::workspace::detect_project_root_async(norm.clone())
            .await
            .or_else(|| norm.parent().map(Path::to_path_buf));
        if let Some(dir) = det.as_ref()
            && cur.starts_with(dir)
            && let Ok(root) = lemma_core::ProjectRoot::new(dir)
        {
            self.unpin_root();
            if self.switch_project_root(root) {
                self.toast(&format!(
                    "Project folder expanded to {}",
                    self.root_display()
                ));
            }
            return self.open_file(path).await.map(Some);
        }
        if !self.scripted && crate::templates::launch(&norm).is_ok() {
            self.toast(&format!(
                "Opening “{}” in a new window",
                crate::fsutil::display_name(&norm)
            ));
            return Ok(None);
        }
        let ed = self.open_file(path).await?;
        self.offer_switch_project_for_file(&norm);
        Ok(Some(ed))
    }

    pub async fn open_file(self: &Rc<Self>, path: &Path) -> Result<Rc<Editor>, String> {
        let doc = self.open_document(path).await?;
        self.show_document(&doc)
            .ok_or_else(|| format!("cannot show {}", path.display()))
    }

    pub async fn open_file_in_background(
        self: &Rc<Self>,
        path: &Path,
    ) -> Result<Rc<Editor>, String> {
        let doc = self.open_document(path).await?;
        let ed = self
            .tab_for(&doc)
            .ok_or_else(|| format!("cannot show {}", path.display()))?;
        if self.is_active(&ed) {
            self.refresh_status();
        }
        Ok(ed)
    }

    async fn open_document(self: &Rc<Self>, path: &Path) -> Result<DocRef, String> {
        let norm = normalize(path);
        let root = self.workspace.root().path().to_path_buf();
        if self.workspace.is_empty() && !self.is_root_pinned() && !norm.starts_with(&root) {
            let special = self.workspace.get(&norm).is_none()
                && gio::File::for_path(path)
                    .query_info_future(
                        "standard::type",
                        gio::FileQueryInfoFlags::NONE,
                        glib::Priority::DEFAULT,
                    )
                    .await
                    .is_ok_and(|i| i.file_type() == gio::FileType::Special);
            if special {
                return Err(format!(
                    "cannot open {}: it is not a regular file (a named pipe, a socket or a device)",
                    path.display()
                ));
            }
            if let Some(dir) = crate::workspace::detect_project_root_async(norm).await
                && self.workspace.is_empty()
                && !self.is_root_pinned()
                && dir != self.workspace.root().path()
                && let Ok(r) = lemma_core::ProjectRoot::new(&dir)
            {
                self.switch_project_root(r);
            }
        }
        self.workspace.open(path).await
    }

    fn tab_for(self: &Rc<Self>, doc: &DocRef) -> Option<Rc<Editor>> {
        if let Some(ed) = self.editor_for(doc) {
            return Some(ed);
        }
        let cfg = &self.config.editor;
        let ed = Editor::new(doc, cfg)?;
        run_all! {
            ed.view().apply_editor_layout(cfg.line_spacing, cfg.show_right_margin, cfg.right_margin_position);
            ed.set_style_scheme(editor::style_scheme(cfg, adw::StyleManager::default().is_dark()).as_ref());
            set! { ed.extra_menu(); append_section(None, &self.editor_pdf_menu), append_section(None, &self.editor_menu) };
            self.inner.editors.borrow_mut().push(ed.clone());
            self.tab_view.append(ed.widget()).set_tooltip(&glib::markup_escape_text(&doc.path().display().to_string()));
            self.refresh_tab_titles(); self.connect_editor(&ed); highlight::attach(self, &ed);
            if self.vim_enabled() { self.enable_vim_on(&ed); }
            review_ui::attach_editor(self, &ed); diagnostics_panel::attach_editor(self, &ed);
            completion::attach(self, &ed); typing::attach(self, &ed); keys::attach(self, &ed);
            goto::attach(self, &ed); hover::attach(self, &ed); labels::attach(self, &ed);
            annotations::attach(self, &ed); math_preview::attach(self, &ed); pairs::attach(self, &ed);
            crate::editor::envtools::attach(self, &ed); git_gutter::attach(self, &ed);
            crate::paste::attach(self, &ed); crate::autosave::attach(self, &ed); crate::recovery::attach(self, &ed);
            ed.after_first_frame(weak_cb!(self, |s, e| if s.inner.editors.borrow().iter().any(|x| Rc::ptr_eq(x, e)) { spell::attach_after_first_frame(&s, e); }));
        }
        Some(ed)
    }

    pub(crate) fn focus_welcome(&self) {
        let blocked = self.editor_stack.visible_child_name().as_deref() != Some("empty")
            || self.window.dialogs().n_items() > 0
            || gtk::prelude::GtkWindowExt::focus(&self.window).is_some_and(|f| {
                f.ancestor(gtk::Popover::static_type()).is_some()
                    || f.ancestor(adw::Dialog::static_type()).is_some()
            });
        if blocked {
            return;
        }
        if self.welcome_recent.group.is_visible()
            && let Some(r) = self.welcome_recent.list.row_at_index(0)
        {
            r.grab_focus();
        } else {
            self.welcome_recent.open_button.grab_focus();
        }
    }

    fn connect_editor(self: &Rc<Self>, ed: &Rc<Editor>) {
        let buf = ed.buffer();
        run_all! {
            buf.connect_cursor_position_notify(ed_cb!(self, ed, |s, e, _b| if s.is_active(&e) { s.refresh_position(&e); s.schedule_latex_context(); s.session_changed(); }));
            if let Some(adj) = ed.view().vadjustment() { adj.connect_value_changed(weak_cb!(self, |s, _a| s.session_changed())); }
            buf.connect_has_selection_notify(ed_cb!(self, ed, |s, e, _b| if s.is_active(&e) { s.refresh_position(&e); }));
            buf.connect_modified_changed(ed_cb!(self, ed, |s, e, _b| {
                s.refresh_tab_titles();
                if s.is_active(&e) { s.refresh_status(); }
                if !e.document().is_dirty() { s.withdraw_overwrite(e.document()); }
            }));
        }
    }

    pub fn reopen_closed_tab(self: &Rc<Self>) {
        let next = {
            let (mut st, eds) = (
                self.inner.closed_tabs.borrow_mut(),
                self.inner.editors.borrow(),
            );
            std::iter::from_fn(|| st.pop())
                .find(|p| !eds.iter().any(|e| e.document().path() == p) && p.is_file())
        };
        let Some(path) = next else {
            self.toast("No recently closed tab");
            return;
        };
        let s = self.clone();
        self.spawn_toast(async move { s.open_file(&path).await.map(|_| ()) });
    }

    fn page_detached(self: &Rc<Self>, page: &adw::TabPage) {
        let child = page.child();
        let ed = {
            let mut eds = self.inner.editors.borrow_mut();
            eds.iter()
                .position(|e| e.widget().upcast_ref::<gtk::Widget>() == &child)
                .map(|i| eds.remove(i))
        };
        if let Some(ed) = ed {
            let p = ed.document().path().to_path_buf();
            {
                let mut st = self.inner.closed_tabs.borrow_mut();
                st.retain(|x| x != &p);
                st.push(p);
                if st.len() > 20 {
                    let n = st.len() - 20;
                    st.drain(0..n);
                }
            }
            run_all! {
                find_bar::detach(self, &ed); agent::inline::detach(self, &ed);
                crate::recovery::detach(self, &ed); crate::autosave::detach(self, &ed);
                git_gutter::detach(self, &ed); crate::editor::envtools::detach(self, &ed);
                pairs::detach(self, &ed); math_preview::detach(self, &ed); annotations::detach(self, &ed);
                labels::detach(self, &ed); hover::detach(self, &ed); goto::detach(self, &ed);
                spell::detach(self, &ed); keys::detach(self, &ed); typing::detach(self, &ed);
                completion::detach(self, &ed); review_ui::detach_editor(self, &ed);
                diagnostics_panel::detach_editor(self, &ed); highlight::detach(self, &ed);
                ed.disable_vim();
                let doc = ed.document(); self.workspace.release(doc);
                if !self.is_workspace_doc(doc) || !doc.is_dirty() { self.withdraw_overwrite(doc); }
                ed.tab_closed(); self.trim_heap_soon();
            }
        }
        self.refresh_tab_titles();
        self.refresh_status();
    }

    // ----- saving & overwrites -----

    fn report_save_failures(self: &Rc<Self>, failures: Vec<(PathBuf, SaveError)>) {
        for (path, e) in failures {
            match (&e, self.workspace.get(&path)) {
                (SaveError::ExternallyModified, Some(d)) => self.offer_overwrite(&d),
                (_, Some(d)) if !d.unwritable_chars().is_empty() => self.offer_utf8(&d, &e),
                _ => self.toast(&format!("Could not save {}: {e}", path.display())),
            }
        }
    }

    fn report_user_save(self: &Rc<Self>, doc: &DocRef, res: Result<(), SaveError>) -> bool {
        match res {
            Ok(()) => {
                self.withdraw_overwrite(doc);
                true
            }
            Err(SaveError::ExternallyModified) => {
                self.offer_overwrite(doc);
                false
            }
            Err(e) if doc.unwritable_chars().is_empty() => {
                self.toast(&format!("Could not save “{}”: {e}", doc.display_name()));
                false
            }
            Err(e) => {
                self.offer_utf8(doc, &e);
                false
            }
        }
    }

    fn offer_utf8(self: &Rc<Self>, doc: &DocRef, e: &SaveError) {
        let toast = toast_btn(
            &format!("Could not save “{}”: {e}", doc.display_name()),
            "Save as _UTF-8",
            15,
        );
        let wd = Rc::downgrade(doc);
        toast.connect_button_clicked(weak_cb!(self, |s, _t| {
            let Some(doc) = wd.upgrade().filter(|d| s.is_workspace_doc(d)) else { return };
            let was = doc.charset().filter(|_| !doc.unwritable_chars().is_empty());
            if was.is_some() { doc.convert_to_utf8(); }
            glib::spawn_future_local(async move {
                if s.report_user_save(&doc, doc.save().await) {
                    if let Some(w) = was {
                        s.toast(&format!("“{}” is now saved as UTF-8 (it was {w}). If it loads inputenc for that encoding, change its option to utf8.", doc.display_name()));
                    }
                    s.after_saves();
                }
            });
        }));
        self.toasts.add_toast(toast);
    }

    fn offer_overwrite_with(self: &Rc<Self>, doc: &DocRef, rebuild: Option<Reason>) {
        let path = doc.path().to_path_buf();
        if let Some(o) = self.inner.overwrite_offers.borrow().get(&path)
            && std::ptr::eq(o.doc.as_ptr(), Rc::as_ptr(doc))
        {
            if rebuild.is_some() {
                o.rebuild.set(rebuild);
            }
            return;
        }
        self.withdraw_overwrite_at(&path);
        let toast = toast_btn(
            &format!("“{}” was changed by another program", doc.display_name()),
            "_Overwrite",
            0,
        );
        let rb = Rc::new(Cell::new(rebuild));
        let (wd, r) = (Rc::downgrade(doc), rb.clone());
        toast.connect_button_clicked(weak_cb!(self, |s, _t| {
            let Some(doc) = wd
                .upgrade()
                .filter(|d| s.is_workspace_doc(d) && d.is_dirty())
            else {
                return;
            };
            let rebuild = r.get();
            glib::spawn_future_local(async move {
                match (doc.save_overwriting().await, rebuild) {
                    (Ok(()), Some(reason)) => s.request_build(reason),
                    (Err(SaveError::ExternallyModified), Some(_)) => {
                        s.offer_overwrite_with(&doc, rebuild)
                    }
                    (res, _) => s.after_user_save(&doc, res),
                }
            });
        }));
        let key = path.clone();
        toast.connect_dismissed(weak_cb!(self, |s, t| {
            let mut m = s.inner.overwrite_offers.borrow_mut();
            if m.get(&key).is_some_and(|o| &o.toast == t) {
                m.remove(&key);
            }
        }));
        self.inner.overwrite_offers.borrow_mut().insert(
            path,
            OverwriteOffer {
                toast: toast.clone(),
                doc: Rc::downgrade(doc),
                rebuild: rb,
            },
        );
        self.toasts.add_toast(toast);
    }

    // ----- settings & Vim -----

    pub fn set_config(self: &Rc<Self>, config: Rc<Config>) {
        let old = self.config.get();
        if *old == *config {
            return;
        }
        self.config.set(config.clone());
        let ((was, now), eds) = ((&old.editor, &config.editor), self.editors());
        run_all! {
            if old.keys != config.keys { crate::app::reapply_accels(&self.app, &old.keys, &config.keys); }
            if was.font != now.font && let Some(d) = gtk::gdk::Display::default() { editor::install_css(&d, now); }
            if (&was.scheme_light, &was.scheme_dark) != (&now.scheme_light, &now.scheme_dark) { let sc = editor::style_scheme(now, adw::StyleManager::default().is_dark()); eds.iter().for_each(|e| e.set_style_scheme(sc.as_ref())); }
            if was.wrap != now.wrap { let m = if now.wrap { gtk::WrapMode::WordChar } else { gtk::WrapMode::None }; eds.iter().for_each(|e| e.view().set_wrap_mode(m)); }
            if (was.line_spacing, was.show_right_margin, was.right_margin_position) != (now.line_spacing, now.show_right_margin, now.right_margin_position) { eds.iter().for_each(|e| e.view().apply_editor_layout(now.line_spacing, now.show_right_margin, now.right_margin_position)); }
            if was.math_envs != now.math_envs { self.workspace.set_scan_config(settings::scan_config(now)); }
            if old.pdf.thumbnails != config.pdf.thumbnails { self.pdf_sidebar.split.set_show_sidebar(config.pdf.thumbnails); }
            if old.build.on_save != config.build.on_save && let Some(b) = self.build.get() { b.set_auto_build(config.build.on_save); }
            if old.spell != config.spell { self.refresh_spell_status(); }
            if old.session.restore && !config.session.restore { self.cancel_session_save(); }
            self.notify_config_changed(ConfigFile::Config);
        }
    }

    fn enable_vim_on(self: &Rc<Self>, ed: &Rc<Editor>) {
        let Some(im) = ed.enable_vim() else { return };
        run_all! {
            for p in ["command-bar-text", "command-text"] { im.connect_notify_local(Some(p), ed_cb!(self, ed, |s, e, _i, _p| if s.is_active(&e) { s.refresh_vim_status(); })); }
            im.connect_write(ed_cb!(self, ed, |s, e, _i, _v, p| s.vim_write(&e, p, false)));
            im.connect_edit(ed_cb!(self, ed, |s, e, _i, _v, p| s.vim_edit(&e, p)));
            let (st, ew) = (Rc::downgrade(self), Rc::downgrade(ed));
            im.connect_execute_command(move |_, cmd| st.upgrade().zip(ew.upgrade()).is_some_and(|(s, e)| s.vim_execute(&e, cmd)));
        }
    }

    fn vim_write(self: &Rc<Self>, ed: &Rc<Editor>, path: Option<&str>, ow: bool) {
        if let Some(why) = path.and_then(vim::unsupported_file_name) {
            self.toast(why);
            return;
        }
        let doc = ed.document();
        let Some(t) = self.other_file(doc, path) else {
            self.user_save(doc, ow);
            return;
        };
        let (s, d) = (self.clone(), doc.clone());
        self.spawn_toast(async move { file_commands::write_copy(&s, &d, &t, ow).await });
    }

    fn vim_edit(self: &Rc<Self>, ed: &Rc<Editor>, path: Option<&str>) {
        let Some(path) = path.filter(|p| !p.is_empty()) else {
            if ed.document().is_dirty() {
                self.toast("No write since last change (add ! to discard the changes)");
            } else {
                self.revert(ed.document());
            }
            return;
        };
        let (s, p) = (self.clone(), self.workspace.root().path().join(path));
        self.spawn_toast(async move { s.open_user_file(&p).await.map(|_| ()) });
    }

    fn vim_execute(self: &Rc<Self>, ed: &Rc<Editor>, command: &str) -> bool {
        if review_ui::ex_command(self, ed, command)
            || keys::ex_command(self, ed, command)
            || vim::substitute::execute(ed, command)
        {
            return true;
        }
        let Some(cmd) = parse_file_command(command) else {
            return false;
        };
        use FileCommand::*;
        match cmd {
            Write {
                quit: false,
                force: false,
                ..
            }
            | Edit { force: false, .. } => return false,
            Write {
                path,
                quit: false,
                force: true,
            } => self.vim_write(ed, path.as_deref(), true),
            Write {
                path,
                quit: true,
                force,
            } => self.vim_write_quit(ed, path.as_deref(), force),
            SaveAs { path: None, .. } => self.toast("Argument required: :saveas needs a file name"),
            SaveAs {
                path: Some(p),
                force,
            } => match vim::unsupported_file_name(&p) {
                Some(why) => self.toast(why),
                None => {
                    let (s, e, p) = (
                        self.clone(),
                        ed.clone(),
                        self.workspace.root().path().join(p),
                    );
                    self.spawn_toast(
                        async move { file_commands::save_as(&s, &e, &p, force).await },
                    );
                }
            },
            Edit {
                path: None,
                force: true,
            } => self.revert(ed.document()),
            Edit {
                path: Some(p),
                force: true,
            } => self.vim_edit(ed, Some(&p)),
            WriteAll { quit } => self.save_all_then(move |s| {
                if quit {
                    s.window.close();
                }
            }),
            Quit { force } => {
                glib::idle_add_local_once(ed_cb!(self, ed, |s, e| s.close_editor(&e, force)));
            }
            QuitAll { force } => {
                glib::idle_add_local_once(weak_cb!(self, |s| {
                    if force {
                        s.workspace
                            .dirty_documents()
                            .iter()
                            .for_each(|d| crate::recovery::discard(&s, d));
                        s.inner.close_confirmed.set(true);
                    }
                    s.window.close();
                }));
            }
        }
        true
    }

    fn vim_write_quit(self: &Rc<Self>, ed: &Rc<Editor>, path: Option<&str>, force: bool) {
        if let Some(why) = path.and_then(vim::unsupported_file_name) {
            self.toast(why);
            return;
        }
        let copy = self.other_file(ed.document(), path);
        let (discard, s, doc, ew) = (
            copy.is_some() && force,
            self.clone(),
            ed.document().clone(),
            Rc::downgrade(ed),
        );
        glib::spawn_future_local(async move {
            let ok = match copy {
                Some(t) => file_commands::write_copy(&s, &doc, &t, force)
                    .await
                    .inspect_err(|e| s.toast(e))
                    .is_ok(),
                None => {
                    let r = if force {
                        doc.save_overwriting().await
                    } else {
                        doc.save().await
                    };
                    let ok = r.is_ok();
                    s.after_user_save(&doc, r);
                    ok
                }
            };
            if ok && let Some(e) = ew.upgrade() {
                s.close_editor(&e, discard);
            }
        });
    }

    pub fn close_editor(self: &Rc<Self>, ed: &Editor, discard: bool) {
        let Some(page) = self.page_of(ed) else { return };
        if discard && ed.document().review.borrow().is_some() && ed.document().is_dirty() {
            let Some(ed) = self.editor_for_widget(ed.widget().upcast_ref()) else {
                return;
            };
            let s = self.clone();
            glib::spawn_future_local(async move {
                s.discard_changes(ed.document()).await;
                ed.buffer().set_modified(false);
                if let Some(p) = s.page_of(&ed) {
                    s.tab_view.close_page(&p);
                }
            });
            return;
        }
        if discard {
            ed.buffer().set_modified(false);
        }
        self.tab_view.close_page(&page);
    }

    async fn discard_changes(&self, doc: &DocRef) {
        if doc.review.borrow().is_none() || !doc.is_dirty() {
            return;
        }
        match doc.reload().await {
            Ok(()) => {
                review_ui::recompute(doc);
            }
            Err(e) => {
                self.toast(&format!(
                    "{e}. The review of “{}” was dropped.",
                    doc.display_name()
                ));
                review_ui::drop_review(doc);
            }
        }
    }

    // ----- status -----

    pub fn refresh_status(&self) {
        let Some(ed) = self.active_editor() else {
            run_all! {
                self.set_action_enabled("save", false); self.header.save_button.remove_css_class("accent");
                set! { &self.header.title; set_title("Lemma"), set_subtitle(&self.root_display()) };
                self.window.set_title(Some("Lemma"));
                self.status.file.set_text(""); self.status.position.set_text("");
                self.inner.status_cache.pos.set(None); self.inner.status_cache.sel.set((0, 0));
                self.inner.status_cache.ctx_idle.cancel();
                self.status.selection.set_visible(false); self.status.spell_language.set_visible(false);
                self.apply_latex_context(None); self.refresh_vim_status();
            }
            return;
        };
        let (doc, is_dirty) = (ed.document(), ed.document().is_dirty());
        let (dirty, name) = (if is_dirty { " •" } else { "" }, doc.display_name());
        run_all! {
            self.set_action_enabled("save", true);
            if is_dirty { self.header.save_button.add_css_class("accent"); } else { self.header.save_button.remove_css_class("accent"); }
            self.status.file.set_text(&format!("{}{dirty}", self.relative_path(doc.path())));
            set! { &self.header.title; set_title(&format!("{name}{dirty}")), set_subtitle(&self.root_display()) };
            self.window.set_title(Some(&format!("{name} – Lemma")));
            self.refresh_position(&ed); self.apply_latex_context(latex_context_info(&ed));
            self.refresh_spell_status(); self.refresh_vim_status();
        }
    }

    fn refresh_position(&self, ed: &Editor) {
        let sc = &self.inner.status_cache;
        let pos = ed.cursor_position();
        if sc.pos.get() != Some(pos) {
            sc.pos.set(Some(pos));
            self.status
                .position
                .set_text(&format!("Ln {}, Col {}", pos.0, pos.1));
        }
        let sel = ed.buffer().selection_bounds().map_or((0, 0), |(s, e)| {
            let chars = (e.offset() - s.offset()).unsigned_abs();
            let lines = (e.line() - i32::from(e.starts_line() && e.line() > s.line()) - s.line()
                + 1)
            .max(1);
            if lines > 1 || chars > 0 {
                (lines, chars)
            } else {
                (0, 0)
            }
        });
        if sc.sel.get() != sel {
            sc.sel.set(sel);
            match sel {
                (l, c) if l > 1 => {
                    set! { &self.status.selection; set_text(&format!("{l} lines")), set_tooltip_text(Some(&format!("{l} lines, {c} characters selected"))), set_visible(true) };
                }
                (_, c) if c > 0 => {
                    set! { &self.status.selection; set_text(&format!("{c} sel")), set_tooltip_text(Some(&format!("{c} characters selected"))), set_visible(true) };
                }
                _ => self.status.selection.set_visible(false),
            }
        }
    }

    fn apply_latex_context(&self, next: Option<(String, bool)>) {
        let mut cached = self.inner.status_cache.latex_ctx.borrow_mut();
        if *cached == next {
            return;
        }
        let lbl = &self.status.latex_context;
        match &next {
            Some((ctx, has_env)) => {
                if cached.as_ref().map(|c| c.0.as_str()) != Some(ctx.as_str()) {
                    lbl.set_text(ctx);
                }
                if cached.as_ref().map(|c| c.1) != Some(*has_env) {
                    if *has_env {
                        set! { lbl; add_css_class("lemma-status-clickable"), set_cursor_from_name(Some("pointer")), set_tooltip_text(Some("Click to change environment (Ctrl+Shift+E)")) };
                    } else {
                        set! { lbl; remove_css_class("lemma-status-clickable"), set_cursor_from_name(None), set_tooltip_text(None) };
                    }
                }
                if cached.is_none() {
                    lbl.set_visible(true);
                }
            }
            None => lbl.set_visible(false),
        }
        *cached = next;
    }

    fn refresh_spell_status(&self) {
        if self.active_editor().is_none() {
            self.status.spell_language.set_visible(false);
            return;
        }
        let (text, tip) = if self.spell_enabled() {
            let s = match self.config.spell.language.as_str() {
                "" => "Default",
                l => l,
            };
            (s, format!("Spell Checking ({s}) — Click to change"))
        } else {
            (
                "Spell Off",
                "Spell Checking Off — Click to configure".into(),
            )
        };
        set! { &self.status.spell_language; set_text(text), set_tooltip_text(Some(&tip)), set_visible(true) };
    }

    fn show_spell_language_popover(self: &Rc<Self>) {
        let (enabled, current) = (self.spell_enabled(), self.config.spell.language.clone());
        let model = libspelling::Provider::default().list_languages();
        let mut langs: Vec<_> = (0..model.n_items())
            .filter_map(|i| model.item(i).and_downcast::<libspelling::Language>())
            .filter_map(|l| {
                let c = l.code()?.to_string();
                Some((l.name().map_or_else(|| c.clone(), |n| n.to_string()), c))
            })
            .collect();
        langs.sort();
        langs.dedup_by(|a, b| a.1 == b.1);

        let popover =
            set! { gtk::Popover::new(); set_has_arrow(true), set_position(gtk::PositionType::Top) };
        let box_v = set! { gtk::Box::new(gtk::Orientation::Vertical, 6); set_margin_top(6), set_margin_bottom(6), set_margin_start(6), set_margin_end(6), set_width_request(220) };
        let sw = set! { gtk::Switch::new(); set_active(enabled), set_valign(gtk::Align::Center) };
        sw.update_property(&[gtk::accessible::Property::Label("Check Spelling")]);
        let (ws, wp) = (Rc::downgrade(self), popover.downgrade());
        sw.connect_state_set(move |_, on| {
            if let Some(s) = ws.upgrade() {
                if s.window.lookup_action(spell::TOGGLE_ACTION).is_some() {
                    if s.spell_enabled() != on {
                        let _ = WidgetExt::activate_action(
                            &s.window,
                            &format!("win.{}", spell::TOGGLE_ACTION),
                            None,
                        );
                    }
                } else {
                    s.update_spell_config(None, on);
                }
                s.refresh_spell_status();
            }
            if let Some(p) = wp.upgrade() {
                p.popdown();
            }
            glib::Propagation::Proceed
        });
        let hdr = set! { gtk::Box::new(gtk::Orientation::Horizontal, 12); set_margin_start(6), set_margin_end(6), append(&set! { gtk::Label::new(Some("Check Spelling")); set_xalign(0.0), set_hexpand(true) }), append(&sw) };
        set! { &box_v; append(&hdr), append(&gtk::Separator::new(gtk::Orientation::Horizontal)) };
        if langs.is_empty() {
            box_v.append(&set! { gtk::Label::new(Some("No dictionaries installed")); add_css_class("dim-label"), add_css_class("caption"), set_margin_top(6), set_margin_bottom(6) });
        } else {
            let list = set! { gtk::ListBox::new(); set_selection_mode(gtk::SelectionMode::None), add_css_class("navigation-sidebar") };
            for (name, code) in langs {
                let rb = set! { gtk::Box::new(gtk::Orientation::Horizontal, 8); set_margin_top(4), set_margin_bottom(4), set_margin_start(6), set_margin_end(6), append(&set! { gtk::Label::new(Some(&name)); set_xalign(0.0), set_hexpand(true), set_ellipsize(pango::EllipsizeMode::End) }), append(&set! { gtk::Label::new(Some(&code)); add_css_class("caption"), add_css_class("dim-label") }) };
                if code == current {
                    rb.append(&gtk::Image::from_icon_name("object-select-symbolic"));
                }
                let row =
                    set! { gtk::ListBoxRow::new(); set_activatable(true), set_child(Some(&rb)) };
                let (wp, chosen) = (popover.downgrade(), code);
                let click = set! { gtk::GestureClick::new(); set_button(gtk::gdk::BUTTON_PRIMARY) };
                click.connect_released(weak_cb!(self, |s, _g, n, _x, _y| if n == 1 {
                    s.update_spell_config(Some(&chosen), true);
                    s.refresh_spell_status();
                    if let Some(p) = wp.upgrade() {
                        p.popdown();
                    }
                }));
                row.add_controller(click);
                list.append(&row);
            }
            box_v.append(&set! { gtk::ScrolledWindow::new(); set_hscrollbar_policy(gtk::PolicyType::Never), set_propagate_natural_height(true), set_max_content_height(240), set_child(Some(&list)) });
        }
        set! { &popover; set_child(Some(&box_v)), set_parent(&self.status.spell_language) };
        popover.connect_closed(|p| p.unparent());
        popover.popup();
    }

    fn update_spell_config(self: &Rc<Self>, language: Option<&str>, enabled: bool) {
        use lemma_config::{ConfigValue, set_value};
        let saved = self.edit_config_file(|text| {
            let t = match language {
                Some(c) => set_value(text, "spell", "language", ConfigValue::Str(c))?,
                None => text.into(),
            };
            set_value(&t, "spell", "enabled", ConfigValue::Bool(enabled))
        });
        if saved.is_err() {
            let mut cfg = (*self.config.get()).clone();
            if let Some(c) = language {
                cfg.spell.language = c.into();
            }
            cfg.spell.enabled = enabled;
            self.set_config(Rc::new(cfg));
        }
    }

    pub fn set_focus_mode(&self, on: bool) {
        let (sb, pdf, ag) = if on {
            if self.inner.focus_saved_panes.get().is_some() {
                return;
            }
            self.inner.focus_saved_panes.set(Some((
                self.sidebar.split.shows_sidebar(),
                self.pdf_pane.is_visible(),
                self.agent.split.shows_sidebar(),
            )));
            (false, false, false)
        } else {
            let Some(p) = self.inner.focus_saved_panes.take() else {
                return;
            };
            p
        };
        run_all! {
            self.sidebar.split.set_show_sidebar(sb); self.pdf_pane.set_visible(pdf);
            self.agent.split.set_show_sidebar(ag); self.set_action_state("toggle-focus-mode", on);
            if let Some(ed) = self.active_editor() { ed.view().grab_focus(); }
        }
    }

    fn refresh_vim_status(&self) {
        let mode = &self.status.mode;
        set! { mode; remove_css_class("insert"), remove_css_class("visual") };
        match self.active_editor().and_then(|e| e.vim_status()) {
            Some(st) => {
                set! { mode; set_visible(true), set_text(st.mode.label()) };
                match st.mode {
                    VimMode::Insert | VimMode::Replace => mode.add_css_class("insert"),
                    VimMode::Visual | VimMode::VisualLine | VimMode::VisualBlock => {
                        mode.add_css_class("visual")
                    }
                    _ => {}
                }
                self.status.vim_command.set_text(&st.command);
            }
            None => {
                mode.set_visible(false);
                self.status.vim_command.set_text("");
            }
        }
    }

    // ----- actions & signals -----

    fn install_actions(self: &Rc<Self>) {
        macro_rules! simple {
            ($($n:literal => $f:expr),* $(,)?) => {
                $(add_action(&self.window, $n, weak_cb!(self, |s| { let f: fn(&Rc<WindowState>) = $f; f(&s); }));)*
            };
        }
        simple! {
            "save" => |s| s.save_active(), "save-all" => |s| s.save_all(),
            "new-file" => file_commands::new_file_dialog, "save-as" => file_commands::save_as_dialog,
            "close-tab" => |s| if let Some(p) = s.tab_view.selected_page() { s.tab_view.close_page(&p); },
            "close-other-tabs" => |s| s.close_other_tabs(), "reopen-closed-tab" => |s| s.reopen_closed_tab(),
            "next-tab" => |s| s.step_tab(true), "prev-tab" => |s| s.step_tab(false),
            "build" => |s| s.request_build(Reason::Manual), "command-palette" => palette::show,
            "quick-open" => quick_open::show, "project-search" => search_panel::show,
            "shortcuts" => shortcuts::show, "preferences" => prefs::show, "pdf-search" => pdf::search::show,
            "goto-definition" => |s| { goto::goto_definition(s); }, "goto-back" => |s| { goto::back(s); },
            "goto-forward" => |s| { goto::forward(s); }, "show-hover" => |s| { hover::show_at_cursor(s); },
            "find-references" => labels::find_references, "rename-label" => labels::rename_label,
            "jump-pair" => pairs::jump, "history" => history_ui::show, "word-count" => wordcount::show,
            "find" => find_bar::show, "find-replace" => find_bar::show_replace,
            "find-next" => |s| find_bar::step(s, true), "find-prev" => |s| find_bar::step(s, false),
            "goto-line" => quick_open::show_goto_line,
        }
        let stateful = |n, init: bool, f: fn(&Rc<WindowState>, &gio::SimpleAction)| {
            let a = gio::SimpleAction::new_stateful(n, None, &init.into());
            a.connect_activate(weak_cb!(self, |s, act, _p| f(&s, act)));
            self.window.add_action(&a);
        };
        run_all! {
            stateful("toggle-vim", self.vim_enabled(), |s, _| s.set_vim_enabled(!s.vim_enabled()));
            stateful("toggle-focus-mode", false, |s, _| s.set_focus_mode(s.inner.focus_saved_panes.get().is_none()));
            stateful("pdf-detach", false, |s, a| { let w = !a.state().and_then(|v| v.get::<bool>()).unwrap_or(false); a.set_state(&pdf::detach::set_detached(s, w).into()); });
            self.window.add_action(&gio::PropertyAction::new("toggle-sidebar", &self.sidebar.split, "show-sidebar"));
            self.window.add_action(&gio::PropertyAction::new("toggle-pdf", &self.pdf_pane, "visible"));
            self.window.add_action(&gio::PropertyAction::new("toggle-agent", &self.agent.split, "show-sidebar"));
            self.window.add_action(&gio::PropertyAction::new("toggle-pdf-sidebar", &self.pdf_sidebar.split, "show-sidebar"));
            crate::app::describe_action("win.toggle-focus-mode", "Focus Mode", crate::app::ShortcutGroup::General, None);
            crate::app::set_default_accels(self, &[("win.toggle-focus-mode", &["<Control><Alt>f"])]);
            self.set_action_enabled(PDF_SEARCH_ACTION, false); self.refresh_editor_actions();
            self.window.connect_focus_widget_notify(weak_cb!(self, |s, w| s.focus_moved(gtk::prelude::GtkWindowExt::focus(w).as_ref())));
        }
    }

    fn install_tab_context_menu(self: &Rc<Self>) {
        let target: Rc<RefCell<Option<glib::WeakRef<adw::TabPage>>>> = Rc::default();
        let group = gio::SimpleActionGroup::new();
        macro_rules! tab_acts {
            ($($n:literal => $f:expr),* $(,)?) => {
                [$( { let t = target.clone(); add_action(&group, $n, weak_cb!(self, |s| { let p = t.borrow().as_ref().and_then(|w| w.upgrade()); if let Some(p) = p { let f: fn(&Rc<WindowState>, &adw::TabPage) = $f; f(&s, &p); } })) } ),*]
            };
        }
        let acts = tab_acts! {
            "save" => |s, p| if let Some(e) = s.editor_for_widget(&p.child()) { s.save_document(e.document()); },
            "reopen-closed" => |s, _| s.reopen_closed_tab(),
            "toggle-pin" => |s, p| s.tab_view.set_page_pinned(p, !p.is_pinned()),
            "close" => |s, p| if !p.is_pinned() { s.tab_view.close_page(p); },
            "close-others" => |s, p| s.close_pages(|q| q != p && !q.is_pinned()),
            "close-right" => |s, p| { let pos = s.tab_view.page_position(p); s.close_pages(|q| s.tab_view.page_position(q) > pos && !q.is_pinned()); },
            "copy-relative-path" => |s, p| if let Some(e) = s.editor_for_widget(&p.child()) { let r = s.relative_path(e.document().path()); s.window.clipboard().set_text(&r); s.toast(&format!("Copied “{r}”")); },
        };
        self.window.insert_action_group("tab", Some(&group));
        let menu = gio::Menu::new();
        let sec = |items: &[(&str, &str)]| {
            let m = gio::Menu::new();
            items.iter().for_each(|&(l, a)| m.append(Some(l), Some(a)));
            menu.append_section(None, &m);
            m
        };
        sec(&[("_Save", "tab.save")]);
        let pin_sec = sec(&[("_Pin Tab", "tab.toggle-pin")]);
        sec(&[("Copy Relative _Path", "tab.copy-relative-path")]);
        sec(&[
            ("_Close Tab", "tab.close"),
            ("Close _Other Tabs", "tab.close-others"),
            ("Close Tabs to the _Right", "tab.close-right"),
            ("Reopen _Closed Tab", "tab.reopen-closed"),
        ]);
        self.tab_view.set_menu_model(Some(&menu));
        self.tab_view.connect_setup_menu(weak_cb!(self, |s, v, page| {
            let Some(page) = page else { return };
            target.replace(Some(page.downgrade()));
            let (pinned, n, pos, has_ed) = (page.is_pinned(), v.n_pages(), v.page_position(page), s.editor_for_widget(&page.child()).is_some());
            set! { &pin_sec; remove_all(), append(Some(if pinned { "Un_pin Tab" } else { "_Pin Tab" }), Some("tab.toggle-pin")) };
            let flags = [
                has_ed, !s.inner.closed_tabs.borrow().is_empty(), true, !pinned,
                (0..n).map(|i| v.nth_page(i)).any(|p| &p != page && !p.is_pinned()),
                ((pos + 1)..n).map(|i| v.nth_page(i)).any(|p| !p.is_pinned()), has_ed,
            ];
            acts.iter().zip(flags).for_each(|(a, on)| a.set_enabled(on));
        }));
    }

    pub fn edit_config_file(
        self: &Rc<Self>,
        edit: impl FnOnce(&str) -> Result<String, String>,
    ) -> Result<(), String> {
        let path = self
            .config_file()
            .ok_or("There is no configuration file (no home directory)")?;
        let target = writable_config_target(&path)?;
        let old = match std::fs::read_to_string(&target) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("Could not read {}: {e}", path.display())),
        };
        let new = edit(&old)?;
        let cfg = lemma_config::parse(&new).map_err(|e| settings::error_message(&path, &e))?;
        if new != old {
            std::fs::create_dir_all(target.parent().unwrap_or(Path::new(".")))
                .and_then(|()| {
                    crate::fsutil::write_atomic_with_permissions(
                        &target,
                        new.as_bytes(),
                        std::fs::metadata(&target).ok().map(|m| m.permissions()),
                    )
                })
                .map_err(|e| format!("Could not write {}: {e}", target.display()))?;
        }
        self.set_config(Rc::new(cfg));
        Ok(())
    }

    fn connect_signals(self: &Rc<Self>) {
        run_all! {
            let w = Rc::downgrade(self);
            self.tab_overview.connect_local("create-tab", false, move |v| {
                if let Ok(ov) = v[0].get::<adw::TabOverview>() { ov.set_open(false); }
                if let Some(s) = w.upgrade() { let _ = WidgetExt::activate_action(&s.window, "win.new-file", None); }
                Some(None::<adw::TabPage>.to_value())
            });
            self.tab_view.connect_selected_page_notify(weak_cb!(self, |s, _v| { s.refresh_status(); s.session_changed(); if let Some(e) = s.active_editor() { e.view().grab_focus(); } }));
            self.tab_view.connect_n_pages_notify(weak_cb!(self, |s, v| { s.show_editor_page(); if v.n_pages() == 0 { crate::projects::refresh_recent_ui(&s); } }));
            self.tab_view.connect_page_attached(weak_cb!(self, |s, _v, _p, _i| s.session_changed()));
            self.tab_view.connect_page_detached(weak_cb!(self, |s, _v, p, _i| { s.page_detached(p); s.session_changed(); }));
            self.tab_view.connect_page_reordered(weak_cb!(self, |s, _v, _p, _i| s.session_changed()));
            for sp in [&self.sidebar.split, &self.agent.split, &self.pdf_sidebar.split] { sp.connect_show_sidebar_notify(weak_cb!(self, |s, _x| s.session_changed())); }
            self.sidebar.stack.connect_visible_child_name_notify(weak_cb!(self, |s, _x| s.session_changed()));
            self.paned.connect_position_notify(weak_cb!(self, |s, _x| s.session_changed()));
            self.pdf_pane.connect_visible_notify(weak_cb!(self, |s, _x| s.session_changed()));
            self.on_status_click(&self.status.latex_context, |s| if let Some(e) = s.active_editor() && pairs::enclosing_env(&e, e.cursor_offset()).is_some_and(|env| env.name != "document") { let _ = WidgetExt::activate_action(&s.window, "win.change-environment", None); });
            self.on_status_click(&self.status.spell_language, |s| if s.active_editor().is_some() { s.show_spell_language_popover(); });
            self.on_status_click(&self.status.position, |s| if s.active_editor().is_some() { quick_open::show_goto_line(s); });
            self.on_status_click(&self.status.build, |s| diagnostics_panel::reveal(s));
            self.window.connect_action_state_changed(Some(spell::TOGGLE_ACTION), weak_cb!(self, |s, _w, _n, _v| s.refresh_spell_status()));
            self.window.connect_is_active_notify(weak_cb!(self, |s, w| s.activity_changed(w.is_active())));
            let w = Rc::downgrade(self);
            self.tab_view.connect_close_page(move |v, p| w.upgrade().map_or(glib::Propagation::Proceed, |s| s.close_page(v, p)));
            let h = RefCell::new(Some(adw::StyleManager::default().connect_dark_notify(weak_cb!(self, |s, st| { let sc = editor::style_scheme(&s.config.editor, st.is_dark()); s.editors().iter().for_each(|e| e.set_style_scheme(sc.as_ref())); }))));
            let w = Rc::downgrade(self);
            self.window.connect_destroy(move |_| {
                if let Some(id) = h.take() { adw::StyleManager::default().disconnect(id); }
                if let Some(s) = w.upgrade() {
                    [s.inner.trim_timer.take(), s.inner.heap_trim.take()].into_iter().flatten().for_each(glib::SourceId::remove);
                    s.inner.session_debouncer.cancel(); s.inner.status_cache.ctx_idle.cancel();
                }
            });
            let w = Rc::downgrade(self);
            self.window.connect_close_request(move |_| w.upgrade().map_or(glib::Propagation::Proceed, |s| s.close_request()));
        }
    }

    fn close_page(self: &Rc<Self>, view: &adw::TabView, page: &adw::TabPage) -> glib::Propagation {
        let Some(ed) = self.editor_for_widget(&page.child()) else {
            return glib::Propagation::Proceed;
        };
        let doc = ed.document().clone();
        if self.scripted || !doc.is_dirty() {
            return glib::Propagation::Proceed;
        }
        let (s, view, page) = (self.clone(), view.clone(), page.clone());
        glib::spawn_future_local(async move {
            let (ok, again) = s.confirm_close(std::slice::from_ref(&doc), false).await;
            view.close_page_finish(&page, ok);
            if again {
                view.close_page(&page);
            }
        });
        glib::Propagation::Stop
    }

    pub fn close_without_asking(self: &Rc<Self>) {
        self.inner.close_confirmed.set(true);
        if self.close_under_dialogs() {
            return;
        }
        let (w, tries) = (Rc::downgrade(self), Cell::new(0u8));
        glib::timeout_add_local(Duration::from_millis(20), move || {
            let Some(s) = w.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if s.close_under_dialogs() {
                return glib::ControlFlow::Break;
            }
            tries.set(tries.get() + 1);
            if tries.get() < 50 {
                return glib::ControlFlow::Continue;
            }
            s.save_session_now();
            s.window.destroy();
            glib::ControlFlow::Break
        });
    }

    fn close_request(self: &Rc<Self>) -> glib::Propagation {
        if self.inner.focus_saved_panes.get().is_some() {
            self.set_focus_mode(false);
        }
        self.save_session_now();
        if self.scripted || self.inner.close_confirmed.get() {
            return glib::Propagation::Proceed;
        }
        let dirty = self.workspace.dirty_documents();
        if dirty.is_empty() {
            return glib::Propagation::Proceed;
        }
        let s = self.clone();
        glib::spawn_future_local(async move {
            let (close, again) = s.confirm_close(&dirty, true).await;
            if close {
                s.inner.close_confirmed.set(true);
            }
            if close || again {
                s.window.close();
            }
        });
        glib::Propagation::Stop
    }

    async fn confirm_close(self: &Rc<Self>, docs: &[DocRef], is_win: bool) -> (bool, bool) {
        let asking = Asking::begin(&self.inner.asking);
        let res = match self.ask_save(docs).await {
            SaveChoice::Cancel => (false, false),
            SaveChoice::Discard => {
                for doc in docs {
                    crate::recovery::discard(self, doc);
                    if !is_win {
                        self.discard_changes(doc).await;
                    }
                }
                (true, false)
            }
            SaveChoice::Save if is_win => {
                let v = Versions::of(&self.workspace.documents());
                match self.workspace.save_all_dirty().await {
                    Ok(()) => {
                        let a = v.edited_since(&self.workspace.dirty_documents());
                        (!a, a)
                    }
                    Err(f) => {
                        self.report_save_failures(f);
                        (false, false)
                    }
                }
            }
            SaveChoice::Save => {
                let (doc, v) = (&docs[0], Versions::of(docs));
                let r = doc.save().await;
                let saved = r.is_ok();
                self.report_user_save(doc, r);
                let again = saved && v.edited_since(docs);
                (saved && !again, again)
            }
        };
        drop(asking);
        crate::autosave::resume(self);
        res
    }

    async fn ask_save(&self, docs: &[DocRef]) -> SaveChoice {
        let body = match docs {
            [d] => format!(
                "“{}” has unsaved changes. Unsaved changes are lost if you discard them.",
                d.display_name()
            ),
            _ => format!(
                "{} documents have unsaved changes: {}.",
                docs.len(),
                docs.iter()
                    .map(|d| d.display_name())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        let d = set! { adw::AlertDialog::new(Some("Save Changes?"), Some(&body)); add_responses(&[("cancel", "_Cancel"), ("discard", "_Discard"), ("save", "_Save")]), set_response_appearance("discard", adw::ResponseAppearance::Destructive), set_response_appearance("save", adw::ResponseAppearance::Suggested), set_default_response(Some("save")), set_close_response("cancel") };
        match d.choose_future(Some(&self.window)).await.as_str() {
            "save" => SaveChoice::Save,
            "discard" => SaveChoice::Discard,
            _ => SaveChoice::Cancel,
        }
    }
}

fn toast_btn(title: &str, btn: &str, timeout: u32) -> adw::Toast {
    set! { adw::Toast::new(title); set_use_markup(false), set_button_label(Some(btn)), set_timeout(timeout) }
}

fn latex_context_info(ed: &Editor) -> Option<(String, bool)> {
    let doc = ed.document();
    let is_tex = doc
        .path()
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            e.eq_ignore_ascii_case("tex")
                || e.eq_ignore_ascii_case("ltx")
                || e.eq_ignore_ascii_case("latex")
        });
    if !is_tex || !doc.has_line_states() {
        return None;
    }
    let off = ed.cursor_offset();
    let ctx = match doc.context_at_byte(off) {
        lemma_syntax::Context::CommandName { start } => doc.context_at_byte(
            doc.line_index().line_start(doc.line_index().line_of(off)) + start as usize,
        ),
        other => other,
    };
    let math = match ctx {
        lemma_syntax::Context::Math { display: true, .. } => Some("Display Math"),
        lemma_syntax::Context::Math { display: false, .. } => Some("Math"),
        _ => None,
    };
    let env = pairs::enclosing_env(ed, off)
        .filter(|e| e.name != "document")
        .map(|e| e.name);
    Some(match (env, math) {
        (Some(e), Some(m)) => (format!("{e} · {m}"), true),
        (Some(e), None) => (e, true),
        (None, Some(m)) => (m.into(), false),
        (None, None) => ("Prose".into(), false),
    })
}

pub(crate) fn writable_config_target(path: &Path) -> Result<PathBuf, String> {
    let target = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => lemma_core::canonicalize(path).map_err(|e| {
            format!(
                "{} is a symbolic link that cannot be followed: {e}",
                path.display()
            )
        })?,
        _ => path.to_path_buf(),
    };
    let can_create = cfg!(windows)
        || target
            .ancestors()
            .skip(1)
            .find(|d| d.is_dir())
            .is_some_and(can_write);
    match std::fs::metadata(&target) {
        Ok(m) if !m.is_file() => Err(format!(
            "The configuration is read from {}, which is not a file; nothing was written",
            path.display()
        )),
        Ok(_) if !can_write(&target) => Err(format!(
            "The configuration file {} is read-only; nothing was written",
            target.display()
        )),
        _ if !can_create => Err(format!(
            "The configuration file {} is in a folder that cannot be written; nothing was written",
            target.display()
        )),
        _ => Ok(target),
    }
}

fn can_write(path: &Path) -> bool {
    gio::File::for_path(path)
        .query_info(
            gio::FILE_ATTRIBUTE_ACCESS_CAN_WRITE,
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .is_ok_and(|i| i.boolean(gio::FILE_ATTRIBUTE_ACCESS_CAN_WRITE))
}

pub fn size_overridden() -> bool {
    layout::size_from_env().is_some()
}

fn offscreen() -> bool {
    gtk::gdk::Display::default().is_some_and(|d| d.type_().name() == "GdkBroadwayDisplay")
}

pub fn disambiguated_tab_names(paths: &[&Path]) -> Vec<String> {
    if paths.is_empty() {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::with_capacity(paths.len());
    if paths
        .iter()
        .all(|p| p.file_name().is_some_and(|n| seen.insert(n)))
    {
        return paths
            .iter()
            .map(|p| crate::fsutil::display_name(p))
            .collect();
    }
    let comps: Vec<Vec<String>> = paths
        .iter()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect()
        })
        .collect();
    let label = |i: usize, d: usize| {
        let c = &comps[i];
        if c.is_empty() {
            paths[i].display().to_string()
        } else {
            c[c.len() - d.min(c.len())..].join("/")
        }
    };
    let mut depths = vec![1usize; paths.len()];
    for _ in 0..4 {
        let mut counts: HashMap<String, Vec<usize>> = HashMap::new();
        depths
            .iter()
            .enumerate()
            .for_each(|(i, &d)| counts.entry(label(i, d)).or_default().push(i));
        let mut changed = false;
        for g in counts.into_values().filter(|g| g.len() > 1) {
            for i in g {
                if depths[i] < comps[i].len() {
                    depths[i] += 1;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    (0..paths.len()).map(|i| label(i, depths[i])).collect()
}

#[cfg(test)]
mod tab_name_tests {
    use super::*;

    #[test]
    fn disambiguates_duplicate_basenames() {
        for (ps, want) in [
            (
                &["/proj/main.tex", "/proj/ch1/intro.tex"][..],
                &["main.tex", "intro.tex"][..],
            ),
            (
                &["/proj/ch1/sec.tex", "/proj/ch2/sec.tex", "/proj/main.tex"],
                &["ch1/sec.tex", "ch2/sec.tex", "main.tex"],
            ),
            (
                &["/proj/part1/sub/notes.tex", "/proj/part2/sub/notes.tex"],
                &["part1/sub/notes.tex", "part2/sub/notes.tex"],
            ),
        ] {
            let paths: Vec<&Path> = ps.iter().map(Path::new).collect();
            assert_eq!(disambiguated_tab_names(&paths), want);
        }
    }
}
