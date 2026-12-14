//! The `adw::Application`: settings, live reload, action/accelerator registry, and start-up.

use crate::cli::{FileArg, Options};
use crate::editor::Editor;
use crate::settings::{self, ConfigFile, Reloaded, Settings, SettingsFiles};
use crate::ui::add_action;
use crate::weak_cb;
use crate::window::{self, WindowState};
use crate::workspace::{Workspace, normalize};
use crate::{APP_ID, editor, perf, review_ui, session, testmode};
use adw::prelude::*;
use lemma_config::{KeysCfg, Paths, Renderer};
use lemma_core::ProjectRoot;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

macro_rules! accel_table {
    ($($act:literal => $key:literal),* $(,)?) => { &[$(($act, &[$key])),*] };
}

macro_rules! action_table {
    ($($n:literal, $l:literal, $g:ident $(, kw: [$($k:literal),*])? $(, why: $w:expr)?;)*) => {
        &[$(ActionInfo {
            name: $n, label: $l, group: ShortcutGroup::$g,
            unavailable: action_table!(@why $($w)?),
            keywords: &[$($($k),*)?],
        }),*]
    };
    (@why) => { None };
    (@why $w:expr) => { Some($w) };
}

macro_rules! pairs_table {
    ($($a:literal => [$($b:literal),*]),* $(,)?) => { &[$(($a, &[$($b),*] as &[&str])),*] };
}

macro_rules! key_layer_table {
    ($($k:literal, $d:literal => $g:ident);* $(;)?) => { &[$(($k, $d, ShortcutGroup::$g)),*] };
}

macro_rules! one_liners {
    ($($it:tt)*) => { $($it)* };
}

macro_rules! run_all {
    ($($s:tt)*) => { $($s)* };
}

pub const DEFAULT_ACCELS: &[(&str, &[&str])] = accel_table! {
    "app.open" => "<Control>o", "app.quit" => "<Control>q", "win.save" => "<Control>s",
    "win.save-all" => "<Control><Alt>s", "win.close-tab" => "<Control>w", "win.toggle-vim" => "<Control><Alt>v",
    "win.toggle-sidebar" => "F9", "win.toggle-pdf" => "F8", "win.toggle-agent" => "F10", "win.build" => "F5",
    "win.command-palette" => "<Control><Shift>p", "win.quick-open" => "<Control>p", "win.project-search" => "<Control><Shift>f",
    "win.shortcuts" => "<Control>question", "win.preferences" => "<Control>comma", "win.pdf-search" => "<Control>f",
    "win.goto-definition" => "F12", "win.find-references" => "<Shift>F12", "win.rename-label" => "F2",
    "win.jump-pair" => "<Control>percent", "win.goto-back" => "<Alt>Left", "win.goto-forward" => "<Alt>Right",
    "win.show-hover" => "<Alt>k", "win.find" => "<Control>f", "win.find-replace" => "<Control>h",
    "win.find-next" => "F3", "win.find-prev" => "<Shift>F3", "win.goto-line" => "<Control>g",
    "win.new-file" => "<Control>n", "win.save-as" => "<Control><Shift>s", "win.next-tab" => "<Control>Page_Down",
    "win.prev-tab" => "<Control>Page_Up", "win.reopen-closed-tab" => "<Control><Shift>t",
};

pub const SHARED_ACCELS: &[(&str, &[&str])] = &[("<Control>f", &["win.pdf-search", "win.find"])];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ShortcutGroup {
    General,
    Editing,
    Navigation,
    Review,
    Agent,
    BuildPdf,
    Vim,
}

