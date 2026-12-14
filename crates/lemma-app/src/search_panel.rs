//! Project search and replace sidebar page (`window::PAGE_SEARCH`), backed by `lemma-search`.

use crate::document::DocRef;
use crate::editor::goto::{self, GotoTarget};
use crate::review_ui;
use crate::ui::{Debouncer, add_action, icon_button, install_css_once};
use crate::weak_cb;
use crate::window::{PAGE_SEARCH, WindowState};
use crate::workspace::normalize;
use adw::prelude::*;
use lemma_core::{Origin, TextEdit};
use lemma_search::{
    Event, FileMatches, Limits, LineMatch, Matcher, Query, QueryError, Scope, Searcher, Summary,
    Template,
};
use lemma_syntax::{IncludeKind, ProjectIndex};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::future::Future;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}
macro_rules! structs {
    ($($(#[$m:meta])* $v:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $v struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($(#[$m:meta])* $v:vis fn $name:ident($($arg:tt)*) $(-> $ret:ty)? { $($body:tt)* })*) => {
        $($(#[$m])* $v fn $name($($arg)*) $(-> $ret)? { $($body)* })*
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

pub const LIVE_CACHE_LIFETIME: Duration = Duration::from_secs(30);
const CONTEXT_CHARS: usize = 12;
const FILL_ROWS: u32 = 210;
const FILL_BUDGET: Duration = Duration::from_micros(2000);
const FILL_MAX_ROWS: usize = 64;

const CSS: &str = ".lemma-search-controls{padding:8px 8px 6px 8px;}\
.lemma-search-replace{margin-top:6px;}.lemma-search-status{margin:2px 6px 4px 12px;}\
listview.lemma-search-results>row{padding:2px 8px;}.lemma-search-file{margin-top:4px;}\
.lemma-search-current{box-shadow:inset 2px 0 var(--accent-color);}\
.lemma-search-file-name{font-weight:700;}";

thread_local! {
    static LIVE_CACHE_TIME: Cell<Duration> = const { Cell::new(LIVE_CACHE_LIFETIME) };
    static PANELS: RefCell<Vec<Rc<Panel>>> = const { RefCell::new(Vec::new()) };
}

type LiveTexts = (Vec<(PathBuf, Arc<str>)>, HashMap<PathBuf, u64>);

structs! {
    #[derive(Debug)]
    pub struct FileEntry { pub path: PathBuf, pub name: String, pub dir: String, pub lines: Vec<LineMatch>, pub matches: usize, pub complete: bool, pub dirty: bool, pub version: Option<u64>, collapsed: Cell<bool>, shown: Cell<usize> }
    #[derive(Clone, Debug)]
    pub struct Row { pub file: Rc<FileEntry>, pub line: Option<usize> }
    #[derive(Default)]
    struct Rows { files: Vec<Rc<FileEntry>>, starts: Vec<u32>, total: u32 }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Colors { pub matched: (&'static str, &'static str), pub removed: (&'static str, &'static str), pub added: (&'static str, &'static str) }
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ReplaceOutcome { pub turn: u32, pub files: usize, pub matches: usize, pub failed: Vec<(PathBuf, String)> }
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct FrameStats { pub max: Duration, pub ingest: Duration, pub bind: Duration, pub batches: usize, pub binds: usize, pub step_binds: usize }
    struct Current { query: Query, matcher: Matcher, started: bool, done: Option<Summary>, files: usize, matches: usize, versions: HashMap<PathBuf, u64>, root_dir: PathBuf }
    #[derive(Default)]
    struct PanelState { generation: Cell<u64>, current: RefCell<Option<Current>>, stale_rows: Cell<bool>, pending: RefCell<VecDeque<Rc<FileEntry>>>, feed_idle: RefCell<Option<glib::SourceId>>, feed_tick: RefCell<Option<gtk::TickCallbackId>>, fill_rows: Cell<usize>, template: RefCell<Option<Template>>, active: RefCell<Option<(Rc<FileEntry>, usize)>>, bound: RefCell<Vec<glib::WeakRef<gtk::ListItem>>>, live_cache: RefCell<HashMap<PathBuf, (u64, Arc<str>)>>, live_cache_timer: Debouncer, replacing: Cell<bool>, quiet_toggle: Cell<bool>, ingesting: Cell<bool>, frame_work: Cell<Duration>, stats: Cell<FrameStats> }
    pub struct Panel { state: Weak<WindowState>, root: gtk::Box, query: gtk::SearchEntry, case: gtk::ToggleButton, word: gtk::ToggleButton, regex: gtk::ToggleButton, replace_toggle: gtk::ToggleButton, replace_revealer: gtk::Revealer, replace: gtk::Entry, replace_button: gtk::Button, status_bar: gtk::Box, status: gtk::Label, collapse_all: gtk::Button, results: gtk::Box, covers: gtk::Stack, none_page: adw::StatusPage, error_page: adw::StatusPage, list: gtk::ListView, model: ResultsModel, searcher: Searcher, s: PanelState }
}

// ───────────── Shared search-UI helpers (reused by find_bar.rs) & formatting ─────────────

one_liners! {
    pub fn set_live_cache_lifetime(lifetime: Duration) { LIVE_CACHE_TIME.with(|t| t.set(lifetime)); }
    fn set_class(w: &impl WidgetExt, c: &str, on: bool) { if on { w.add_css_class(c); } else { w.remove_css_class(c); } }
    pub(crate) fn hbox(spacing: i32, cls: Option<&str>, kids: &[&gtk::Widget]) -> gtk::Box {
        let b = gtk::Box::new(gtk::Orientation::Horizontal, spacing);
        if let Some(c) = cls { let _ = set! { &b; add_css_class(c), set_valign(gtk::Align::Center) }; }
        for k in kids { b.append(*k); }
        b
    }
    pub(crate) fn option_toggles() -> (gtk::ToggleButton, gtk::ToggleButton, gtk::ToggleButton, gtk::Box) {
        let mk = |m, tip, a11y| { let l = set! { gtk::Label::new(None); set_markup(m), add_css_class("caption-heading") }; set! { gtk::ToggleButton::new(); set_child(Some(&l)), set_tooltip_text(Some(tip)), set_valign(gtk::Align::Center), update_property(&[gtk::accessible::Property::Label(a11y)]) } };
        let (c, w, r) = (mk("Aa", "Match Case (Alt+C)", "Match Case"), mk("<u>ab</u>", "Match Whole Word (Alt+W)", "Match Whole Word"), mk(".*", "Use Regular Expression (Alt+R)", "Use Regular Expression"));
        let g = hbox(0, Some("linked"), &[c.upcast_ref(), w.upcast_ref(), r.upcast_ref()]);
        (c, w, r, g)
    }
    pub(crate) fn replace_toggle_button() -> gtk::ToggleButton {
        set! { gtk::ToggleButton::new(); set_icon_name("edit-find-replace-symbolic"), set_tooltip_text(Some("Replace (Ctrl+H)")), add_css_class("flat"), set_valign(gtk::Align::Center), update_property(&[gtk::accessible::Property::Label("Replace")]) }
    }
    pub(crate) fn add_toggle_shortcuts(ctl: &gtk::ShortcutController, pairs: &[(&str, &gtk::ToggleButton)]) {
        for &(trig, toggle) in pairs {
            let t = toggle.downgrade();
            ctl.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(trig), Some(gtk::CallbackAction::new(move |_, _| { if let Some(t) = t.upgrade() { t.set_active(!t.is_active()); } glib::Propagation::Stop }))));
        }
    }
    fn push_escaped(out: &mut String, s: &str) { for c in s.chars() { match c { '\t' => out.push(' '), '&' => out.push_str("&amp;"), '<' => out.push_str("&lt;"), '>' => out.push_str("&gt;"), _ => out.push(c) } } }
    fn push_span(out: &mut String, (color, alpha): (&str, &str), extra: &str, s: &str) { let _ = write!(out, r#"<span background="{color}" bgalpha="{alpha}"{extra}>"#); push_escaped(out, s); out.push_str("</span>"); }
    pub(crate) fn digits(n: usize) -> String {
        let s = n.to_string();
        let mut out = String::with_capacity(s.len() + s.len() / 3);
        for (i, c) in s.chars().enumerate() { if i > 0 && (s.len() - i).is_multiple_of(3) { out.push('\u{202f}'); } out.push(c); }
        out
    }
    pub(crate) fn count(n: usize, one: &str, many: &str) -> String { format!("{} {}", digits(n), if n == 1 { one } else { many }) }
    fn quoted(s: &str) -> String { let mut ch = s.chars(); let short: String = ch.by_ref().take(24).collect(); format!("“{short}{}”", if ch.next().is_some() { "…" } else { "" }) }
    pub fn replace_name(pattern: &str, replacement: &str) -> String { if replacement.is_empty() { format!("Delete {}", quoted(pattern)) } else { format!("Replace {} → {}", quoted(pattern), quoted(replacement)) } }
    pub fn panel(state: &WindowState) -> Option<Rc<Panel>> { PANELS.with_borrow_mut(|ps| { ps.retain(|p| p.state.strong_count() > 0); ps.iter().find(|p| std::ptr::eq(p.state.as_ptr(), state)).cloned() }) }
    pub fn ensure(state: &Rc<WindowState>) -> Rc<Panel> {
        if let Some(p) = panel(state) { return p; }
        install_css_once("search", CSS);
        let p = Panel::new(state);
        state.sidebar.search.set_child(Some(&p.root));
        PANELS.with_borrow_mut(|ps| ps.push(p.clone()));
        p
    }
    pub fn install(state: &Rc<WindowState>) {
        for (name, label, fwd) in [("search-next", "Next Search Result", true), ("search-prev", "Previous Search Result", false)] {
            add_action(&state.window, name, weak_cb!(state, |s| step_result(&s, fwd)));
            crate::app::describe_action(&format!("win.{name}"), label, crate::app::ShortcutGroup::Navigation, None);
        }
        if state.sidebar.stack.visible_child_name().as_deref() == Some(PAGE_SEARCH) { ensure(state); return; }
        state.sidebar.stack.connect_visible_child_name_notify(weak_cb!(state, |s, st| if st.visible_child_name().as_deref() == Some(PAGE_SEARCH) { ensure(&s); }));
    }
    pub fn step_result(state: &Rc<WindowState>, forward: bool) { match panel(state) { Some(p) => p.step_result(forward), None => state.toast("No search results") } }
    pub fn show(state: &Rc<WindowState>) {
        let p = ensure(state);
        state.sidebar.show_page(PAGE_SEARCH);
        if let Some(sel) = selection_text(state) {
            let q = if p.regex.is_active() { glib::Regex::escape_string(&sel).to_string() } else { sel };
            if q != p.query.text().as_str() { p.query.set_text(&q); }
        }
        let _ = set! { &p.query; grab_focus(), select_region(0, -1) };
    }
    pub(crate) fn selection_text(state: &WindowState) -> Option<String> {
        let ed = state.active_editor()?;
        let (s, e) = ed.buffer().selection_bounds()?;
        let text = ed.buffer().text(&s, &e, false).to_string();
        (!text.trim().is_empty() && !text.contains('\n') && text.len() <= 200).then_some(text)
    }
    fn status_page(icon: &str, title: &str, desc: &str) -> adw::StatusPage {
        set! { adw::StatusPage::new(); set_icon_name(Some(icon)), set_title(title), set_description(Some(desc)), add_css_class("compact"), set_vexpand(true) }
    }
    fn on_key(w: &impl IsA<gtk::Widget>, capture: bool, weak: Weak<Panel>, f: fn(&Rc<Panel>, gdk::Key, gdk::ModifierType) -> bool) {
        let ctl = gtk::EventControllerKey::new();
        if capture { ctl.set_propagation_phase(gtk::PropagationPhase::Capture); }
        ctl.connect_key_pressed(move |_, k, _, m| if weak.upgrade().is_some_and(|p| f(&p, k, m)) { glib::Propagation::Stop } else { glib::Propagation::Proceed });
        w.add_controller(ctl);
    }
    fn row_parts(row: &gtk::Box) -> (gtk::Image, gtk::Label, gtk::Label, gtk::Label) {
        let mut ch = std::iter::successors(row.first_child(), WidgetExt::next_sibling);
        let mut n = || ch.next().expect("result row widget");
        (n().downcast().expect("chevron"), n().downcast().expect("main"), n().downcast().expect("dir"), n().downcast().expect("right"))
    }
    fn row_widget() -> gtk::Box {
        let chevron = set! { gtk::Image::new(); set_pixel_size(16) };
        let main = set! { gtk::Label::new(None); set_xalign(0.0), set_single_line_mode(true) };
        let dir = set! { gtk::Label::new(None); set_xalign(0.0), set_hexpand(true), set_ellipsize(pango::EllipsizeMode::Start), set_css_classes(&["caption", "dim-label"]) };
        let right = set! { gtk::Label::new(None); set_xalign(1.0), set_width_chars(3), set_css_classes(&["caption", "dim-label", "numeric"]) };
        set! { gtk::Box::new(gtk::Orientation::Horizontal, 6); append(&chevron), append(&main), append(&dir), append(&right) }
    }
    fn name_and_dir(path: &Path, root_dir: &Path) -> (String, String) {
        (path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into()), path.parent().map_or_else(String::new, |p| p.strip_prefix(root_dir).unwrap_or(p).display().to_string()))
    }
    fn skip_dirs(state: &WindowState) -> Vec<PathBuf> {
        let base = state.build.get().and_then(|b| b.root()).and_then(|r| r.parent().map(Path::to_path_buf)).unwrap_or_else(|| state.workspace.root().path().to_path_buf());
        output_dir(&state.config.build.outdir, &base).into_iter().collect()
    }
    fn output_dir(outdir: &str, base: &Path) -> Option<PathBuf> {
        let outdir = outdir.trim();
        if outdir.is_empty() { return None; }
        let dir = crate::fsutil::clean_path(&base.join(outdir));
        (dir != crate::fsutil::clean_path(base)).then_some(dir)
    }
}

impl FileEntry {
    one_liners! {
        pub fn relative(&self) -> String { if self.dir.is_empty() { self.name.clone() } else { format!("{}/{}", self.dir, self.name) } }
        pub fn is_collapsed(&self) -> bool { self.collapsed.get() }
    }
}
impl Row {
    pub fn line_match(&self) -> Option<&LineMatch> {
        self.line.and_then(|i| self.file.lines.get(i))
    }
}
impl Colors {
    one_liners! {
        pub fn current() -> Self { Self::for_dark(adw::StyleManager::default().is_dark()) }
        pub fn for_dark(dark: bool) -> Self {
            if dark { Self { matched: ("#f6d32d", "38%"), removed: ("#f66151", "30%"), added: ("#57e389", "26%") } }
            else { Self { matched: ("#f6d32d", "62%"), removed: ("#e01b24", "20%"), added: ("#2ec27e", "30%") } }
        }
    }
}

impl Rows {
    one_liners! {
        fn rows_of(f: &FileEntry) -> u32 { if f.collapsed.get() { 1 } else { 1 + f.shown.get() as u32 } }
        fn row(&self, pos: u32) -> Option<Row> { (pos < self.total).then(|| { let f = self.starts.partition_point(|s| *s <= pos) - 1; let off = pos - self.starts[f]; Row { file: self.files[f].clone(), line: (off > 0).then(|| off as usize - 1) } }) }
        fn push(&mut self, file: Rc<FileEntry>) { self.starts.push(self.total); self.total += Self::rows_of(&file); self.files.push(file); }
        fn grow_last(&mut self, n: usize) { if let Some(f) = self.files.last() { let n = n.min(f.lines.len() - f.shown.get()); f.shown.set(f.shown.get() + n); if !f.collapsed.get() { self.total += n as u32; } } }
        fn last_missing(&self) -> usize { self.files.last().map_or(0, |f| f.lines.len() - f.shown.get()) }
        fn clear(&mut self) -> u32 { std::mem::take(self).total }
        fn all_collapsed(&self) -> bool { !self.files.is_empty() && self.files.iter().all(|f| f.collapsed.get()) }
        fn position_of(&self, file: &Rc<FileEntry>, line: Option<usize>) -> Option<u32> {
            let f = self.files.iter().position(|e| Rc::ptr_eq(e, file))?;
            match line { None => Some(self.starts[f]), Some(l) if file.collapsed.get() || l >= file.shown.get() => None, Some(l) => Some(self.starts[f] + 1 + l as u32) }
        }
    }

    fn set_collapsed(&mut self, f: usize, collapsed: bool) -> Option<(u32, u32, u32)> {
        body! {
            let file = self.files.get(f)?;
            if file.collapsed.get() == collapsed || file.shown.get() == 0 { return None; }
            let lines = file.shown.get() as u32;
            file.collapsed.set(collapsed);
            let (rem, add) = if collapsed { (lines, 0) } else { (0, lines) };
            for s in &mut self.starts[f + 1..] { *s = *s + add - rem; }
            self.total = self.total + add - rem;
            Some((self.starts[f] + 1, rem, add))
        }
    }

    fn set_all_collapsed(&mut self, collapsed: bool) -> Option<(u32, u32)> {
        body! {
            let (mut changed, old, mut at) = (false, self.total, 0u32);
            for (file, start) in self.files.iter().zip(&mut self.starts) {
                *start = at;
                if file.collapsed.get() != collapsed { file.collapsed.set(collapsed); changed = true; }
                at += Self::rows_of(file);
            }
            self.total = at;
            changed.then_some((old, at))
        }
    }

    fn step_line(
        &self,
        cur: Option<&(Rc<FileEntry>, usize)>,
        fwd: bool,
    ) -> Option<(Rc<FileEntry>, usize)> {
        body! {
            let cur = cur.and_then(|(file, l)| { let f = self.files.iter().position(|e| Rc::ptr_eq(e, file))?; (*l < self.files[f].lines.len()).then_some((f, *l)) });
            let pick = |i: usize| (self.files[i].clone(), if fwd { 0 } else { self.files[i].lines.len() - 1 });
            let nonempty = |&i: &usize| !self.files[i].lines.is_empty();
            let n = self.files.len();
            match (cur, fwd) {
                (Some((f, l)), true) if l + 1 < self.files[f].lines.len() => Some((self.files[f].clone(), l + 1)),
                (Some((f, l)), false) if l > 0 => Some((self.files[f].clone(), l - 1)),
                (Some((f, _)), true) => (f + 1..n).chain(0..=f).find(nonempty).map(pick),
                (Some((f, _)), false) => (0..f).rev().chain((f..n).rev()).find(nonempty).map(pick),
                (None, true) => (0..n).find(nonempty).map(pick),
                (None, false) => (0..n).rev().find(nonempty).map(pick),
            }
        }
    }
}

mod model {
    use super::{Row, Rows};
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use gtk::{gio, glib};
    use std::cell::RefCell;

    glib::wrapper! { pub struct ResultsModel(ObjectSubclass<imp::ResultsModel>) @implements gio::ListModel; }
    impl Default for ResultsModel {
        fn default() -> Self {
            glib::Object::new()
        }
    }
    impl ResultsModel {
        pub(super) fn with_rows<R>(&self, f: impl FnOnce(&mut Rows) -> R) -> R {
            f(&mut self.imp().rows.borrow_mut())
        }
        pub fn row(&self, pos: u32) -> Option<Row> {
            self.imp().rows.borrow().row(pos)
        }
    }
    mod imp {
        use super::*;
        #[derive(Default)]
        pub struct ResultsModel {
            pub(in super::super) rows: RefCell<Rows>,
        }
        #[glib::object_subclass]
        impl ObjectSubclass for ResultsModel {
            const NAME: &'static str = "LemmaSearchResults";
            type Type = super::ResultsModel;
            type Interfaces = (gio::ListModel,);
        }
        impl ObjectImpl for ResultsModel {}
        impl ListModelImpl for ResultsModel {
            fn item_type(&self) -> glib::Type {
                glib::BoxedAnyObject::static_type()
            }
            fn n_items(&self) -> u32 {
                self.rows.borrow().total
            }
            fn item(&self, pos: u32) -> Option<glib::Object> {
                Some(glib::BoxedAnyObject::new(self.rows.borrow().row(pos)?).upcast())
            }
        }
    }
}
pub use model::ResultsModel;

pub fn line_markup(
    text: &str,
    ranges: &[Range<usize>],
    replacements: Option<&[String]>,
    colors: Colors,
    cut_before: bool,
) -> String {
    body! {
        let (first, blank) = (ranges.first().map_or(0, |r| r.start.min(text.len())), text.len() - text.trim_start().len());
        let mut ctx = text[..first].char_indices().rev().nth(CONTEXT_CHARS - 1).map_or(0, |(i, _)| i);
        if ctx > 0 && let Some(sp) = text[ctx..first].find(' ') && ctx + sp + 1 < first { ctx += sp + 1; }
        let (start, ellipsis) = if ctx > blank { (ctx, true) } else { (blank.min(first), cut_before) };
        let mut out = String::with_capacity(text.len().saturating_sub(start) + ranges.len() * 48);
        if ellipsis { out.push('…'); }
        let mut at = start;
        for (i, r) in ranges.iter().enumerate() {
            let (a, b) = (r.start.max(at).min(text.len()), r.end.min(text.len()));
            if b < a { continue; }
            push_escaped(&mut out, &text[at..a]);
            match replacements.and_then(|rs| rs.get(i)) {
                Some(new) => {
                    if a < b { push_span(&mut out, colors.removed, r#" strikethrough="true""#, &text[a..b]); }
                    if !new.is_empty() { push_span(&mut out, colors.added, "", new); }
                }
                None => push_span(&mut out, colors.matched, "", &text[a..b]),
            }
            at = b;
        }
        push_escaped(&mut out, &text[at..]);
        out
    }
}

pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    body! {
        let pat = std::env::var("LEMMA_DEMO_SEARCH").unwrap_or_else(|_| "sheaf".into());
        let rep = std::env::var("LEMMA_DEMO_REPLACE").unwrap_or_else(|_| "faisceau".into());
        show(&state);
        let p = ensure(&state);
        p.query.set_text(&pat);
        if !rep.is_empty() { p.set_replacement(Some(&rep)); }
        p.search_now();
        crate::testmode::wait_until(Duration::from_secs(20), "the search results", || !p.is_searching()).await?;
        if p.files().is_empty() { return Err(format!("nothing matches {pat:?}")); }
        if let Some(row) = (0..p.row_count()).filter_map(|i| p.model.row(i)).filter(|r| r.line.is_some()).nth(1) {
            p.s.active.replace(Some((row.file, row.line.unwrap_or(0))));
            p.update_active_class();
        }
        let _ = set! { &p.query; grab_focus(), set_position(-1) };
        crate::testmode::wait_for_frames(&state.window, 1).await;
        Ok(())
    }
}

impl Panel {
    fn new(state: &Rc<WindowState>) -> Rc<Self> {
        body! {
            let query = set! { gtk::SearchEntry::new(); set_placeholder_text(Some("Search in Project")), set_search_delay(150), set_hexpand(true), update_property(&[gtk::accessible::Property::Label("Search in project")]) };
            let (case, word, regex, opt_grp) = option_toggles();
            let replace_toggle = replace_toggle_button();
            let spacer = set! { gtk::Box::new(gtk::Orientation::Horizontal, 0); set_hexpand(true) };
            let options = set! { gtk::Box::new(gtk::Orientation::Horizontal, 6); set_margin_top(6), append(&opt_grp), append(&spacer), append(&replace_toggle) };
            let replace = set! { gtk::Entry::new(); set_placeholder_text(Some("Replace")), set_hexpand(true), update_property(&[gtk::accessible::Property::Label("Replace with")]) };
            let replace_button = set! { gtk::Button::with_label("Replace All"); set_tooltip_text(Some("Replace every match in the listed files and show the changes for review (Ctrl+Enter)")), set_sensitive(false) };
            let rep_act = set! { gtk::Box::new(gtk::Orientation::Horizontal, 0); set_halign(gtk::Align::End), append(&replace_button) };
            let rep_row = set! { gtk::Box::new(gtk::Orientation::Vertical, 6); add_css_class("lemma-search-replace"), append(&replace), append(&rep_act) };
            let replace_revealer = set! { gtk::Revealer::new(); set_transition_type(gtk::RevealerTransitionType::SlideDown), set_child(Some(&rep_row)) };
            let controls = set! { gtk::Box::new(gtk::Orientation::Vertical, 0); add_css_class("lemma-search-controls"), append(&query), append(&options), append(&replace_revealer) };
            let status = set! { gtk::Label::new(None); set_xalign(0.0), set_hexpand(true), set_ellipsize(pango::EllipsizeMode::End), set_css_classes(&["caption", "dim-label"]) };
            let collapse_all = set! { icon_button("pan-up-symbolic", "Collapse All Files", &["flat"]); set_valign(gtk::Align::Center), set_visible(false) };
            let status_bar = set! { gtk::Box::new(gtk::Orientation::Horizontal, 4); add_css_class("lemma-search-status"), set_visible(false), append(&status), append(&collapse_all) };
            let (model, factory) = (ResultsModel::default(), gtk::SignalListItemFactory::new());
            let list = set! { gtk::ListView::new(Some(gtk::NoSelection::new(Some(model.clone()))), Some(factory.clone())); set_single_click_activate(true), set_css_classes(&["navigation-sidebar", "lemma-search-results"]), update_property(&[gtk::accessible::Property::Label("Search results")]) };
            let sc = set! { gtk::ScrolledWindow::new(); set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true), set_child(Some(&list)) };
            let results = set! { gtk::Box::new(gtk::Orientation::Vertical, 0); append(&sc) };
            let empty_page = status_page("edit-find-symbolic", "Search the Project", "Find and replace text in every file of the project.");
            let none_page = status_page("edit-find-symbolic", "No Results", "");
            let error_page = status_page("dialog-warning-symbolic", "Invalid Regular Expression", "");
            let covers = set! { gtk::Stack::new(); set_vexpand(true), set_vhomogeneous(false), add_named(&empty_page, Some("empty")), add_named(&none_page, Some("none")), add_named(&error_page, Some("error")) };
            let overlay = set! { gtk::Overlay::new(); set_child(Some(&results)), set_vexpand(true), add_overlay(&covers) };
            let root = set! { gtk::Box::new(gtk::Orientation::Vertical, 0); append(&controls), append(&gtk::Separator::new(gtk::Orientation::Horizontal)), append(&status_bar), append(&overlay) };
            let panel = Rc::new(Self { state: Rc::downgrade(state), root, query, case, word, regex, replace_toggle, replace_revealer, replace, replace_button, status_bar, status, collapse_all, results, covers, none_page, error_page, list, model, searcher: Searcher::new(), s: PanelState { fill_rows: Cell::new(3), ..PanelState::default() } });
            panel.show_page("empty");
            panel.connect_factory(&factory);
            panel.connect_signals(state);
            panel
        }
    }

    fn connect_factory(self: &Rc<Self>, factory: &gtk::SignalListItemFactory) {
        body! {
            factory.connect_setup(|_, it| if let Some(it) = it.downcast_ref::<gtk::ListItem>() { it.set_child(Some(&row_widget())); });
            factory.connect_bind(weak_cb!(self, |p, _f, it| {
                let it = some_or!(it.downcast_ref::<gtk::ListItem>());
                let t0 = Instant::now();
                p.bind(it);
                p.s.bound.borrow_mut().push(it.downgrade());
                let mut st = p.s.stats.get(); st.binds += 1; p.s.stats.set(st);
                if !p.s.ingesting.get() { p.add_bind_work(t0.elapsed()); }
            }));
            factory.connect_unbind(weak_cb!(self, |p, _f, it| {
                let it = some_or!(it.downcast_ref::<gtk::ListItem>());
                p.s.bound.borrow_mut().retain(|w| w.upgrade().is_some_and(|i| &i != it));
            }));
        }
    }

    fn connect_signals(self: &Rc<Self>, state: &Rc<WindowState>) {
        body! {
            self.query.connect_search_changed(weak_cb!(self, |p, _q| if !p.s.current.borrow().as_ref().is_some_and(|c| c.query == p.query()) { p.search_now(); }));
            self.query.connect_activate(weak_cb!(self, |p, _q| p.search_now()));
            self.query.connect_stop_search(weak_cb!(self, |p, _q| p.focus_editor()));
            on_key(&self.query, true, Rc::downgrade(self), |p, k, m| {
                let ok = k == gdk::Key::Down && m.is_empty() && p.model.n_items() > 0;
                if ok { p.list.scroll_to(0, gtk::ListScrollFlags::FOCUS, None::<gtk::ScrollInfo>); }
                ok
            });
            for t in [&self.case, &self.word, &self.regex] { t.connect_toggled(weak_cb!(self, |p, _t| p.search_now())); }
            self.replace_toggle.connect_toggled(weak_cb!(self, |p, t| {
                p.replace_revealer.set_reveal_child(t.is_active());
                p.update_template();
                if t.is_active() && !p.s.quiet_toggle.get() { p.replace.grab_focus(); }
            }));
            self.replace.connect_changed(weak_cb!(self, |p, _e| p.update_template()));
            self.replace_button.connect_clicked(weak_cb!(self, |p, _b| p.start_replace_all()));
            self.collapse_all.connect_clicked(weak_cb!(self, |p, _b| { let all = p.model.with_rows(|r| r.all_collapsed()); p.set_all_collapsed(!all); }));
            on_key(&self.replace, false, Rc::downgrade(self), |p, k, m| match k {
                gdk::Key::Escape if m.is_empty() => { p.focus_editor(); true }
                gdk::Key::Return | gdk::Key::KP_Enter if m.contains(gdk::ModifierType::CONTROL_MASK) => { p.start_replace_all(); true }
                _ => false,
            });
            self.list.connect_activate(weak_cb!(self, |p, _l, pos| p.activate(pos)));
            on_key(&self.list, false, Rc::downgrade(self), |p, k, m| if !m.is_empty() { false } else {
                match k { gdk::Key::Escape => { p.query.grab_focus(); true } gdk::Key::Left | gdk::Key::KP_Left => p.fold_focused_row(true), gdk::Key::Right | gdk::Key::KP_Right => p.fold_focused_row(false), _ => false }
            });
            let ctl = set! { gtk::ShortcutController::new(); set_propagation_phase(gtk::PropagationPhase::Capture) };
            add_toggle_shortcuts(&ctl, &[("<Alt>c", &self.case), ("<Alt>w", &self.word), ("<Alt>r", &self.regex), ("<Control>h", &self.replace_toggle)]);
            let w = Rc::downgrade(self);
            ctl.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string("<Control><Alt>Return|<Control><Alt>KP_Enter"), Some(gtk::CallbackAction::new(move |_, _| { if let Some(p) = w.upgrade() { p.start_replace_all(); } glib::Propagation::Stop }))));
            self.root.add_controller(ctl);
            self.list.connect_realize(weak_cb!(self, |p, list| if let Some(clk) = list.frame_clock() { clk.connect_after_paint(weak_cb!(&p, |p, _c| p.s.frame_work.set(Duration::ZERO))); }));
            let style = RefCell::new(Some(adw::StyleManager::default().connect_dark_notify(weak_cb!(self, |p, _m| p.restyle()))));
            state.window.connect_destroy(move |_| if let Some(id) = style.take() { adw::StyleManager::default().disconnect(id); });
        }
    }

    one_liners! {
        pub fn widget(&self) -> &gtk::Box { &self.root }
        pub fn query_entry(&self) -> &gtk::SearchEntry { &self.query }
        pub fn replace_entry(&self) -> &gtk::Entry { &self.replace }
        pub fn replace_button(&self) -> &gtk::Button { &self.replace_button }
        pub fn list_view(&self) -> &gtk::ListView { &self.list }
        pub fn model(&self) -> &ResultsModel { &self.model }
        pub fn status_text(&self) -> String { self.status.text().to_string() }
        pub fn page(&self) -> String { if !self.covers.is_visible() { "results".into() } else { self.covers.visible_child_name().map(Into::into).unwrap_or_default() } }
        fn show_page(&self, name: &str) { let res = name == "results"; if !res { self.covers.set_visible_child_name(name); } self.covers.set_visible(!res); let _ = set! { &self.results; set_opacity(if res { 1.0 } else { 0.0 }), set_sensitive(res) }; }
        pub fn message(&self) -> String { match self.page().as_str() { "none" => self.none_page.description().map(Into::into), "error" => self.error_page.description().map(Into::into), _ => None }.unwrap_or_default() }
        pub fn set_options(&self, regex: bool, case_sensitive: bool, whole_word: bool) { self.regex.set_active(regex); self.case.set_active(case_sensitive); self.word.set_active(whole_word); }
        pub fn query(&self) -> Query { Query { pattern: self.query.text().to_string(), regex: self.regex.is_active(), case_sensitive: self.case.is_active(), whole_word: self.word.is_active() } }
        pub fn set_replacement(&self, text: Option<&str>) { if let Some(t) = text { self.replace.set_text(t); } self.s.quiet_toggle.set(true); self.replace_toggle.set_active(text.is_some()); self.s.quiet_toggle.set(false); self.update_template(); }
        pub fn is_searching(&self) -> bool { self.s.current.borrow().as_ref().is_some_and(|c| c.done.is_none()) || !self.s.pending.borrow().is_empty() || self.model.with_rows(|r| r.last_missing() > 0) }
        pub fn summary(&self) -> Option<Summary> { self.s.current.borrow().as_ref().and_then(|c| c.done.clone()) }
        pub fn files(&self) -> Vec<Rc<FileEntry>> { self.model.with_rows(|r| r.files.clone()) }
        pub fn row_count(&self) -> u32 { self.model.n_items() }
        pub fn row(&self, position: u32) -> Option<Row> { self.model.row(position) }
        pub fn row_markup(&self, position: u32) -> String { self.model.row(position).map(|r| self.markup_of(&r)).unwrap_or_default() }
        pub fn position_of(&self, file: &Rc<FileEntry>, line: Option<usize>) -> Option<u32> { self.model.with_rows(|r| r.position_of(file, line)) }
        pub fn frame_stats(&self, reset: bool) -> FrameStats { let st = self.s.stats.get(); if reset { self.s.stats.set(FrameStats::default()); self.s.frame_work.set(Duration::ZERO); } st }
        pub fn search_now(self: &Rc<Self>) { self.start_search(); }
        pub fn set_all_collapsed(&self, collapsed: bool) { if let Some((rem, add)) = self.model.with_rows(|r| r.set_all_collapsed(collapsed)) { self.model.items_changed(0, rem, add); } self.update_collapse_button(); }
        fn set_status(&self, text: &str) { self.status.set_text(text); self.status_bar.set_visible(!text.is_empty() || self.collapse_all.is_visible()); }
        fn cancel_feed(&self) {
            if let Some(id) = self.s.feed_idle.take() { id.remove(); }
            if let Some(t) = self.s.feed_tick.take() { t.remove(); }
        }
        fn add_bind_work(&self, spent: Duration) { let w = self.s.frame_work.get() + spent; self.s.frame_work.set(w); let mut st = self.s.stats.get(); st.bind = st.bind.max(w); st.max = st.max.max(w); self.s.stats.set(st); }
        fn add_ingest_work(&self, spent: Duration) { let mut st = self.s.stats.get(); st.ingest = st.ingest.max(spent); st.max = st.max.max(spent); self.s.stats.set(st); }
        fn focus_editor(&self) { if let Some(ed) = self.state.upgrade().and_then(|s| s.active_editor()) { ed.view().grab_focus(); } }
        fn start_replace_all(self: &Rc<Self>) { if self.replace_button.is_sensitive() && self.replace_toggle.is_active() { let fut = self.replace_all(); glib::spawn_future_local(async move { fut.await; }); } }
        fn restyle(&self) { for it in self.s.bound.borrow().iter().filter_map(glib::WeakRef::upgrade).collect::<Vec<_>>() { if it.item().is_some() { self.bind(&it); } } }
        fn update_template(&self) {
            let tpl = match (self.replace_toggle.is_active(), self.s.current.borrow().as_ref()) { (true, Some(c)) => Some(Template::new(&c.matcher, &self.replace.text())), _ => None };
            let changed = *self.s.template.borrow() != tpl; self.s.template.replace(tpl);
            if changed { self.restyle(); }
            self.update_replace_button();
        }
        fn clear_results(&self) {
            self.s.pending.borrow_mut().clear(); self.cancel_feed(); self.s.stale_rows.set(false);
            let rem = self.model.with_rows(Rows::clear); self.s.active.replace(None);
            if rem > 0 { self.model.items_changed(0, rem, 0); }
            self.collapse_all.set_visible(false); self.set_status(""); self.status.set_tooltip_text(None);
        }
    }

    pub fn replace_all(self: &Rc<Self>) -> impl Future<Output = ReplaceOutcome> + use<> {
        let p = self.clone();
        async move { p.do_replace_all().await }
    }

    pub fn activate(self: &Rc<Self>, position: u32) {
        body! {
            let row = some_or!(self.model.row(position));
            match row.line {
                None => self.set_collapsed(&row.file, !row.file.is_collapsed()),
                Some(line) => {
                    self.s.active.replace(Some((row.file.clone(), line)));
                    self.update_active_class();
                    if let Some(s) = self.state.upgrade() { glib::spawn_future_local(go_to(s, row)); }
                }
            }
        }
    }

    pub fn step_result(self: &Rc<Self>, forward: bool) {
        body! {
            let state = some_or!(self.state.upgrade());
            let Some((file, line)) = self.model.with_rows(|r| r.step_line(self.s.active.borrow().as_ref(), forward)) else { return state.toast("No search results"); };
            if file.is_collapsed() { self.set_collapsed(&file, false); }
            self.s.active.replace(Some((file.clone(), line)));
            self.update_active_class();
            if let Some(pos) = self.position_of(&file, Some(line)) { self.list.scroll_to(pos, gtk::ListScrollFlags::NONE, None::<gtk::ScrollInfo>); }
            glib::spawn_future_local(go_to(state, Row { file, line: Some(line) }));
        }
    }

    pub fn set_collapsed(&self, file: &Rc<FileEntry>, collapsed: bool) {
        body! {
            if let Some((pos, rem, add)) = self.model.with_rows(|r| r.files.iter().position(|e| Rc::ptr_eq(e, file)).and_then(|f| r.set_collapsed(f, collapsed))) {
                self.model.items_changed(pos, rem, add);
                if let Some(h) = self.position_of(file, None) { self.model.items_changed(h, 1, 1); }
            }
            self.update_collapse_button();
        }
    }

    fn update_collapse_button(&self) {
        body! {
            let (has, all) = self.model.with_rows(|r| (!r.files.is_empty(), r.all_collapsed()));
            self.collapse_all.set_visible(has);
            if has {
                let (ic, lbl) = if all { ("pan-down-symbolic", "Expand All Files") } else { ("pan-up-symbolic", "Collapse All Files") };
                let _ = set! { &self.collapse_all; set_icon_name(ic), set_tooltip_text(Some(lbl)), update_property(&[gtk::accessible::Property::Label(lbl)]) };
            }
            self.status_bar.set_visible(has || !self.status.text().is_empty());
        }
    }

    fn fold_focused_row(&self, collapse: bool) -> bool {
        body! {
            let focus = some_or!(self.list.root().and_then(|r| r.focus()), false);
            let row = some_or!(self.s.bound.borrow().iter().find_map(|w| {
                let it = w.upgrade()?;
                let widget = it.child()?;
                if widget.parent().as_ref() != Some(&focus) && widget != focus && !focus.is_ancestor(&widget) { return None; }
                it.item().and_downcast::<glib::BoxedAnyObject>().map(|b| b.borrow::<Row>().clone())
            }), false);
            match row.line {
                None if row.file.is_collapsed() != collapse => { self.set_collapsed(&row.file, collapse); true }
                Some(_) if collapse => self.position_of(&row.file, None).is_some_and(|h| { self.list.scroll_to(h, gtk::ListScrollFlags::FOCUS, None::<gtk::ScrollInfo>); true }),
                _ => false,
            }
        }
    }

    fn start_search(self: &Rc<Self>) {
        body! {
            let state = some_or!(self.state.upgrade());
            let generation = self.s.generation.get() + 1;
            self.s.generation.set(generation);
            let query = self.query();
            let matcher = match query.matcher() {
                Ok(m) => m,
                Err(e) => {
                    self.searcher.cancel(); self.clear_results(); self.s.current.replace(None);
                    match e {
                        QueryError::Empty => self.show_page("empty"),
                        QueryError::Invalid(msg) => { self.error_page.set_description(Some(&glib::markup_escape_text(&msg))); self.show_page("error"); }
                    }
                    set_class(&self.query, "error", self.page() == "error");
                    return self.update_replace_button();
                }
            };
            self.query.remove_css_class("error");
            let root_dir = state.workspace.root().path().to_path_buf();
            let (live, versions) = self.live_texts(&state);
            let scope = Scope { root: Some(root_dir.clone()), files: graph_order(&state), live, skip_dirs: skip_dirs(&state) };
            let search = self.searcher.start(matcher.clone(), scope, Limits::default());
            self.s.pending.borrow_mut().clear();
            self.cancel_feed();
            if self.model.with_rows(|r| r.last_missing() > 0) { self.clear_results(); }
            self.s.stale_rows.set(self.model.n_items() > 0);
            self.s.current.replace(Some(Current { query, matcher, started: false, done: None, files: 0, matches: 0, versions, root_dir }));
            self.update_template();
            self.set_status("Searching…");
            self.update_replace_button();
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                let events = search.events().clone();
                while let Ok(ev) = events.recv().await {
                    let p = some_or!(weak.upgrade());
                    if p.s.generation.get() != generation { return; }
                    match ev { Event::Files(files) => p.ingest(files), Event::Done(sum) => p.finish(sum) }
                }
                drop(search);
            });
        }
    }

    fn ingest(self: &Rc<Self>, files: Vec<FileMatches>) {
        body! {
            let (t0, state) = (Instant::now(), some_or!(self.state.upgrade()));
            let first = match self.s.current.borrow_mut().as_mut() { Some(c) => !std::mem::replace(&mut c.started, true), None => return };
            if first { self.show_page("results"); }
            let (nf, nm) = {
                let mut guard = self.s.current.borrow_mut();
                let c = some_or!(guard.as_mut());
                let mut pending = self.s.pending.borrow_mut();
                for f in files {
                    c.files += 1; c.matches += f.matches;
                    let (name, dir) = name_and_dir(&f.path, &c.root_dir);
                    let version = f.live.then(|| c.versions.get(&f.path).copied()).flatten();
                    let dirty = f.live && state.workspace.get(&f.path).is_some_and(|d| d.is_dirty());
                    pending.push_back(Rc::new(FileEntry { path: f.path, name, dir, lines: f.lines, matches: f.matches, complete: f.complete, dirty, version, collapsed: Cell::new(false), shown: Cell::new(0) }));
                }
                (c.files, c.matches)
            };
            self.set_status(&format!("Searching… {} in {}", count(nm, "result", "results"), count(nf, "file", "files")));
            let mut st = self.s.stats.get(); st.batches += 1; self.s.stats.set(st);
            self.add_ingest_work(t0.elapsed());
            self.feed();
        }
    }

    fn feed(self: &Rc<Self>) {
        body! {
            self.cancel_feed();
            let (t0, step, stale) = (Instant::now(), self.s.fill_rows.get(), self.s.stale_rows.replace(false));
            if stale { self.s.active.replace(None); }
            let (pos, rem, add, gradual) = self.model.with_rows(|rows| {
                let (rem, pos, gradual) = (if stale { rows.clear() } else { 0 }, rows.total, rows.total < FILL_ROWS);
                let mut pending = self.s.pending.borrow_mut();
                if gradual {
                    let mut budget = step;
                    while budget > 0 {
                        let missing = rows.last_missing();
                        if missing > 0 { let n = missing.min(budget); rows.grow_last(n); budget -= n; }
                        else if let Some(file) = pending.pop_front() { rows.push(file); budget -= 1; }
                        else { break; }
                    }
                } else {
                    rows.grow_last(usize::MAX);
                    while let Some(file) = pending.pop_front() { file.shown.set(file.lines.len()); rows.push(file); }
                }
                (pos, rem, rows.total - pos, gradual)
            });
            if add > 0 || rem > 0 {
                let binds = self.s.stats.get().binds;
                self.s.ingesting.set(true); self.model.items_changed(pos, rem, add); self.s.ingesting.set(false);
                let mut st = self.s.stats.get(); st.step_binds = st.step_binds.max(st.binds - binds); self.s.stats.set(st);
                let spent = t0.elapsed();
                self.add_ingest_work(spent);
                if gradual && add > 0 {
                    let rows = FILL_BUDGET.as_nanos().checked_div((spent / add).as_nanos()).unwrap_or(FILL_MAX_ROWS as u128);
                    self.s.fill_rows.set((rows as usize).clamp(1, FILL_MAX_ROWS));
                }
            }
            if self.s.pending.borrow().is_empty() && self.model.with_rows(|r| r.last_missing() == 0) {
                self.update_replace_button();
                return self.update_collapse_button();
            }
            let (wait, w) = (if gradual { Duration::from_millis(30) } else { Duration::ZERO }, Rc::downgrade(self));
            self.s.feed_idle.replace(Some(glib::timeout_add_local_full(wait, glib::Priority::DEFAULT_IDLE, move || {
                if let Some(p) = w.upgrade() { p.s.feed_idle.replace(None); p.feed(); }
                glib::ControlFlow::Break
            })));
            if gradual && self.list.is_mapped() {
                let (w, frames) = (Rc::downgrade(self), Cell::new(0u8));
                self.s.feed_tick.replace(Some(self.list.add_tick_callback(move |_, _| {
                    frames.set(frames.get() + 1);
                    if frames.get() < 2 { return glib::ControlFlow::Continue; }
                    if let Some(p) = w.upgrade() { p.s.feed_tick.replace(None); p.feed(); }
                    glib::ControlFlow::Break
                })));
            }
        }
    }

    fn finish(&self, s: Summary) {
        body! {
            let (started, pattern) = match self.s.current.borrow_mut().as_mut() { Some(c) => { c.done = Some(s.clone()); (c.started, c.query.pattern.clone()) } None => return };
            if !started { self.clear_results(); }
            if s.files_with_matches == 0 {
                self.none_page.set_description(Some(&format!("Nothing matches “{}” in {}", glib::markup_escape_text(&pattern), count(s.files_searched, "file", "files"))));
                self.show_page("none"); self.set_status("");
            } else {
                self.show_page("results");
                let nf = count(s.files_with_matches, "file", "files");
                let mut text = if s.capped { format!("{}+ results in {nf} · refine the search", digits(s.matches)) } else { format!("{} in {nf}", count(s.matches, "result", "results")) };
                let skipped = s.skipped_large + s.skipped_binary + s.unreadable;
                if skipped > 0 { let _ = write!(text, " · {} skipped", count(skipped, "file", "files")); }
                self.set_status(&text);
                let mut tip = format!("{} searched", count(s.files_searched, "file", "files"));
                if s.skipped_large > 0 { let _ = write!(tip, ", {} over 8 MiB skipped", count(s.skipped_large, "file", "files")); }
                if s.skipped_binary > 0 { let _ = write!(tip, ", {} skipped", count(s.skipped_binary, "binary file", "binary files")); }
                if s.unreadable > 0 { let _ = write!(tip, ", {} could not be read", count(s.unreadable, "file", "files")); }
                self.status.set_tooltip_text(Some(&tip));
            }
            self.update_replace_button(); self.update_collapse_button();
        }
    }

    fn live_texts(self: &Rc<Self>, state: &WindowState) -> LiveTexts {
        body! {
            let mut cache = self.s.live_cache.borrow_mut();
            let (mut live, mut versions, mut keep) = (Vec::new(), HashMap::new(), HashSet::new());
            for doc in state.workspace.documents() {
                if !doc.is_open() && !doc.is_dirty() { continue; }
                let (path, ver) = (doc.path().to_path_buf(), doc.version());
                let text = match cache.get(&path) {
                    Some((v, t)) if *v == ver => t.clone(),
                    _ => { let t: Arc<str> = doc.with_text(|s| Arc::from(s)); cache.insert(path.clone(), (ver, t.clone())); t }
                };
                keep.insert(path.clone()); versions.insert(path.clone(), ver); live.push((path, text));
            }
            cache.retain(|p, _| keep.contains(p));
            drop(cache);
            self.s.live_cache_timer.trigger(LIVE_CACHE_TIME.with(Cell::get), weak_cb!(self, |p| p.s.live_cache.borrow_mut().clear()));
            (live, versions)
        }
    }

    fn bind(&self, item: &gtk::ListItem) {
        body! {
            let row = some_or!(item.item().and_downcast::<glib::BoxedAnyObject>().map(|b| b.borrow::<Row>().clone()));
            let widget = some_or!(item.child().and_downcast::<gtk::Box>());
            let (chevron, main, dir, right) = row_parts(&widget);
            let file = &row.file;
            match row.line_match() {
                None => {
                    chevron.set_icon_name(Some(if file.is_collapsed() { "pan-end-symbolic" } else { "pan-down-symbolic" }));
                    let name = if file.dirty { format!("{} •", file.name) } else { file.name.clone() };
                    let _ = set! { &main; set_text(&name), add_css_class("lemma-search-file-name"), set_hexpand(false), set_ellipsize(pango::EllipsizeMode::Middle) };
                    let _ = set! { &dir; set_text(&file.dir), set_visible(true) };
                    let cnt = if file.complete { digits(file.matches) } else { format!("{}+", digits(file.matches)) };
                    let _ = set! { &right; set_text(&cnt), set_tooltip_text(None) };
                    let (rel, mc) = (file.relative(), count(file.matches, "match", "matches"));
                    let tip = format!("{rel} · {mc}{}", if file.dirty { " · unsaved changes" } else { "" });
                    let _ = set! { &widget; set_tooltip_text(Some(&tip)), add_css_class("lemma-search-file"), remove_css_class("lemma-search-current") };
                    item.set_accessible_label(&format!("{rel}, {mc}"));
                }
                Some(line) => {
                    chevron.set_icon_name(None);
                    let _ = set! { &main; set_markup(&self.markup_of(&row)), remove_css_class("lemma-search-file-name"), set_hexpand(true), set_ellipsize(pango::EllipsizeMode::End) };
                    dir.set_visible(false);
                    right.set_text(&(line.line + 1).to_string());
                    let tip = format!("{}:{}\n{}", file.relative(), line.line + 1, line.text.trim());
                    let _ = set! { &widget; set_tooltip_text(Some(&tip)), remove_css_class("lemma-search-file") };
                    set_class(&widget, "lemma-search-current", self.s.active.borrow().as_ref().is_some_and(|(f, l)| Rc::ptr_eq(f, file) && Some(*l) == row.line));
                    item.set_accessible_label(&format!("Line {}: {}", line.line + 1, line.text.trim()));
                }
            }
        }
    }

    fn markup_of(&self, row: &Row) -> String {
        body! {
            let line = some_or!(row.line_match(), String::new());
            let (cur, tpl) = (self.s.current.borrow(), self.s.template.borrow());
            let reps = match (tpl.as_ref().filter(|_| !self.s.stale_rows.get()), cur.as_ref()) {
                (Some(t), Some(c)) => Some(lemma_search::preview(&c.matcher, t, &line.text, &line.ranges)),
                _ => None,
            };
            line_markup(&line.text, &line.ranges, reps.as_deref(), Colors::current(), line.text_start > 0)
        }
    }

    fn update_active_class(&self) {
        body! {
            let active = self.s.active.borrow();
            for w in self.s.bound.borrow().iter() {
                let Some(it) = w.upgrade() else { continue };
                let Some(widget) = it.child() else { continue };
                let is_active = it.item().and_downcast::<glib::BoxedAnyObject>().is_some_and(|b| {
                    let r = b.borrow::<Row>();
                    r.line.is_some() && active.as_ref().is_some_and(|(f, l)| Rc::ptr_eq(f, &r.file) && Some(*l) == r.line)
                });
                set_class(&widget, "lemma-search-current", is_active);
            }
        }
    }

    fn update_replace_button(&self) {
        body! {
            let cur = self.s.current.borrow();
            let listing = !self.s.pending.borrow().is_empty() || self.model.with_rows(|r| r.last_missing() > 0);
            let (ready, tip) = match cur.as_ref() {
                _ if self.s.replacing.get() => (false, "Replacing…"),
                _ if listing => (false, "Wait for the search to finish"),
                _ if !self.replace_toggle.is_active() => (false, "Show the replace entry first"),
                None => (false, "Search for something to replace first"),
                Some(c) => match &c.done {
                    None => (false, "Wait for the search to finish"),
                    Some(s) if s.capped => (false, "Too many matches to replace at once; refine the search"),
                    Some(s) if s.matches == 0 => (false, "Nothing to replace"),
                    Some(_) => (true, "Replace every match in the listed files and show the changes for review (Ctrl+Enter)"),
                },
            };
            let _ = set! { &self.replace_button; set_sensitive(ready), set_tooltip_text(Some(tip)) };
        }
    }

    async fn do_replace_all(self: Rc<Self>) -> ReplaceOutcome {
        body! {
            let mut out = ReplaceOutcome::default();
            let state = some_or!(self.state.upgrade(), out);
            let (query, matcher, paths, capped) = {
                let cur = self.s.current.borrow();
                let c = some_or!(cur.as_ref(), out);
                (c.query.clone(), c.matcher.clone(), self.files().iter().map(|f| f.path.clone()).collect::<Vec<_>>(), c.done.as_ref().is_none_or(|s| s.capped))
            };
            if capped || paths.is_empty() || self.s.replacing.get() { return out; }
            let replacement = self.replace.text().to_string();
            let template = Template::new(&matcher, &replacement);
            self.s.replacing.set(true); self.replace_button.set_label("Replacing…"); self.update_replace_button();
            let (mut docs, mut loaded) = (Vec::new(), Vec::new());
            for path in &paths {
                let known = state.workspace.get(path).is_some();
                match state.workspace.get_or_load(path).await {
                    Ok(doc) => { if !known { loaded.push(doc.clone()); } docs.push(doc); }
                    Err(e) => out.failed.push((path.clone(), e)),
                }
            }
            let plans: Vec<(DocRef, Vec<TextEdit>, usize)> = docs.into_iter().filter_map(|doc| {
                let planned = doc.with_text(|t| lemma_search::plan_replace(&matcher, &template, t, |_| true));
                let matches = planned.iter().map(|r| r.matches).sum();
                let edits: Vec<_> = planned.into_iter().map(|r| TextEdit { range: r.range, text: r.text }).collect();
                (!edits.is_empty()).then_some((doc, edits, matches))
            }).collect();
            for doc in &loaded {
                if !doc.is_open() && doc.review.borrow().is_none() && !plans.iter().any(|(d, _, _)| Rc::ptr_eq(d, doc)) { state.workspace.release(doc); }
            }
            let mut changed = Vec::new();
            if !plans.is_empty() {
                let turn = review_ui::begin_named_turn(&state, &replace_name(&query.pattern, &replacement));
                out.turn = turn;
                for (doc, edits, matches) in plans {
                    review_ui::start_review(&doc, false);
                    match review_ui::in_turn(&doc, turn, || doc.apply_edits(&edits, Origin::Agent { call: 0 })) {
                        Ok(()) => { review_ui::recompute(&doc); out.files += 1; out.matches += matches; changed.push(doc); }
                        Err(e) => out.failed.push((doc.path().to_path_buf(), e.to_string())),
                    }
                }
            }
            for doc in &changed { if let Err(e) = doc.save().await { out.failed.push((doc.path().to_path_buf(), e.to_string())); } }
            self.s.replacing.set(false); self.replace_button.set_label("Replace All");
            self.report(&state, &out); self.search_now();
            out
        }
    }

    fn report(&self, state: &Rc<WindowState>, out: &ReplaceOutcome) {
        body! {
            let failed = match out.failed.as_slice() {
                [] => String::new(),
                [(p, e)] => format!(" · {} failed: {e}", p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into())),
                more => format!(" · {} failed", count(more.len(), "file", "files")),
            };
            if out.turn == 0 { return state.toast(&format!("Nothing to replace{failed}")); }
            let title = format!("Replaced {} in {}{failed}", count(out.matches, "match", "matches"), count(out.files, "file", "files"));
            let toast = set! { adw::Toast::new(&title); set_use_markup(false), set_button_label(Some("_Undo")), set_timeout(8) };
            let turn = out.turn;
            toast.connect_button_clicked(weak_cb!(state, |s, _t| { review_ui::decide_turn(&s, turn, review_ui::Decision::Reject); }));
            state.toasts.add_toast(toast);
        }
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.searcher.cancel();
        if let Some(id) = self.s.feed_idle.take() {
            id.remove();
        }
        self.s.live_cache_timer.cancel();
    }
}