impl ShortcutGroup {
    pub const ALL: [Self; 7] = [
        Self::General,
        Self::Editing,
        Self::Navigation,
        Self::Review,
        Self::Agent,
        Self::BuildPdf,
        Self::Vim,
    ];
    pub fn title(self) -> &'static str {
        [
            "General",
            "Editing",
            "Navigation",
            "Review",
            "Agent",
            "Build and PDF",
            "Vim",
        ][self as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionInfo {
    pub name: &'static str,
    pub label: &'static str,
    pub group: ShortcutGroup,
    pub unavailable: Option<&'static str>,
    pub keywords: &'static [&'static str],
}

const FIND_WHY: &str = "Click into the editor first; with Vim on, search with /";
const PDF_WHY: &str = "Build the document first";

pub const ACTIONS: &[ActionInfo] = action_table! {
    "app.open", "Open…", General; "win.new-file", "New File…", General; "app.quit", "Quit", General;
    "win.save", "Save", General; "win.save-as", "Save As…", General; "win.save-all", "Save All", General;
    "win.close-tab", "Close Tab", General; "win.close-other-tabs", "Close Other Tabs", General;
    "win.reopen-closed-tab", "Reopen Closed Tab", General; "win.next-tab", "Next Tab", Navigation;
    "win.prev-tab", "Previous Tab", Navigation; "win.command-palette", "Command Palette", General;
    "win.preferences", "Preferences", General; "win.shortcuts", "Keyboard Shortcuts", General;
    "win.toggle-vim", "Vim Mode", General; "win.toggle-sidebar", "Show Sidebar", General;
    "win.toggle-pdf", "Show PDF Preview", General; "win.toggle-agent", "Show Agent Panel", General;
    "win.toggle-spell", "Check Spelling", Editing;
    "win.rename-label", "Rename Label", Editing, kw: ["refactor", "ref", "eqref", "cref"];
    "win.word-count", "Word Count", Editing, kw: ["texcount", "statistics", "prose", "theorem"];
    "win.history", "Local History", Editing; "win.history-restore", "Restore from History…", Editing;
    "win.quick-open", "Go to File…", Navigation;
    "win.goto-line", "Go to Line…", Navigation, why: "Click into the editor first; with Vim on, type :12 for line 12";
    "win.project-search", "Find in Project", Navigation; "win.goto-definition", "Go to Definition", Navigation;
    "win.find-references", "Find References", Navigation, kw: ["ref", "eqref", "cref", "label", "cite", "usages"];
    "win.goto-back", "Go Back", Navigation; "win.goto-forward", "Go Forward", Navigation;
    "win.show-hover", "Show Hover", Navigation, kw: ["preview", "formula", "popover", "tooltip"];
    "win.jump-pair", "Jump to Matching Delimiter", Navigation, kw: ["bracket", "brace", "parenthesis", "begin", "end"];
    "win.find", "Find in File", Navigation, why: FIND_WHY; "win.find-replace", "Replace in File", Navigation, why: FIND_WHY;
    "win.find-next", "Find Next", Navigation, why: FIND_WHY; "win.find-prev", "Find Previous", Navigation, why: FIND_WHY;
    "win.review-next", "Next Change", Review; "win.review-prev", "Previous Change", Review;
    "win.review-accept", "Accept Change", Review; "win.review-reject", "Reject Change", Review;
    "win.review-accept-file", "Accept All Changes in File", Review; "win.review-reject-file", "Reject All Changes in File", Review;
    "win.review-accept-all", "Accept All Changes", Review; "win.review-reject-all", "Reject All Changes", Review;
    "win.review-undo", "Undo Last Decision", Review; "win.review-undo-turn", "Undo Last Turn", Review;
    "win.review-reading-mode", "Reading Mode", Review; "win.review-show-changes", "Show Changes", Review;
    "win.agent-focus", "Focus Agent Prompt", Agent; "win.agent-stop", "Stop Agent Turn", Agent;
    "win.agent-inline-edit", "Edit with Agent…", Agent;
    "win.build", "Build", BuildPdf, kw: ["compile", "latexmk", "pdflatex", "typeset"]; "win.stop-build", "Stop Build", BuildPdf;
    "win.clean-build", "Clean Build Files and Rebuild", BuildPdf, kw: ["aux", "cache", "purge", "latexmk"];
    "win.problem-next", "Next Problem", BuildPdf; "win.problem-prev", "Previous Problem", BuildPdf;
    "win.sync-forward", "Show Cursor in PDF", BuildPdf, kw: ["synctex", "forward", "jump"];
    "win.sync-inverse", "Show PDF Page in Source", BuildPdf, kw: ["synctex", "inverse", "source"];
    "win.pdf-invert", "Dark PDF Pages", BuildPdf, kw: ["night", "invert", "theme"];
    "win.pdf-zoom-in", "Zoom In PDF", BuildPdf; "win.pdf-zoom-out", "Zoom Out PDF", BuildPdf;
    "win.pdf-fit-width", "Fit PDF to Width", BuildPdf; "win.pdf-fit-page", "Fit PDF to Page", BuildPdf;
    "win.pdf-zoom-reset", "Zoom PDF to 100%", BuildPdf;
    "win.pdf-open-external", "Open PDF in Another App", BuildPdf, why: PDF_WHY;
    "win.pdf-show-in-folder", "Show PDF in Files", BuildPdf, why: PDF_WHY;
    "win.pdf-search", "Search in PDF", BuildPdf, why: "Click into the PDF preview first";
    "win.pdf-detach", "PDF in Separate Window", BuildPdf;
    "win.toggle-pdf-sidebar", "PDF Thumbnails and Bookmarks", BuildPdf, kw: ["toc", "outline"];
};

const ACTION_KEYWORDS: &[(&str, &[&str])] = pairs_table! {
    "win.align-columns" => ["ampersand", "table", "matrix", "tikzcd", "tabular"],
    "win.toggle-environment-star" => ["numbered", "unnumbered", "star", "equation", "align"],
    "win.change-environment" => ["theorem", "lemma", "align", "equation", "env"],
    "win.wrap-environment" => ["theorem", "lemma", "proof", "begin", "env"],
    "win.delete-environment" => ["unwrap", "begin", "end", "env"],
    "win.unused-labels" => ["orphan", "uncited", "unreferenced", "bib"],
    "win.add-citation" => ["arxiv", "doi", "bibtex", "biblatex", "reference"],
    "win.inline-math" => ["formula", "dollar", "equation"],
    "win.display-math" => ["formula", "equation", "bracket"],
    "win.insert-fraction" => ["frac", "math", "formula"],
    "win.toggle-live-preview" => ["formula", "math", "render", "preview"],
    "win.toggle-focus-mode" => ["focus", "zen", "distraction"],
    "win.show-build-log" => ["log", "blg", "latex", "errors", "output"],
    "win.toggle-auto-build" => ["autobuild", "pause", "compile"],
    "win.quick-fix" => ["fix", "diagnostic", "error", "warning"],
    "win.pdf-two-page" => ["spread", "facing", "book", "two"],
    "win.toggle-left-right" => ["delimiter", "paren", "bracket", "size", "math"],
    "win.cycle-delimiter-size" => ["bigl", "delimiter", "paren", "bracket", "size", "math"],
    "win.math-text" => ["text", "prose", "math", "formula"],
    "win.goto-symbol" => ["theorem", "lemma", "section", "label", "equation", "outline", "symbol"],
    "win.toggle-equation-numbers" => ["numbered", "unnumbered", "aux", "inline", "formula"],
};

pub const KEY_LAYER_SHORTCUTS: &[(&str, &str, ShortcutGroup)] = key_layer_table! {
    "Tab / Shift+Tab", "Expand a snippet, next or previous stop, step out of a closer" => Editing;
    "Ctrl+Space", "Show completions" => Editing;
    "Ctrl+Click", "Go to the definition under the pointer" => Navigation;
    "Ctrl+Click in the PDF", "Show the source of that place" => BuildPdf;
    "j / k / Down / Up", "Scroll the PDF (in the PDF view)" => BuildPdf;
    "h / l / Left / Right", "Scroll the PDF sideways (in the PDF view)" => BuildPdf;
    "Space / Shift+Space", "Scroll the PDF by a screen (in the PDF view)" => BuildPdf;
    "Home / End", "Go to the start / end of the PDF (in the PDF view)" => BuildPdf;
    "Ctrl+Plus / Ctrl+Minus", "Zoom the PDF in / out (in the PDF view)" => BuildPdf;
    "Ctrl+0", "Fit the PDF to the width of the view (in the PDF view)" => BuildPdf;
    "Ctrl+1", "Show the PDF at 100% (in the PDF view)" => BuildPdf;
    "/", "Search the PDF (in the PDF view)" => BuildPdf;
    "n / N", "Next / previous match of the PDF search (in the PDF view)" => BuildPdf;
    "BackSpace", "Back after a link jump (in the PDF view)" => BuildPdf;
    "Alt+C / Alt+W / Alt+R", "Search page and find bar: Match Case / Whole Word / Regular Expression" => Navigation;
    "Ctrl+H", "Search page: show Replace" => Navigation;
    "Ctrl+O", "Go back after a jump (else Vim's jump list)" => Vim;
    "%", "Jump to the matching delimiter" => Vim;
    "y / Shift+Y / n", "Answer the agent's permission card: once / always / reject" => Agent;
    "Up / Down", "Prompt box: the previous / next prompt you sent" => Agent;
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionDescription {
    pub name: String,
    pub label: String,
    pub group: ShortcutGroup,
    pub unavailable: Option<String>,
    pub keywords: &'static [&'static str],
}

impl From<&ActionInfo> for ActionDescription {
    fn from(i: &ActionInfo) -> Self {
        Self {
            name: i.name.into(),
            label: i.label.into(),
            group: i.group,
            unavailable: i.unavailable.map(str::to_owned),
            keywords: i.keywords,
        }
    }
}

thread_local! {
    static DESCRIBED: RefCell<BTreeMap<String, ActionDescription>> = const { RefCell::new(BTreeMap::new()) };
    static DEFAULTS: RefCell<BTreeMap<String, Vec<String>>> = const { RefCell::new(BTreeMap::new()) };
    static RENDERER_SET: Cell<bool> = const { Cell::new(false) };
}

const GSK_RENDERER: &str = "GSK_RENDERER";

struct Shared {
    settings: RefCell<Settings>,
    settings_errors: Vec<String>,
    files: Option<SettingsFiles>,
    watcher: RefCell<Option<settings::Watcher>>,
    paths: Option<Paths>,
    options: Options,
    started: Instant,
    windows: RefCell<Vec<Rc<WindowState>>>,
    failed: Cell<bool>,
}

one_liners! {
    pub fn describe_action(name: &str, label: &str, group: ShortcutGroup, unavail: Option<&str>) { let kw = ACTIONS.iter().find(|a| a.name == name).map(|a| a.keywords).or_else(|| ACTION_KEYWORDS.iter().find(|(a, _)| *a == name).map(|(_, k)| *k)).unwrap_or(&[]); describe_action_keywords(name, label, group, unavail, kw) }
    pub fn describe_action_keywords(name: &str, label: &str, group: ShortcutGroup, unavail: Option<&str>, keywords: &'static [&'static str]) { let d = ActionDescription { name: name.into(), label: label.into(), group, unavailable: unavail.map(str::to_owned), keywords }; DESCRIBED.with_borrow_mut(|m| m.insert(name.into(), d)); }
    pub fn action_info(name: &str) -> Option<ActionDescription> { DESCRIBED.with_borrow(|m| m.get(name).cloned()).or_else(|| ACTIONS.iter().find(|a| a.name == name).map(Into::into)) }
    pub fn action_descriptions() -> Vec<ActionDescription> { let mut l: Vec<_> = ACTIONS.iter().map(|a| action_info(a.name).unwrap_or_else(|| a.into())).collect(); DESCRIBED.with_borrow(|m| l.extend(m.values().filter(|d| !ACTIONS.iter().any(|a| a.name == d.name)).cloned())); l }
    fn renderer_for(r: Renderer, env_set: bool, be: Option<&str>) -> Option<&'static str> { (!env_set && !(r == Renderer::Auto && be == Some("broadway"))).then(|| r.gsk_name()) }
    fn restores_session(s: &Shared) -> bool { (!s.options.is_scripted() || s.options.restore_session) && s.settings.borrow().config.session.restore }
    fn no_project_dir() -> PathBuf { glib::user_runtime_dir().join(format!("lemma-{}-no-project", std::process::id())) }
    fn active_window(app: &adw::Application, s: &Shared) -> Option<Rc<WindowState>> { let (ws, a) = (s.windows.borrow(), app.active_window()); ws.iter().find(|w| a.as_ref() == Some(w.window.upcast_ref())).or_else(|| ws.first()).cloned() }
    pub fn register_default_accels(accels: &[(&str, &[&str])]) { DEFAULTS.with_borrow_mut(|d| accels.iter().for_each(|&(a, ks)| { d.insert(a.into(), ks.iter().map(|&k| k.into()).collect()); })) }
    pub fn default_accels(action: &str) -> Option<Vec<String>> { DEFAULTS.with_borrow(|d| d.get(action).cloned()) }
    pub fn set_default_accels(state: &WindowState, accels: &[(&str, &[&str])]) { register_default_accels(accels); for &(a, ks) in accels { if !state.config.keys.bindings.get(a).is_some_and(|k| k.is_empty() || gtk::accelerator_parse(k).is_some()) { state.app.set_accels_for_action(a, ks); } } }
    pub fn set_accels(app: &adw::Application, keys: &KeysCfg) { register_default_accels(DEFAULT_ACCELS); register_default_accels(review_ui::ACCELS); DEFAULT_ACCELS.iter().for_each(|&(a, ks)| app.set_accels_for_action(a, ks)); keys.bindings.iter().for_each(|(a, k)| { apply_override(app, a, k); }) }
    pub fn is_valid_action_name(action: &str) -> bool { gio::Action::parse_detailed_name(action).is_ok_and(|(n, _)| n.split_once('.').is_some_and(|(p, r)| !p.is_empty() && !r.is_empty())) }
    pub fn key_problems(config: Option<&Path>, keys: &KeysCfg) -> Vec<String> { let f = config.map_or_else(|| "config.toml".into(), |p| p.display().to_string()); keys.bindings.iter().filter_map(|(a, k)| if !is_valid_action_name(a) { Some(format!("{f}: [keys] {a:?} is not an action name like \"win.save\"; it is ignored")) } else if !k.is_empty() && gtk::accelerator_parse(k).is_none() { Some(format!("{f}: [keys] {k:?} for {a} is not a valid accelerator; it is ignored")) } else { None }).collect() }
    pub fn reapply_accels(app: &adw::Application, old: &KeysCfg, new: &KeysCfg) { for a in old.bindings.keys().chain(new.bindings.keys()).collect::<BTreeSet<_>>() { let k = new.bindings.get(a); if old.bindings.get(a) == k || k.is_some_and(|x| apply_override(app, a, x)) || !is_valid_action_name(a) { continue; } let d = default_accels(a).unwrap_or_default(); let refs: Vec<&str> = d.iter().map(String::as_str).collect(); app.set_accels_for_action(a, &refs); } }
    fn apply_override(app: &adw::Application, a: &str, k: &str) -> bool { if !is_valid_action_name(a) { tracing::warn!("[keys]: {a:?} is not an action name like \"win.save\""); false } else if k.is_empty() { app.set_accels_for_action(a, &[]); true } else if gtk::accelerator_parse(k).is_some() { app.set_accels_for_action(a, &[k]); true } else { tracing::warn!("[keys]: {k:?} for {a} is not a valid accelerator"); false } }
}

fn choose_renderer(r: Renderer) {
    let env_set = std::env::var_os(GSK_RENDERER).is_some();
    let backend = std::env::var("GDK_BACKEND").ok();
    let Some(v) = renderer_for(r, env_set, backend.as_deref()) else {
        tracing::debug!(
            "{}",
            if env_set {
                "renderer: GSK_RENDERER from the environment"
            } else {
                "renderer: Broadway's own"
            }
        );
        return;
    };
    tracing::debug!("renderer: GSK_RENDERER={v} from [editor] renderer");
    // SAFETY: Called on the main thread before GTK/GLib spawn any worker threads.
    unsafe { std::env::set_var(GSK_RENDERER, v) };
    RENDERER_SET.with(|s| s.set(true));
}

fn forget_renderer_choice() {
    if RENDERER_SET.with(|s| s.replace(false)) && cfg!(all(target_os = "linux", target_env = "gnu"))
    {
        // SAFETY: Called on the GTK main thread after realize; avoids leaking into child processes.
        unsafe { std::env::remove_var(GSK_RENDERER) };
        tracing::debug!("renderer: GSK_RENDERER removed from the environment (GTK has read it)");
    }
}

pub fn run(options: Options, started: Instant) -> ExitCode {
    let paths = Paths::from_env();
    let files = SettingsFiles::locate(paths.as_ref());
    let (settings, settings_errors) = settings::load(files.as_ref());
    choose_renderer(settings.config.editor.renderer);
    let flags = gio::ApplicationFlags::NON_UNIQUE
        | if cfg!(target_os = "macos") {
            gio::ApplicationFlags::HANDLES_OPEN
        } else {
            gio::ApplicationFlags::empty()
        };
    let app = adw::Application::new(Some(APP_ID), flags);
    let shared = Rc::new(Shared {
        settings: RefCell::new(settings),
        settings_errors,
        files,
        watcher: RefCell::new(None),
        paths,
        options,
        started,
        windows: RefCell::new(Vec::new()),
        failed: Cell::new(false),
    });
    run_all! {
        let s = shared.clone(); app.connect_startup(move |a| startup(a, &s));
        let s = shared.clone(); app.connect_activate(move |a| open_window(a, &s, true));
        app.connect_shutdown(|_| crate::agent::tools::shutdown_render_worker(Duration::from_secs(2)));
        #[cfg(target_os = "macos")] { let s = shared.clone(); app.connect_open(move |a, f, _| open_handed_files(a, &s, f)); }
        #[cfg(unix)] if !shared.options.quits_by_itself() { quit_on_termination_signals(&app, &shared); }
        let status = app.run_with_args(&["lemma"]);
        shared.windows.borrow_mut().clear(); shared.watcher.replace(None);
        crate::recovery::flush(); let _ = std::fs::remove_dir(no_project_dir());
        crate::fsutil::remove_dirs_at_exit();
    }
    if shared.failed.get() {
        ExitCode::FAILURE
    } else {
        status.into()
    }
}