async fn go_to(state: Rc<WindowState>, row: Row) {
    body! {
        let line = some_or!(row.line_match().cloned());
        let (path, col, mlen) = (row.file.path.clone(), line.first.start, line.first.len());
        let matched = line.text.get(col.saturating_sub(line.text_start)..).and_then(|r| r.get(..mlen)).map(str::to_owned);
        let exact = state.workspace.get(&path).and_then(|doc| {
            if row.file.version.is_some_and(|v| v == doc.version()) { Some(line.offset + col) }
            else if doc.is_open() || doc.is_dirty() { doc.with_text(|t| relocate(t, line.line, col, matched.as_deref().filter(|m| !m.is_empty())?)) }
            else { None }
        });
        let target = match exact {
            Some(offset) => GotoTarget::File { path: path.clone(), offset },
            None => GotoTarget::Line { path: path.clone(), line: line.line, find: matched.clone().filter(|m| !m.is_empty()) },
        };
        if let Err(e) = goto::navigate(&state, target).await { return state.toast(&e); }
        state.sidebar.dismiss_overlay();
        if state.vim_enabled() || mlen == 0 { return; }
        let ed = some_or!(state.active_editor());
        let doc = ed.document();
        if doc.path() != normalize(&path) { return; }
        let (start, end) = (ed.cursor_offset(), ed.cursor_offset() + mlen);
        if doc.with_text(|t| t.get(start..end).is_some_and(|s| matched.as_deref() == Some(s))) && let (Some(a), Some(b)) = (doc.iter_at_byte(start), doc.iter_at_byte(end)) {
            ed.buffer().select_range(&b, &a);
        }
    }
}