#[cfg(unix)]
fn quit_on_termination_signals(app: &adw::Application, shared: &Rc<Shared>) {
    let (app, weak, ending) = (app.downgrade(), Rc::downgrade(shared), Cell::new(false));
    crate::recovery::connect_termination(move |sig| {
        let wins = weak
            .upgrade()
            .map(|s| s.windows.borrow().clone())
            .unwrap_or_default();
        wins.iter().for_each(crate::recovery::write_now);
        if ending.replace(true) {
            std::process::exit(128 + sig);
        }
        if wins.is_empty()
            && let Some(a) = app.upgrade()
        {
            a.quit();
        }
        wins.into_iter().for_each(|w| w.close_without_asking());
    });
}

fn startup(app: &adw::Application, shared: &Rc<Shared>) {
    perf::mark("gtk_init", shared.started);
    sourceview5::init();
    let cfg = shared.settings.borrow().config.clone();
    run_all! {
        if shared.options.is_scripted() && let Some(s) = gtk::Settings::default() { s.set_gtk_enable_animations(false); }
        if let Some(d) = gtk::gdk::Display::default() { editor::install_css(&d, &cfg.editor); }
        let aw = app.downgrade();
        add_action(app, "open", weak_cb!(shared, |s| if let Some(w) = aw.upgrade().and_then(|a| active_window(&a, &s)) { glib::spawn_future_local(open_with_dialog(w)); }));
        let aw = app.downgrade();
        add_action(app, "quit", weak_cb!(shared, |s| if let Some(a) = aw.upgrade() { let ws = s.windows.borrow().clone(); if ws.is_empty() { a.quit(); } ws.into_iter().for_each(|w| w.window.close()); }));
        set_accels(app, &cfg.keys);
        if !shared.options.is_scripted() && let Some(files) = &shared.files {
            shared.watcher.replace(Some(settings::Watcher::start(files, weak_cb!(shared, |s, f| { glib::spawn_future_local(reload_settings(s, f)); }))));
        }
        app.connect_window_removed(weak_cb!(shared, |s, _a, win| s.windows.borrow_mut().retain(|w| w.window.upcast_ref::<gtk::Window>() != win)));
    }
}

fn open_window(app: &adw::Application, shared: &Rc<Shared>, reopen_last: bool) {
    let first = shared.windows.borrow().first().cloned();
    if let Some(s) = first {
        s.window.present();
        return;
    }
    let restore = restores_session(shared);
    let last = restore
        .then(|| shared.paths.as_ref().and_then(session::read_last))
        .flatten();
    let reopen = last
        .as_ref()
        .filter(|_| reopen_last && shared.options.files.is_empty())
        .and_then(session::reopen_of);
    let wanted = shared
        .options
        .first_file()
        .map(Path::to_path_buf)
        .or_else(|| reopen.as_ref().map(|r| r.root.clone()));
    let is_dir = wanted.as_deref().is_some_and(Path::is_dir);
    let Ok(root) = project_root(wanted.as_deref(), is_dir).inspect_err(|e| {
        eprintln!("lemma: no usable project directory: {e}");
        shared.failed.set(true);
    }) else {
        return;
    };
    let mut settings = shared.settings.borrow().clone();
    if shared.options.quits_by_itself() {
        let mut cfg = (*settings.config).clone();
        cfg.history.enabled = false;
        settings.config = Rc::new(cfg);
    }
    let state = WindowState::new_with_settings(
        app,
        &settings,
        shared.paths.clone(),
        Workspace::new(root),
        shared.options.quits_by_itself(),
    );
    let docs: Vec<FileArg> = if shared.options.files.is_empty() {
        reopen
            .and_then(|r| r.file)
            .map(FileArg::new)
            .into_iter()
            .collect()
    } else {
        shared
            .options
            .files
            .iter()
            .enumerate()
            .filter(|&(i, f)| if i == 0 { !is_dir } else { !f.path.is_dir() })
            .map(|(_, f)| f.clone())
            .collect()
    };
    let size = last.and_then(|l| l.window);
    run_all! {
        if let (Some(sc), Some(ag)) = (&shared.options.agent_scenario, state.agent_controller()) { ag.set_scenario(Some(normalize(sc))); }
        state.set_settings_files(shared.files.clone());
        if is_dir { state.pin_root(); }
        if shared.options.is_scripted() || window::size_overridden() { session::keep_window_size(&state, size); } else { session::remember_window_size(&state, size); }
        if !docs.is_empty() || (restore && session::restore_panes_early(&state)) { state.set_opening(true); }
        perf::mark("window", shared.started); shared.windows.borrow_mut().push(state.clone());
        state.window.connect_realize(|_| forget_renderer_choice()); state.window.present();
        perf::mark("presented", shared.started); perf::watch_first_frame(&state.window, shared.started);
        glib::spawn_future_local(start(state, shared.clone(), docs));
    }
}