pub fn relocate(text: &str, line: u32, column: usize, matched: &str) -> Option<usize> {
    body! {
        if matched.is_empty() { return None; }
        let (first, last) = (line.saturating_sub(200), line.saturating_add(200));
        let (mut best, mut at) = (None::<(u32, usize, usize)>, 0usize);
        for (n, l) in (0u32..).zip(text.split_inclusive('\n')) {
            if n > last { break; }
            if n >= first {
                for (i, _) in l.strip_suffix('\n').unwrap_or(l).match_indices(matched) {
                    let cand = (n.abs_diff(line), i.abs_diff(column), at + i);
                    if best.is_none_or(|b| (cand.0, cand.1) < (b.0, b.1)) { best = Some(cand); }
                }
            }
            at += l.len();
        }
        best.map(|(_, _, off)| off)
    }
}

fn graph_order(state: &WindowState) -> Vec<PathBuf> {
    body! {
        let index = state.workspace.index.borrow();
        let root = state.build.get().and_then(|b| b.root()).map(|r| normalize(&r)).filter(|r| index.files.contains_key(r))
            .or_else(|| index.files.iter().find(|(_, f)| f.has_documentclass && f.has_begin_document).map(|(p, _)| p.clone()));
        let (mut out, mut seen) = (Vec::new(), HashSet::new());
        if let Some(root) = root { visit_includes(&index, &root, root.parent().unwrap_or(Path::new("/")), &mut seen, &mut out, 0); }
        for p in index.files.keys().chain(index.bibs.keys()) { if seen.insert(p.clone()) { out.push(p.clone()); } }
        out
    }
}