fn project_root(file: Option<&Path>, is_dir: bool) -> Result<ProjectRoot, String> {
    let wanted = match file {
        Some(d) if is_dir => Some(normalize(d)),
        Some(f) => {
            let n = normalize(f);
            crate::workspace::detect_project_root(&n).or_else(|| n.parent().map(Path::to_path_buf))
        }
        None => std::env::current_dir().ok(),
    };
    if let Some(dir) = wanted.filter(|d| d.parent().is_some()) {
        if file.is_some() && !dir.exists() {
            let _ = std::fs::create_dir_all(&dir);
        }
        if let Ok(root) = ProjectRoot::new(&dir) {
            return Ok(root);
        }
    }
    let empty = no_project_dir();
    std::fs::create_dir_all(&empty).map_err(|e| format!("{}: {e}", empty.display()))?;
    ProjectRoot::new(&empty).map_err(|e| format!("{}: {e}", empty.display()))
}

async fn start(state: Rc<WindowState>, shared: Rc<Shared>, docs: Vec<FileArg>) {
    let scripted = shared.options.is_scripted();
    let report = |m: &str| {
        if scripted {
            eprintln!("lemma: {m}");
        } else {
            state.toast(m);
        }
    };
    run_all! {
        shared.settings_errors.iter().for_each(|e| report(e));
        key_problems(shared.files.as_ref().map(|f| f.config.as_path()), &state.config.keys).iter().for_each(|e| report(e));
        for e in open_documents(&state, &docs).await { report(&e); if scripted { shared.failed.set(true); } }
        perf::mark("opened", shared.started);
        if restores_session(&shared) && let Err(e) = session::restore(&state).await { report(&e); }
        state.set_opening(false);
        glib::timeout_add_local_once(Duration::from_millis(2000), crate::heap::trim);
        if !scripted {
            let sess = state.session_saves_enabled();
            glib::timeout_add_local_once(Duration::from_secs(10), weak_cb!(&shared, |s| if let Some(p) = s.paths.as_ref() {
                crate::recovery::prune_once(p);
                if sess { let rs: Vec<_> = s.windows.borrow().iter().map(|w| w.workspace.root().path().into()).collect(); session::prune_once(p, &rs); }
            }));
        }
        if let Err(e) = perf::run(&state, shared.started).await { eprintln!("lemma: {e}"); shared.failed.set(true); }
        if scripted && let Err(e) = testmode::run(&state, &shared.options, shared.started).await { eprintln!("lemma: {e}"); shared.failed.set(true); }
    }
}

pub async fn open_documents(state: &Rc<WindowState>, documents: &[FileArg]) -> Vec<String> {
    let mut errors = Vec::new();
    for (i, file) in documents.iter().enumerate() {
        if file
            .path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
            && file.path.is_file()
        {
            crate::references::open_pdf(state, &file.path, None);
            continue;
        }
        let res = if i == 0 {
            state.open_file(&file.path).await
        } else {
            state.open_file_in_background(&file.path).await
        };
        match res {
            Ok(ed) => {
                if let Some(l) = file.line {
                    place_cursor(&ed, l, file.column);
                    session::keep_position(state, &ed);
                }
            }
            Err(e) => {
                if i == 0 && documents.len() > 1 {
                    state.pin_root();
                }
                errors.push(e);
            }
        }
    }
    errors
}

fn place_cursor(editor: &Rc<Editor>, line: u32, column: Option<u32>) {
    let buf = editor.buffer();
    let last = buf.line_count().saturating_sub(1);
    let Some(mut it) =
        buf.iter_at_line(i32::try_from(line.saturating_sub(1)).map_or(last, |l| l.min(last)))
    else {
        return;
    };
    run_all! {
        if let Some(col) = column {
            let mut end = it; if !end.ends_line() { end.forward_to_line_end(); }
            it.set_line_offset(i32::try_from(col.saturating_sub(1)).unwrap_or(i32::MAX).min(end.line_offset()));
        } else { while !it.ends_line() && it.char().is_whitespace() { it.forward_char(); } }
        buf.place_cursor(&it);
        let scroll = |ed: &Rc<Editor>| ed.view().scroll_to_mark(&ed.buffer().get_insert(), 0.0, true, 0.0, 0.3);
        scroll(editor); editor.after_first_frame(scroll);
    }
}

#[cfg(target_os = "macos")]
fn open_handed_files(app: &adw::Application, shared: &Rc<Shared>, files: &[gio::File]) {
    if shared.windows.borrow().is_empty() {
        open_window(app, shared, false);
    }
    let Some(state) = active_window(app, shared) else {
        return;
    };
    state.window.present();
    let paths: Vec<PathBuf> = files.iter().filter_map(gio::File::path).collect();
    glib::spawn_future_local(async move {
        let mut docs = Vec::new();
        for p in paths {
            if p.is_dir() {
                crate::projects::open_folder(&state, &p).await;
            } else {
                docs.push(p);
            }
        }
        let shown = docs.len().saturating_sub(1);
        for (i, p) in docs.iter().enumerate() {
            let r = if i == shown {
                state.open_user_file(p).await
            } else {
                state.open_file_in_background(p).await
            };
            if let Err(e) = r {
                state.toast(&e);
            }
        }
    });
}

async fn open_with_dialog(state: Rc<WindowState>) {
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    let add = |n, ps: &[&str]| {
        let f = gtk::FileFilter::new();
        f.set_name(Some(n));
        ps.iter().for_each(|p| f.add_pattern(p));
        filters.append(&f);
        f
    };
    let tex = add(
        "LaTeX & PDF Documents",
        &[
            "*.tex", "*.sty", "*.cls", "*.bib", "*.ltx", "*.dtx", "*.pdf",
        ],
    );
    add("PDF Documents", &["*.pdf"]);
    add("All Files", &["*"]);
    let d = gtk::FileDialog::new();
    run_all! {
        d.set_title("Open Document"); d.set_modal(true); d.set_filters(Some(&filters));
        d.set_default_filter(Some(&tex)); d.set_initial_folder(Some(&gio::File::for_path(state.workspace.root().path())));
    }
    if let Ok(file) = d.open_future(Some(&state.window)).await {
        match file.path() {
            Some(p) => {
                if let Err(e) = state.open_user_file(&p).await {
                    state.toast(&e);
                }
            }
            None => state.toast("Only local files can be opened"),
        }
    }
}