fn visit_includes(
    index: &ProjectIndex,
    file: &Path,
    root_dir: &Path,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
    depth: usize,
) {
    body! {
        if depth > 32 || !seen.insert(file.to_path_buf()) { return; }
        out.push(file.to_path_buf());
        let idx = some_or!(index.files.get(file));
        let dir = file.parent().unwrap_or(Path::new("/"));
        for inc in &idx.includes {
            let t = inc.target.trim();
            let names = match inc.kind {
                IncludeKind::Input | IncludeKind::Include | IncludeKind::Subfile | IncludeKind::Import => match Path::new(t).extension().and_then(|e| e.to_str()) {
                    Some(e) if e.eq_ignore_ascii_case("tex") => vec![t.to_owned()],
                    Some(_) if inc.kind != IncludeKind::Include => vec![t.to_owned(), format!("{t}.tex")],
                    _ => vec![format!("{t}.tex")],
                },
                IncludeKind::Bibliography => vec![if t.ends_with(".bib") { t.to_owned() } else { format!("{t}.bib") }],
                IncludeKind::BibResource => vec![t.to_owned()],
                IncludeKind::Graphics | IncludeKind::Package => continue,
            };
            let found = names.iter().flat_map(|n| [root_dir.join(n), dir.join(n)]).map(|p| crate::fsutil::clean_path(&p)).find(|p| index.files.contains_key(p) || index.bibs.contains_key(p));
            if let Some(found) = found {
                if index.bibs.contains_key(&found) { if seen.insert(found.clone()) { out.push(found); } }
                else { visit_includes(index, &found, root_dir, seen, out, depth + 1); }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    #[test]
    fn output_dirs_formatting_and_markup() {
        body! {
            let base = Path::new("/p/thesis");
            for o in ["build", "./build", "build/", "./build/", " build ", "x/../build"] { assert_eq!(output_dir(o, base), Some(PathBuf::from("/p/thesis/build"))); }
            for (o, exp) in [("out/pdf", "/p/thesis/out/pdf"), ("./.build", "/p/thesis/.build"), ("../build", "/p/build")] { assert_eq!(output_dir(o, base), Some(PathBuf::from(exp))); }
            for h in ["", " ", ".", "./", "build/.."] { assert_eq!(output_dir(h, base), None); }
            assert_eq!((digits(20000), digits(999), digits(1234567)), ("20\u{202f}000".into(), "999".into(), "1\u{202f}234\u{202f}567".into()));
            assert_eq!((replace_name("a", "b"), replace_name("x", "")), ("Replace “a” → “b”".into(), "Delete “x”".into()));
            assert_eq!(replace_name(&"y".repeat(30), "z"), format!("Replace “{}…” → “z”", "y".repeat(24)));
            assert_eq!(name_and_dir(Path::new("/r/ch/a.tex"), Path::new("/r")), ("a.tex".into(), "ch".into()));
            assert_eq!(name_and_dir(Path::new("/r/a.tex"), Path::new("/r")), ("a.tex".into(), String::new()));
            assert_eq!(crate::fsutil::clean_path(Path::new("/a/b/../c/./d.tex")), PathBuf::from("/a/c/d.tex"));
            let c = Colors::for_dark(false);
            assert_eq!(line_markup("  a <b> a", &[2..3, 8..9], None, c, false), "<span background=\"#f6d32d\" bgalpha=\"62%\">a</span> &lt;b&gt; <span background=\"#f6d32d\" bgalpha=\"62%\">a</span>");
            assert_eq!(line_markup("a b a", &[0..1, 4..5], Some(&["x&".into(), String::new()]), c, false), "<span background=\"#e01b24\" bgalpha=\"20%\" strikethrough=\"true\">a</span><span background=\"#2ec27e\" bgalpha=\"30%\">x&amp;</span> b <span background=\"#e01b24\" bgalpha=\"20%\" strikethrough=\"true\">a</span>");
            assert!(line_markup(&format!("{}needle", "x".repeat(100)), &[100..106], None, c, false).starts_with(&format!("…{}<span", "x".repeat(CONTEXT_CHARS))));
            assert!(line_markup(&format!("{} one two three needle", "x".repeat(40)), &[55..61], None, c, false).starts_with("…two three <span"));
            assert!(line_markup("ab", &[0..1], None, c, true).starts_with('…'));
            assert_eq!(line_markup("\tx", &[0..0], Some(&["% ".into()]), c, false), "<span background=\"#2ec27e\" bgalpha=\"30%\">% </span> x");
        }
    }

    #[test]
    fn rows_fold_grow_and_relocate() {
        body! {
            let entry = |lines, shown| {
                let ls = (0..lines).map(|i| LineMatch { line: i as u32, offset: 0, text: String::new(), text_start: 0, cut_end: false, ranges: Vec::new(), matches: 1, first: 0..0 }).collect();
                Rc::new(FileEntry { path: "/p/a.tex".into(), name: "a.tex".into(), dir: String::new(), lines: ls, matches: lines, complete: true, dirty: false, version: None, collapsed: Cell::new(false), shown: Cell::new(shown) })
            };
            let (mut rows, a, b) = (Rows::default(), entry(3, 3), entry(2, 0));
            rows.push(a.clone()); rows.push(b.clone());
            assert_eq!((rows.total, rows.last_missing()), (5, 2));
            rows.grow_last(1);
            assert_eq!((rows.total, rows.last_missing(), rows.position_of(&b, Some(1))), (6, 1, None));
            rows.grow_last(usize::MAX);
            assert_eq!((rows.total, rows.last_missing(), rows.row(4).unwrap().line, rows.row(6).unwrap().line), (7, 0, None, Some(1)));
            assert!(rows.row(7).is_none());
            assert_eq!(rows.set_collapsed(0, true), Some((1, 3, 0)));
            assert!(Rc::ptr_eq(&rows.row(1).unwrap().file, &b));
            assert_eq!((rows.position_of(&b, Some(1)), rows.position_of(&a, Some(0))), (Some(3), None));
            assert_eq!((rows.set_collapsed(0, true), rows.set_collapsed(0, false)), (None, Some((1, 0, 3))));
            let (f, ac, wr) = (rows.step_line(None, true).unwrap(), rows.step_line(Some(&(a.clone(), 2)), true).unwrap(), rows.step_line(Some(&(b.clone(), 1)), true).unwrap());
            let (bw, ba) = (rows.step_line(Some(&f), false).unwrap(), rows.step_line(Some(&ac), false).unwrap());
            assert!(Rc::ptr_eq(&f.0, &a) && f.1 == 0 && Rc::ptr_eq(&ac.0, &b) && ac.1 == 0);
            assert!(Rc::ptr_eq(&wr.0, &a) && wr.1 == 0 && Rc::ptr_eq(&bw.0, &b) && bw.1 == 1);
            assert!(Rc::ptr_eq(&ba.0, &a) && ba.1 == 2 && rows.clear() == 7 && rows.step_line(None, true).is_none());
            let t = "a x\nb\nx x\nc\n";
            for (l, c, q, exp) in [(2, 2, "x", Some(8)), (1, 0, "x", Some(6)), (1, 2, "x", Some(2)), (3, 2, "x", Some(8)), (0, 0, "y", None), (0, 0, "", None)] { assert_eq!(relocate(t, l, c, q), exp); }
            let far = format!("{}x\n", "\n".repeat(500));
            assert_eq!((relocate(&far, 0, 0, "x"), relocate(&far, 450, 0, "x")), (None, Some(500)));
        }
    }
}