async fn reload_settings(shared: Rc<Shared>, file: ConfigFile) {
    let Some(files) = shared.files.clone() else {
        return;
    };
    let (reloaded, wins) = (
        settings::reload(&files, file).await,
        shared.windows.borrow().clone(),
    );
    match reloaded {
        Ok(Reloaded::Config(c)) => {
            shared.settings.borrow_mut().config = c.clone();
            let probs = key_problems(Some(&files.config), &c.keys);
            wins.into_iter().for_each(|w| {
                w.set_config(c.clone());
                probs.iter().for_each(|e| w.toast(e));
            });
        }
        Ok(Reloaded::Snippets(sn)) => {
            shared.settings.borrow_mut().snippets = sn.clone();
            wins.into_iter().for_each(|w| w.set_snippets(sn.clone()));
        }
        Ok(Reloaded::Prompts(pr)) => {
            shared.settings.borrow_mut().prompts = pr.clone();
            wins.into_iter().for_each(|w| w.set_prompts(pr.clone()));
        }
        Err(e) => {
            tracing::warn!("{e}");
            wins.into_iter().for_each(|w| w.toast(&e));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_accels_and_descriptions() {
        use lemma_config::Renderer::*;
        run_all! {
            for (r, e, b, w) in [(Cairo, true, None, None), (Auto, true, Some("wayland"), None), (Auto, false, None, Some("cairo")), (Auto, false, Some("wayland"), Some("cairo")), (Auto, false, Some("broadway"), None), (Cairo, false, Some("broadway"), Some("cairo")), (Vulkan, false, None, Some("vulkan")), (Gl, false, Some("x11"), Some("ngl"))] { assert_eq!(renderer_for(r, e, b), w); }
            let all_defs: Vec<_> = DEFAULT_ACCELS.iter().chain(review_ui::ACCELS).flat_map(|(a, ks)| ks.iter().map(move |k| (*a, *k))).collect();
            let mut seen: BTreeMap<String, Vec<&str>> = BTreeMap::new();
            for &(a, k) in &all_defs { assert!(is_valid_action_name(a) && action_info(a).is_some(), "{a}"); seen.entry(k.to_ascii_lowercase()).or_default().push(a); }
            for (k, acts) in &seen { match SHARED_ACCELS.iter().find(|(a, _)| a.to_ascii_lowercase() == *k) { Some((_, o)) => assert_eq!(acts.as_slice(), *o), None => assert_eq!(acts.len(), 1, "{k} -> {acts:?}") } }
            for &(k, o) in SHARED_ACCELS { assert_eq!(seen.get(&k.to_ascii_lowercase()).map(Vec::as_slice), Some(o)); }
            for t in ["<control>l", "<control><shift>backspace", "<control>k", "<shift>f5", "<control><alt>j", "<control><shift>i", "f4", "<shift>f4", "<control>slash", "<control>b", "<control>i"] { assert!(!seen.contains_key(t), "{t}"); }
            for (a, k) in DEFAULT_ACCELS.iter().skip(10).flat_map(|(a, ks)| ks.iter().map(move |k| (*a, *k))) {
                let lo = k.to_ascii_lowercase();
                assert!(lo != "<control>w" && lo != "<control>o" && (a != "win.show-hover" || !lo.contains("<control>k")));
                assert!(["<control>", "<alt>", "<super>"].iter().any(|m| lo.contains(m)) || k.trim_start_matches("<Shift>").starts_with('F'));
            }
            let ctrl = gtk::gdk::ModifierType::CONTROL_MASK;
            assert!([gtk::gdk::Key::n, gtk::gdk::Key::w, gtk::gdk::Key::o].into_iter().all(|k| editor::keys::is_vim_accelerator_key(k, ctrl)));
            assert!(!editor::keys::is_vim_accelerator_key(gtk::gdk::Key::s, ctrl));
            let mut names: Vec<_> = ACTIONS.iter().map(|a| a.name).collect(); names.sort_unstable(); names.dedup();
            assert_eq!(names.len(), ACTIONS.len());
            assert!(ACTIONS.iter().all(|a| is_valid_action_name(a.name) && !a.label.is_empty() && !a.label.ends_with('.')));
            assert_eq!(action_info("win.pdf-search").and_then(|a| a.unavailable).as_deref(), Some("Click into the PDF preview first"));
            assert_eq!(action_info("win.quick-proofread"), None);
            describe_action("win.quick-proofread", "Proofread", ShortcutGroup::Agent, None);
            assert_eq!(action_descriptions().len(), ACTIONS.len() + 1);
            describe_action("win.build", "Compile", ShortcutGroup::BuildPdf, None);
            let all = action_descriptions();
            assert_eq!(all[all.iter().position(|a| a.name == "win.build").unwrap()].label, "Compile");
            assert_eq!((ShortcutGroup::ALL.len(), ShortcutGroup::BuildPdf.title()), (7, "Build and PDF"));
        }
    }
}
