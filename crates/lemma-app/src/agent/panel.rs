//! Agent sidebar pane: transcript, composer, pickers, usage ring, and set-up card.

use super::attach::{self, Attachment};
use super::bridge::ToolRecord;
use super::markdown::{self, Block};
use super::{AgentController, AgentState as AS, PromptBlock, PromptOrigin, SentPrompt, install};
use crate::review_ui;
use crate::ui::{SignalGroup, add_action, icon_button, install_css_once};
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::{Align as A, Orientation as O};
use lemma_agent::{AgentEvent as AE, ConfigOpt, PermOption, StopReason, ToolStatus as TS, Usd};
use lemma_config::AgentBackend as B;
use pango::EllipsizeMode as Ell;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

pub use lemma_agent::OFFERED_MODES;
const MAX_ATTACHMENT: usize = 512 * 1024;
const MAX_FILES: usize = 2000;
pub const MAX_ATTACHMENTS: usize = 20;
const MAX_SUGGESTIONS: usize = 8;
pub const HISTORY_LEN: usize = 50;
const MAX_LOG_LINES: usize = 400;
pub const TRANSCRIPT_MAX_TURNS: usize = 100;
pub const TRANSCRIPT_MAX_BYTES: usize = 8 << 20;
pub const AUTO_FOCUS_GRACE: Duration = Duration::from_millis(500);
const CHUNK_LINES: usize = 16;
const CHUNK_BYTES: usize = 1500;
const CODE_MIN_CHARS: i32 = 20;
const TEXT_EXTS: &str = "tex ltx sty cls bib bst dtx ins cfg def bbx cbx lbx tikz txt md csv dat lua py sh toml yaml yml json mk";

macro_rules! def_types { ($($it:item)*) => { $($it)* }; }
macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let __w = $w; $(__w.$m($($a),*);)* __w }};
}
macro_rules! pack {
    ($b:expr; $($c:expr),+ $(,)?) => {{ let __b = $b; $(__b.append($c);)+ __b }};
}
macro_rules! one_liners {
    ($($it:item)*) => { $($it)* };
}

// ----- public API & internal data types -----

def_types! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum PanelCommand {
        Start, Prompt { blocks: Vec<PromptBlock>, origin: PromptOrigin }, Cancel,
        Permission { request: u64, option_id: Option<String> }, SetMode(String),
        SetConfig { id: String, value: String }, Stop, NewSession, SwitchBackend(B),
    }
    pub type CommandHook = dyn Fn(&PanelCommand) -> bool;
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Entry {
        User { turn: u32, origin: PromptOrigin, heading: String, text: String, attachments: Vec<String>, images: Vec<gdk::Texture> },
        Agent { text: String }, Thought { text: String, done: bool }, Tool(ToolCard),
        Plan(Vec<(String, String)>), Permission(PermissionCard), Notice(String), Error(String),
        Summary { files: usize, hunks: usize },
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ToolCard { pub id: String, pub title: String, pub kind: String, pub status: TS, pub link: Option<ToolLink> }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ToolLink { pub path: PathBuf, pub line: u32, pub hunk: u64, pub label: String, pub added: usize, pub removed: usize, pub extra_hunks: usize, pub preview: Vec<(char, String)> }
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct HunkShape { line: u32, base: std::ops::Range<usize>, cur_len: usize }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct PermissionCard { pub request: u64, pub title: String, pub options: Vec<PermOption>, pub answer: PermissionAnswer }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum PermissionAnswer { Pending, Chosen(String), Cancelled }
    #[derive(Clone)]
    pub struct Panel { inner: Rc<Inner> }
    struct LazyPanel { window: glib::WeakRef<adw::ApplicationWindow>, state: Weak<WindowState>, hook: RefCell<Option<Box<CommandHook>>>, ids: RefCell<Vec<super::SignalId>> }
    enum RowView { Block { widget: BlockWidget, block: Block }, Thought { expander: gtk::Expander, label: gtk::Label, spinner: adw::Spinner, chunks: Chunks }, Other }
    struct BlockWidget { root: gtk::Widget, labels: Vec<gtk::Label>, code: Option<(Chunks, Rc<RefCell<String>>)>, table: Option<Cells> }
    struct Chunks { container: gtk::Box, labels: Vec<(gtk::Label, String)>, make: fn() -> gtk::Label }
    struct Cells { grid: gtk::Grid, rows: Vec<Vec<(gtk::Label, String)>>, panel: Weak<Inner> }
    struct AdapterSpec { name: &'static str, target: &'static str, pkg: Option<&'static str>, missing_note: &'static str, mismatch_note: &'static str, dir: fn(&lemma_config::AgentCfg) -> &Path, cmd_line: fn(&lemma_config::AgentCfg, &lemma_config::Paths) -> String }
    struct Setup { revealer: gtk::Revealer, spinner: adw::Spinner, icon: gtk::Image, title: gtk::Label, message: gtk::Label, install: gtk::Button, retry: gtk::Button, cancel: gtk::Button, start: gtk::Button, log_expander: gtk::Expander, log: gtk::TextView, log_end_mark: gtk::TextMark }
    #[derive(Clone, Debug)]
    struct Suggestion { label: String, detail: String, insert: String }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TokenKind { Command, File }
    enum SetupState { Hidden, Starting, Stopped, Failed { message: String, toolchain: Option<install::ToolchainError>, crashed: bool }, Installing, InstallFailed(String) }
    #[derive(Default)]
    struct BackendState { turn_cost: Cell<Usd>, session_cost: Cell<Usd>, switch_dialog: RefCell<Option<adw::AlertDialog>>, key_dialog: RefCell<Option<adw::AlertDialog>>, key_gen: Cell<u64>, shown: Cell<B>, deferred: Cell<bool>, deferred_to: Cell<Option<B>>, key_wanted: Cell<bool>, syncing: Cell<bool>, relabel_pending: Cell<bool> }
    struct BackendUi { picker: gtk::DropDown, key_row: gtk::Box, key_label: gtk::Label, key_button: gtk::Button, cost_box: gtk::Box, cost_label: gtk::Label, session_cost_label: gtk::Label, st: BackendState }
    #[derive(Default)]
    struct SessData { agent_name: RefCell<String>, session: RefCell<String>, modes: RefCell<Vec<(String, String)>>, mode: RefCell<String>, options: RefCell<Vec<ConfigOpt>>, commands: RefCell<Vec<(String, String)>>, usage: Cell<Option<(u64, u64)>>, updating: Cell<bool> }
    #[derive(Default)]
    struct TrData { stream: RefCell<Option<TranscriptItem>>, dirty: RefCell<Vec<TranscriptItem>>, flush_scheduled: Cell<bool>, tools: RefCell<HashMap<String, TranscriptItem>>, permissions: RefCell<Vec<TranscriptItem>>, plan: RefCell<Option<TranscriptItem>>, summary: RefCell<Option<TranscriptItem>>, trim_note: RefCell<Option<TranscriptItem>>, trimmed: Cell<usize>, known_hunks: RefCell<HashMap<(PathBuf, u64), HunkShape>>, edit_links: RefCell<VecDeque<Option<ToolLink>>>, tool_done_id: Cell<Option<crate::hooks::HookId>>, linked: RefCell<HashSet<String>>, stick: Cell<bool>, scrolling: Cell<bool> }
    #[derive(Default)]
    struct CompData { pending_prompt: RefCell<Option<String>>, history: RefCell<VecDeque<String>>, recalled: Cell<Option<usize>>, recalling: Cell<bool>, preedit: Cell<bool>, attachments: RefCell<Vec<Attachment>>, pending_attachments: RefCell<Vec<Attachment>>, attaching: Cell<u32>, auto_focus: RefCell<Option<(glib::WeakRef<gtk::Widget>, Instant)>>, permission_toast: RefCell<Option<adw::Toast>>, suggestions: RefCell<Vec<Suggestion>>, token: Cell<Option<(i32, TokenKind)>>, files: RefCell<Option<(Instant, Rc<Vec<String>>)>>, files_loading: Cell<bool>, selection_watch: RefCell<SignalGroup> }
    #[derive(Default)]
    struct LifeData { user_stopped: Cell<bool>, starting: Cell<bool>, start_gen: Cell<u64>, session_up: Cell<bool>, header_poll: Cell<bool>, hint_dismissed: Cell<bool>, login_hint_gen: Cell<u64>, login_hint_pending: Cell<bool>, install_cancel: RefCell<Option<gio::Cancellable>>, command_hook: RefCell<Option<Box<CommandHook>>>, signal_ids: RefCell<Vec<super::SignalId>> }
    pub(crate) struct Inner {
        pub(crate) state: Weak<WindowState>, controller: Weak<AgentController>, root: glib::WeakRef<PanelWidget>,
        content: gtk::Box, actions: gio::SimpleActionGroup, running_spinner: adw::Spinner, status: gtk::Label,
        pickers: adw::WrapBox, mode_picker: gtk::DropDown, model_picker: gtk::DropDown, effort_picker: gtk::DropDown,
        usage_button: gtk::MenuButton, usage_context_box: gtk::Box, usage_detail_label: gtk::Label,
        usage_bar: gtk::ProgressBar, usage_cost_badge: gtk::Label, ring: gtk::DrawingArea, ring_label: gtk::Label,
        stop_button: gtk::Button, setup: Setup, hint: gtk::Revealer, hint_label: gtk::Label, bui: BackendUi,
        stack: gtk::Stack, empty_page: adw::StatusPage, store: gio::ListStore, rows: gio::ListStore,
        list: gtk::ListView, scroller: gtk::ScrolledWindow, jump_latest: gtk::Button, streaming_strip: gtk::Revealer,
        streaming_label: gtk::Label, suggest_revealer: gtk::Revealer, suggest_list: gtk::ListBox, chip: gtk::Box,
        chip_label: gtk::Label, attach_box: gtk::FlowBox, prompt: gtk::TextView, placeholder: gtk::Label,
        action_stack: gtk::Stack, send_button: gtk::Button, attach_button: gtk::Button, quick_menu: gio::Menu,
        sess: SessData, tr: TrData, comp: CompData, life: LifeData,
    }
}
use PermissionAnswer as PA;

// ----- lazy installation (zero GTK widgets built at startup while sidebar is hidden) -----

thread_local! {
    static LAZY: RefCell<Vec<LazyPanel>> = const { RefCell::new(Vec::new()) };
}

one_liners! {
    fn get_if_built(state: &WindowState) -> Option<Panel> { let w = state.agent.slot.child().and_downcast::<PanelWidget>()?; Some(Panel { inner: w.imp().inner.borrow().clone()? }) }
    fn ensure_built(state: &Rc<WindowState>) -> Option<Panel> { if let Some(p) = get_if_built(state) { return Some(p); } let ctrl = state.agent_controller().cloned()?; let (hook, ids) = LAZY.with_borrow_mut(|l| { l.retain(|e| e.window.upgrade().is_some()); l.iter().position(|e| e.window.upgrade().as_ref() == Some(&state.window)).map_or((None, Vec::new()), |i| { let e = l.remove(i); (e.hook.into_inner(), e.ids.into_inner()) }) }); for id in ids { ctrl.disconnect(id); } install_css_once("agent-panel", CSS); let inner = Inner::new(state, &ctrl); inner.life.command_hook.replace(hook); state.agent.slot.set_child(Some(&PanelWidget::new(&inner))); if let Some(items) = super::quick::menu_items(state) { inner.quick_menu.remove_all(); inner.quick_menu.append_section(None, &items); } inner.connect(state, &ctrl); Some(Panel { inner }) }
    pub fn get(state: &WindowState) -> Option<Panel> { if let Some(p) = get_if_built(state) { return Some(p); } let rc = LAZY.with_borrow_mut(|l| { l.retain(|e| e.window.upgrade().is_some()); l.iter().find(|e| e.window.upgrade().as_ref() == Some(&state.window)).and_then(|e| e.state.upgrade()) })?; ensure_built(&rc) }
    pub fn backend(state: &WindowState) -> B { get_if_built(state).map_or(state.config.agent.backend, |p| p.inner.backend()) }
    pub fn focus_prompt(state: &Rc<WindowState>) { state.agent.split.set_show_sidebar(true); if let Some(p) = ensure_built(state) { p.inner.focus_best(); } }
    pub(super) fn reconnect_for_root(state: &WindowState) -> bool { if !state.agent.split.shows_sidebar() { return false; } let Some(p) = get(state) else { return false }; if p.inner.life.user_stopped.get() { return false; } p.inner.start(); true }
    pub(super) fn sync_quick_menu(state: &WindowState, items: &gio::Menu) { if let Some(p) = get_if_built(state) { p.inner.quick_menu.remove_all(); p.inner.quick_menu.append_section(None, items); } }
    pub(super) fn forward_command(state: &WindowState, cmd: &PanelCommand) -> bool { if let Some(p) = get_if_built(state) { return p.inner.command(cmd); } LAZY.with_borrow(|l| l.iter().find(|e| e.window.upgrade().as_ref() == Some(&state.window)).is_none_or(|e| e.hook.borrow().as_ref().is_none_or(|h| !h(cmd)))) }
    pub fn is_busy(c: &AgentController) -> bool { c.is_running() || c.bridge().is_preparing() }
    pub fn holds_agent(state: &WindowState) -> bool { (state.agent.split.shows_sidebar() && state.window_focused()) || get_if_built(state).is_some_and(|p| !p.inner.prompt_text().trim().is_empty() || !p.inner.comp.attachments.borrow().is_empty()) }
    pub fn set_command_hook(state: &WindowState, hook: Option<Box<CommandHook>>) { if let Some(p) = get_if_built(state) { p.inner.life.command_hook.replace(hook); } else { LAZY.with_borrow_mut(|l| if let Some(e) = l.iter().find(|e| e.window.upgrade().as_ref() == Some(&state.window)) { e.hook.replace(hook); }); } }
    fn cls<W: IsA<gtk::Widget>>(w: W, cs: &[&str]) -> W { for c in cs { w.add_css_class(c); } w }
    fn hbox(sp: i32, cs: &[&str]) -> gtk::Box { cls(gtk::Box::new(O::Horizontal, sp), cs) }
    fn vbox(sp: i32, cs: &[&str]) -> gtk::Box { cls(gtk::Box::new(O::Vertical, sp), cs) }
    fn lbl(t: &str, cs: &[&str]) -> gtk::Label { set!(cls(gtk::Label::new(Some(t)), cs); set_xalign(0.0)) }
    fn a11y(w: &impl IsA<gtk::Accessible>, s: &str) { w.update_property(&[gtk::accessible::Property::Label(s)]); }
    fn spin14(vis: bool) -> adw::Spinner { set!(adw::Spinner::new(); set_size_request(14, 14), set_valign(A::Center), set_visible(vis)) }
    fn rev(child: &impl IsA<gtk::Widget>, tr: gtk::RevealerTransitionType) -> gtk::Revealer { set!(gtk::Revealer::new(); set_child(Some(child)), set_transition_type(tr)) }
    fn wrapped_label(text: &str, markup: bool) -> gtk::Label { let l = set!(gtk::Label::new(None); set_wrap(true), set_wrap_mode(pango::WrapMode::WordChar), set_xalign(0.0), set_halign(A::Fill), set_hexpand(true), set_selectable(true), set_width_chars(1)); if markup { set_markup(&l, text); } else { l.set_text(&markdown::without_nul(text)); } l }
    fn set_markup(label: &gtk::Label, markup: &str) { debug_assert!(markdown::is_valid_markup(markup), "invalid markup: {markup:?}"); label.set_markup(markup); }
    fn is_heading_markup(m: &str) -> bool { m.starts_with("<span weight=\"bold\"") }
    fn set_cell(l: &gtk::Label, m: &str, hdr: bool) { if hdr { set_markup(l, &format!("<b>{m}</b>")); } else { set_markup(l, m); } }
    fn thought_label() -> gtk::Label { cls(wrapped_label("", false), &["dim-label", "lemma-agent-thought"]) }
    fn mono_lbl(wm: pango::WrapMode, hexp: bool, c: &str) -> gtk::Label { set!(cls(gtk::Label::new(None), &["monospace", c]); set_wrap(true), set_wrap_mode(wm), set_xalign(0.0), set_hexpand(hexp), set_selectable(true), set_width_chars(CODE_MIN_CHARS)) }
    fn code_label() -> gtk::Label { mono_lbl(pango::WrapMode::Char, false, "lemma-md-code-text") }
    fn math_label() -> gtk::Label { mono_lbl(pango::WrapMode::WordChar, true, "lemma-md-math-text") }
    fn connect_links(l: &gtk::Label, p: &Weak<Inner>) { let p = p.clone(); l.connect_activate_link(move |l, u| { if let Some(i) = p.upgrade() { i.open_link(l.upcast_ref(), u); } glib::Propagation::Stop }); }
    fn summary_text(files: usize, hunks: usize) -> String { if hunks == 0 { "No changes left to review".into() } else { format!("{hunks} {} in {files} {} to review", if hunks == 1 { "change" } else { "changes" }, if files == 1 { "file" } else { "files" }) } }
    fn notice_row(icon: &str, text: &str, class: &str) -> gtk::Widget { let img = set!(gtk::Image::from_icon_name(icon); set_valign(A::Start)); pack!(hbox(6, &[class]); &img, &wrapped_label(text, false)).upcast() }
    pub fn is_quiet_tool(title: &str) -> bool { title == "ToolSearch" }
    fn is_edit_tool(title: &str, kind: &str) -> bool { matches!(lemma_tool(title), Some("edit" | "write")) || kind == "edit" }
    pub fn permission_keys(options: &[PermOption]) -> Vec<(char, String)> { [('y', "allow_once"), ('Y', "allow_always"), ('n', "reject_once")].into_iter().filter_map(|(k, kind)| options.iter().find(|o| o.kind == kind).map(|o| (k, o.id.clone()))).collect() }
    pub fn offered_options(options: &[PermOption]) -> Vec<PermOption> { options.iter().filter(|o| !lemma_agent::is_elevating_option(&o.id)).cloned().collect() }
    fn adapter_spec(b: B) -> &'static AdapterSpec { match b { B::Pi => &PI_SPEC, B::Codex => &CODEX_SPEC, _ => &CLAUDE_SPEC } }
    fn backend_labels(cfg: &lemma_config::AgentCfg) -> Vec<String> { B::ALL.iter().map(|b| super::bridge::picker_label(*b, cfg)).collect() }
    fn picker_dd(items: &[&str], tip: &str, max: i32, a11y_l: &str, vis: bool) -> gtk::DropDown { let dd = set!(cls(gtk::DropDown::from_strings(items), &["flat"]); set_tooltip_text(Some(tip)), set_visible(vis), set_factory(Some(&str_factory(Some(max)))), set_list_factory(Some(&str_factory(None)))); a11y(&dd, a11y_l); dd }
    fn group_digits(n: u64) -> String { let d = n.to_string(); let mut out = String::with_capacity(d.len() + d.len() / 3); for (i, c) in d.chars().enumerate() { if i > 0 && (d.len() - i).is_multiple_of(3) { out.push(','); } out.push(c); } out }
    fn split_line(t: &str) -> (&str, Option<u32>) {
        if let Some((p, l)) = t.rsplit_once("#L") && let Ok(n) = l.split('-').next().unwrap_or("").parse() { return (p, Some(n)); }
        if let Some((p, l)) = t.rsplit_once(':') && let Ok(n) = l.parse() { return (p, Some(n)); }
        (t, None)
    }
    pub fn clipboard_has_files(f: &gdk::ContentFormats) -> bool { f.contains_type(gdk::FileList::static_type()) || f.contain_mime_type("text/uri-list") }
    pub fn mime_for(p: &Path) -> &'static str { match p.extension().and_then(|e| e.to_str()) { Some("tex" | "ltx" | "sty" | "cls" | "dtx") => "text/x-tex", Some("bib") => "text/x-bibtex", Some("md") => "text/markdown", _ => "text/plain" } }
    fn descendants(w: &impl IsA<gtk::Widget>) -> Vec<gtk::Widget> { let (mut out, mut st) = (Vec::new(), vec![w.as_ref().clone()]); while let Some(w) = st.pop() { let mut c = w.last_child(); while let Some(ch) = c { c = ch.prev_sibling(); st.push(ch); } out.push(w); } out }
    fn widget_text(w: &gtk::Widget) -> String { descendants(w).into_iter().filter_map(|w| w.downcast::<gtk::Label>().ok()).map(|l| l.text().to_string()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n") }
    pub fn mentions(text: &str) -> Vec<String> { let mut out = Vec::new(); for w in text.split_whitespace() { if let Some(p) = w.strip_prefix('@') { let p = p.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '"', '\'']); if !p.is_empty() && !out.iter().any(|x| x == p) { out.push(p.to_owned()); } } } out }
    pub fn lemma_tool(title: &str) -> Option<&'static str> { let t = ["mcp__lemma__", "mcp.lemma.", "lemma__", "lemma.", "lemma/", "lemma:"].iter().find_map(|p| title.strip_prefix(p))?.trim(); LEMMA_TOOLS.iter().find(|(id, _, _)| *id == t).map(|(id, _, _)| *id) }
    fn chunk_text(text: &str, max_lines: usize, max_bytes: usize) -> Vec<&str> { let (mut parts, mut start, mut off, mut lines, mut bytes) = (Vec::new(), 0, 0, 0, 0); for line in text.split_inclusive('\n') { if lines > 0 && (lines >= max_lines || bytes >= max_bytes) { let p = &text[start..off]; parts.push(p.strip_suffix('\n').unwrap_or(p)); (start, lines, bytes) = (off, 0, 0); } (lines, bytes, off) = (lines + 1, bytes + line.len(), off + line.len()); } parts.push(&text[start..]); parts }
    fn copy_button(source: Rc<RefCell<String>>, a11y_lbl: &str) -> gtk::Button { let copy = set!(icon_button("edit-copy-symbolic", "Copy", &["flat", "circular", "lemma-md-copy"]); set_halign(A::End), set_valign(A::Start)); a11y(&copy, a11y_lbl); let rgen = Rc::new(Cell::new(0u64)); copy.connect_clicked(move |btn| { btn.clipboard().set_text(&source.borrow()); let g = rgen.get().wrapping_add(1); rgen.set(g); set!(btn; set_icon_name("object-select-symbolic"), set_tooltip_text(Some("Copied")), add_css_class("success")); let (w, rg) = (btn.downgrade(), rgen.clone()); glib::timeout_add_local_once(Duration::from_millis(1500), move || if rg.get() == g && let Some(b) = w.upgrade() { set!(&b; set_icon_name("edit-copy-symbolic"), set_tooltip_text(Some("Copy")), remove_css_class("success")); }); }); copy }
    fn adapter_err(s: &AdapterSpec, cfg: Option<&lemma_config::AgentCfg>, found: Option<&str>, wanted: &str) -> String { let place = cfg.map(|c| (s.dir)(c).display().to_string()).unwrap_or_default(); let pkg = s.pkg.map_or_else(|| wanted.to_owned(), |p| format!("{p} {wanted}")); match found { None => format!("Lemma talks to {} through the ACP adapter {pkg}, which is not installed. Install it with npm into {place}{}.", s.target, s.missing_note), Some(f) => format!("{} adapter in {place} is version {f}; Lemma needs {wanted}. Install that version with npm{}.", if s.pkg.is_some() { format!("The {} ACP", s.name) } else { "The ACP".into() }, s.mismatch_note) } }
    pub fn login_hint(backend: B, name: &str, pi_found: bool) -> String { if backend == B::Pi && !pi_found { return "Pi needs a login, and the <tt>pi</tt> command was not found: install it with <tt>npm i -g @earendil-works/pi-coding-agent</tt>, run <tt>pi</tt> once in a terminal to log in, then send your message again.".into(); } let how = match backend { B::Pi => "run <tt>pi</tt> once in a terminal and log in with <tt>/login</tt> (or set up an API key there)", B::Codex => "run <tt>codex login</tt> in a terminal (or set <tt>OPENAI_API_KEY</tt> in <tt>[agent.codex] env</tt>)", B::Grok => "run <tt>grok login</tt> in a terminal", B::Gemini => "run <tt>gemini</tt> once in a terminal and sign in (or set <tt>GEMINI_API_KEY</tt> in <tt>[agent.gemini] env</tt>)", B::OpenCode => "run <tt>opencode auth login</tt> in a terminal", B::Copilot => "run <tt>copilot</tt> once in a terminal and log in with <tt>/login</tt>", _ => "log in to it in a terminal" }; format!("{name} needs a login: {how}, then send your message again.") }
    fn missing_program_text(backend: B, program: &str) -> String { let inst = match (backend, program) { (B::Codex, "codex") => "Lemma runs Codex through its ACP adapter with your own codex, which was not found on PATH, in ~/.local/bin or in mise's installs. Install the Codex CLI (for example `npm i -g @openai/codex`) and log in with `codex login`", (B::Grok, "grok") => "Grok Build (grok) was not found on PATH, in ~/.local/bin or in mise's installs. Install it and log in with `grok login`", (B::Gemini, "gemini") => "Gemini CLI (gemini) was not found on PATH, in ~/.local/bin or in mise's installs. Install it (for example `npm i -g @google/gemini-cli`) and sign in once", (B::OpenCode, "opencode") => "OpenCode (opencode) was not found on PATH, in ~/.local/bin, ~/.opencode/bin or in mise's installs. Install it and log in with `opencode auth login`", (B::Copilot, "copilot") => "The GitHub Copilot CLI (copilot) was not found on PATH, in ~/.local/bin or in mise's installs. Install it (for example `npm i -g @github/copilot`) and log in once", _ => return format!("The command {program} from [agent.{}] in config.toml was not found or is not an executable file.", backend.as_str()) }; format!("{inst}, or set its path in config.toml:\n\n[agent.{}]\ncommand = \"/path/to/{program}\"", backend.as_str()) }
    fn alert_dlg(heading: &str, body: &str, def: &str, act: (&str, &str), app: adw::ResponseAppearance, extra: Option<&gtk::Widget>) -> adw::AlertDialog { let dlg = set!(adw::AlertDialog::new(Some(heading), Some(body)); set_close_response("cancel"), set_default_response(Some(def))); if let Some(w) = extra { dlg.set_extra_child(Some(w)); } dlg.add_responses(&[("cancel", "_Cancel"), act]); dlg.set_response_appearance(act.0, app); dlg }
    fn str_factory(max_chars: Option<i32>) -> gtk::SignalListItemFactory { let f = gtk::SignalListItemFactory::new(); f.connect_setup(move |_, o| if let Some(i) = o.downcast_ref::<gtk::ListItem>() { let l = lbl("", &[]); match max_chars { Some(m) => { set!(&l; set_ellipsize(Ell::End), set_max_width_chars(m)); } None => l.set_hexpand(true) } i.set_child(Some(&l)); }); f.connect_bind(|_, o| if let Some(i) = o.downcast_ref::<gtk::ListItem>() && let (Some(l), Some(t)) = (i.child().and_downcast::<gtk::Label>(), i.item().and_downcast::<gtk::StringObject>()) { l.set_text(&t.string()); }); f }
    fn fill_picker(p: &gtk::DropDown, vals: &[(String, String)], cur: &str) { if vals.is_empty() { p.set_visible(false); return; } let same = p.model().and_downcast::<gtk::StringList>().is_some_and(|m| m.n_items() as usize == vals.len() && (0..m.n_items()).all(|i| m.string(i).as_deref() == Some(vals[i as usize].1.as_str()))); if !same { let names: Vec<&str> = vals.iter().map(|(_, n)| n.as_str()).collect(); p.set_model(Some(&gtk::StringList::new(&names))); } set!(p; set_selected(vals.iter().position(|(id, _)| id == cur).map_or(gtk::INVALID_LIST_POSITION, |i| i as u32)), set_visible(true)); }
    fn attachment_chip(att: &Attachment) -> (gtk::Box, gtk::Button) { let icon = match &att.thumbnail { Some(t) => cls(gtk::Image::from_paintable(Some(t)), &["lemma-agent-attachment-preview"]), None => gtk::Image::from_icon_name(att.icon_name()) }; icon.set_pixel_size(24); let label = set!(lbl(&att.name, &[]); set_ellipsize(Ell::Middle), set_max_width_chars(20)); let rem = set!(icon_button("window-close-symbolic", "Remove", &["flat", "circular"]); set_valign(A::Center)); a11y(&rem, &format!("Remove {}", att.name)); let chip = set!(pack!(hbox(4, &["lemma-agent-attachment"]); &icon, &label, &rem); set_tooltip_text(Some(&format!("{}\n{}", att.name, att.detail)))); (chip, rem) }
    pub fn match_files(files: &[String], query: &str) -> Vec<String> { #[cfg(windows)] let query = &query.replace('\\', "/"); if query.is_empty() { let mut f: Vec<&String> = files.iter().collect(); f.sort_by(|a, b| (!a.ends_with(".tex")).cmp(&(!b.ends_with(".tex"))).then_with(|| a.matches('/').count().cmp(&b.matches('/').count())).then_with(|| a.cmp(b))); return f.into_iter().take(MAX_SUGGESTIONS).cloned().collect(); } frizbee::Matcher::new(query, &frizbee::Config::default()).match_list(files).into_iter().take(MAX_SUGGESTIONS).filter_map(|m| files.get(m.index as usize).cloned()).collect() }
    fn add_actions(state: &Rc<WindowState>) { add_action(&state.window, "agent-focus", weak_cb!(state, |s| focus_prompt(&s))); add_action(&state.window, "agent-stop", weak_cb!(state, |s| { let Some(c) = s.agent_controller().cloned() else { return }; if !forward_command(&s, &PanelCommand::Cancel) || !is_busy(&c) { return; } let prep = !c.is_running(); c.cancel(); if prep && let Some(p) = get_if_built(&s) { p.inner.restore_pending_prompt(); p.inner.refresh_header(); s.toast("Stopped: the prompt was not sent"); } })); crate::app::set_default_accels(state, &[("win.agent-focus", &["<Control>l"]), ("win.agent-stop", &["<Control><Shift>BackSpace"])]); }
    fn build_backend_ui() -> BackendUi { let def = backend_labels(&lemma_config::AgentCfg::default()); let refs: Vec<&str> = def.iter().map(String::as_str).collect(); let picker = set!(picker_dd(&refs, "Agent", 14, "Agent backend", true); set_valign(A::Center)); let key_label = set!(lbl("", &["caption"]); set_hexpand(true), set_ellipsize(Ell::End)); let key_button = set!(cls(gtk::Button::with_label("Set API key…"), &["flat", "caption"]); set_valign(A::Center)); let key_row = set!(pack!(hbox(6, &["lemma-agent-key"]); &gtk::Image::from_icon_name("dialog-password-symbolic"), &key_label, &key_button); set_visible(false)); let mk_cost = |vis| set!(cls(gtk::Label::new(None), &["numeric"]); set_xalign(1.0), set_hexpand(true), set_visible(vis)); let (cost_label, session_cost_label) = (mk_cost(false), mk_cost(true)); let cost_box = set!(pack!(vbox(4, &[]); &lbl("Estimated Cost", &["caption-heading", "dim-label"]), &pack!(hbox(8, &[]); &lbl("This turn", &["dim-label"]), &cost_label), &pack!(hbox(8, &[]); &lbl("This session", &["dim-label"]), &session_cost_label), &lbl("Estimated from list prices", &["caption", "dim-label"])); set_visible(false)); BackendUi { picker, key_row, key_label, key_button, cost_box, cost_label, session_cost_label, st: BackendState::default() } }
    fn build_setup() -> Setup {
        let (spinner, icon) = (set!(adw::Spinner::new(); set_visible(false)), set!(gtk::Image::new(); set_visible(false)));
        let title = set!(lbl("", &["heading"]); set_wrap(true), set_hexpand(true));
        let message = set!(lbl("", &[]); set_wrap(true), set_wrap_mode(pango::WrapMode::WordChar), set_selectable(true), set_width_chars(1));
        let btn = |l, c: Option<&str>, a: Option<&str>| {
            let b = set!(gtk::Button::with_mnemonic(l); set_visible(false));
            if let Some(c) = c { b.add_css_class(c); }
            if let Some(a) = a { b.set_action_name(Some(a)); }
            b
        };
        let (install, retry, cancel, start) = (btn("_Install Adapter", Some("suggested-action"), None), btn("_Retry", None, Some("agentpanel.start")), btn("_Cancel", None, None), btn("_Start Claude", Some("suggested-action"), Some("agentpanel.start")));
        let log = set!(gtk::TextView::new(); set_editable(false), set_cursor_visible(false), set_monospace(true), set_wrap_mode(gtk::WrapMode::Char));
        let lb = log.buffer(); let log_end_mark = lb.create_mark(Some("end"), &lb.end_iter(), false);
        let ls = set!(gtk::ScrolledWindow::new(); set_child(Some(&log)), set_min_content_height(80), set_max_content_height(160), set_propagate_natural_height(true), set_hscrollbar_policy(gtk::PolicyType::Never));
        let log_expander = set!(gtk::Expander::new(Some("Output")); set_child(Some(&ls)), set_visible(false));
        let card = pack!(vbox(6, &["lemma-agent-setup"]); &pack!(hbox(8, &[]); &spinner, &icon, &title), &message, &pack!(hbox(6, &[]); &install, &start, &retry, &cancel), &log_expander);
        Setup { revealer: rev(&card, gtk::RevealerTransitionType::SlideDown), spinner, icon, title, message, install, retry, cancel, start, log_expander, log, log_end_mark }
    }
}

pub fn install(state: &Rc<WindowState>) {
    let Some(ctrl) = state.agent_controller().cloned() else {
        tracing::warn!("agent panel: no controller");
        return;
    };
    let ids = vec![
        ctrl.connect_event(weak_cb!(state, |s, ev| if get_if_built(&s).is_none()
            && let Some(p) = ensure_built(&s)
        {
            p.inner.on_event(ev);
        })),
        ctrl.connect_state_changed(weak_cb!(state, |s, st| if get_if_built(&s).is_none()
            && let Some(p) = ensure_built(&s)
        {
            p.inner.on_state(st);
        })),
        ctrl.connect_prompt(weak_cb!(state, |s, pr| if get_if_built(&s).is_none()
            && let Some(p) = ensure_built(&s)
        {
            p.inner.on_prompt(pr);
        })),
    ];
    LAZY.with_borrow_mut(|l| {
        l.retain(|e| e.window.upgrade().is_some());
        l.push(LazyPanel {
            window: state.window.downgrade(),
            state: Rc::downgrade(state),
            hook: RefCell::default(),
            ids: RefCell::new(ids),
        });
    });
    state
        .agent
        .split
        .connect_show_sidebar_notify(weak_cb!(state, |s, sp| {
            if sp.shows_sidebar() {
                if let Some(p) = ensure_built(&s) {
                    p.inner.on_shown();
                }
            } else if let Some(p) = get_if_built(&s) {
                p.inner.comp.selection_watch.borrow_mut().clear();
            }
        }));
    add_actions(state);
    if state.agent.split.shows_sidebar()
        && let Some(p) = ensure_built(state)
    {
        p.inner.on_shown();
    }
}

pub fn send_prompt(
    state: &Rc<WindowState>,
    blocks: Vec<PromptBlock>,
    origin: PromptOrigin,
) -> bool {
    if let Some(ed) = state.active_editor() {
        let p = ed.document().path().to_path_buf();
        if !p.starts_with(state.workspace.root().path()) {
            state.offer_switch_project_for_file(&p);
        }
    }
    let Some(ctrl) = state.agent_controller().cloned() else {
        return false;
    };
    if is_busy(&ctrl) {
        state.toast(&format!(
            "{} is still working on the last request; wait for it or press Stop",
            super::bridge::agent_label(backend(state), &state.config.agent)
        ));
        return false;
    }
    let panel = ensure_built(state);
    if let Some(p) = &panel {
        p.inner.life.user_stopped.set(false);
        if !p.inner.command(&PanelCommand::Prompt {
            blocks: blocks.clone(),
            origin: origin.clone(),
        }) {
            return true;
        }
    }
    ctrl.prompt(blocks, origin);
    if let Some(p) = panel {
        p.inner.refresh_header();
    }
    true
}

macro_rules! panel_api {
    ($s:ident; $(clone $m:ident -> $t:ty : $($f:ident).+;)* $(call $cm:ident($($a:ident: $at:ty),*) -> $ct:ty : $body:expr;)*) => {
        impl Panel {
            $(pub fn $m(&self) -> $t { self.inner.$($f).+.clone() })*
            $(pub fn $cm(&self $(, $a: $at)*) -> $ct { let $s = &self.inner; $body })*
        }
    };
}

panel_api! {
    s;
    clone mode_picker -> gtk::DropDown : mode_picker;
    clone model_picker -> gtk::DropDown : model_picker;
    clone effort_picker -> gtk::DropDown : effort_picker;
    clone usage_ring -> gtk::DrawingArea : ring;
    clone stop_button -> gtk::Button : stop_button;
    clone send_button -> gtk::Button : send_button;
    clone prompt_view -> gtk::TextView : prompt;
    clone attach_button -> gtk::Button : attach_button;
    clone install_button -> gtk::Button : setup.install;
    clone retry_button -> gtk::Button : setup.retry;
    clone backend_picker -> gtk::DropDown : bui.picker;
    clone key_button -> gtk::Button : bui.key_button;
    clone quick_menu -> gio::Menu : quick_menu;
    clone actions -> gio::SimpleActionGroup : actions;
    call widget() -> gtk::Widget : s.root.upgrade().map_or_else(|| s.content.clone().upcast(), |w| w.upcast());
    call entries() -> Vec<Entry> : s.items().into_iter().map(|i| i.entry()).collect();
    call flush() -> () : s.flush();
    call key_pressed(k: gtk::gdk::Key, st: gtk::gdk::ModifierType) -> glib::Propagation : s.key_pressed(k, st);
    call prompt_key(k: gtk::gdk::Key, st: gtk::gdk::ModifierType) -> glib::Propagation : s.prompt_key(k, st);
    call answer_permission(req: u64, opt: Option<String>) -> () : s.resolve_permission(req, opt, true);
    call activate_tool(id: &str) -> () : s.activate_tool(id);
    call usage() -> Option<(u64, u64)> : s.sess.usage.get();
    call status_text() -> String : s.status.text().to_string();
    call send() -> () : s.send_from_box();
    call suggestions() -> Vec<String> : s.comp.suggestions.borrow().iter().map(|x| x.label.clone()).collect();
    call attachments() -> Vec<(String, String)> : s.comp.attachments.borrow().iter().map(|a| (a.name.clone(), a.detail.clone())).collect();
    call is_attaching() -> bool : s.comp.attaching.get() > 0;
    call attach_files(files: Vec<gio::File>) -> () : s.attach_files(files);
    call remove_attachment(index: usize) -> () : s.remove_attachment(index);
    call selection_chip() -> Option<String> : s.chip.is_visible().then(|| s.chip_label.text().to_string());
    call setup() -> Option<(String, String)> : s.setup.revealer.reveals_child().then(|| (s.setup.title.text().into(), s.setup.message.text().into()));
    call install_log() -> String : { let b = s.setup.log.buffer(); b.text(&b.start_iter(), &b.end_iter(), false).into() };
    call installing() -> bool : s.life.install_cancel.borrow().is_some();
    call key_status() -> Option<String> : s.bui.key_row.is_visible().then(|| s.bui.key_label.text().into());
    call key_dialog() -> Option<adw::AlertDialog> : s.bui.st.key_dialog.borrow().clone();
    call switch_dialog() -> Option<adw::AlertDialog> : s.bui.st.switch_dialog.borrow().clone();
    call cost() -> Option<(String, String)> : s.bui.cost_label.get_visible().then(|| (s.bui.cost_label.text().into(), s.bui.cost_label.tooltip_text().unwrap_or_default().into()));
    call command(cmd: &PanelCommand) -> bool : s.command(cmd);
    call scroll_to_end() -> () : s.scroll_to_end();
    call permission_buttons(request: u64) -> Vec<gtk::Button> : { let name = format!("permission-{request}"); descendants(&s.list).into_iter().filter_map(|w| w.downcast::<gtk::Button>().ok()).filter(|b| b.widget_name() == name).collect() };
    call update_hint() -> Option<String> : { let dl = Instant::now() + Duration::from_millis(500); let ctx = glib::MainContext::default(); while s.life.login_hint_pending.get() && Instant::now() < dl { ctx.iteration(true); } s.hint.reveals_child().then(|| s.hint_label.text().into()) };
    call row_texts() -> Vec<String> : { let mut rows: Vec<_> = descendants(&s.list).into_iter().filter_map(|w| w.downcast::<TranscriptRow>().ok()).filter_map(|row| { let it = row.imp().item.borrow().clone()?; Some((s.position_of(&it.owner()?)?, s.row_pos(&it)?, widget_text(row.upcast_ref()))) }).collect(); rows.sort_by_key(|(p, r, _)| (*p, *r)); rows.dedup_by_key(|(_, r, _)| *r); let mut out: Vec<(u32, String)> = Vec::new(); for (pos, _, text) in rows { match out.last_mut() { Some((p, j)) if *p == pos => if !text.is_empty() { if !j.is_empty() { j.push('\n'); } j.push_str(&text); }, _ => out.push((pos, text)) } } out.into_iter().map(|(_, t)| t).collect() };
}

// ----- GObject models & bins -----

macro_rules! gobj_model {
    ($mod:ident, $vis:vis $ty:ident, $gname:literal, $def:expr, { $($fv:vis $fn:ident: $ft:ty),* $(,)? }) => {
        mod $mod {
            use super::*;
            pub struct $ty { $($fv $fn: $ft),* }
            impl Default for $ty { fn default() -> Self { $def } }
            #[glib::object_subclass]
            impl ObjectSubclass for $ty { const NAME: &'static str = $gname; type Type = super::$ty; }
            impl ObjectImpl for $ty {}
        }
        glib::wrapper! { $vis struct $ty(ObjectSubclass<$mod::$ty>); }
    };
}

macro_rules! gobj_bin {
    ($mod:ident, $ty:ident, $gname:literal, { $($fn:ident: $ft:ty),* $(,)? } $($disp:item)?) => {
        mod $mod {
            use super::*;
            #[derive(Default)]
            pub struct $ty { $(pub(in crate::agent::panel) $fn: $ft),* }
            #[glib::object_subclass]
            impl ObjectSubclass for $ty { const NAME: &'static str = $gname; type Type = super::$ty; type ParentType = adw::Bin; }
            impl ObjectImpl for $ty { $($disp)? }
            impl WidgetImpl for $ty {}
            impl BinImpl for $ty {}
        }
        glib::wrapper! {
            pub struct $ty(ObjectSubclass<$mod::$ty>)
                @extends adw::Bin, gtk::Widget,
                @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
        }
    };
}

gobj_model!(item_imp, pub TranscriptItem, "LemmaTranscriptItem",
    Self { entry: RefCell::new(Entry::Notice(String::new())), dirty: Cell::new(false), rows: RefCell::default(), markdown: RefCell::default() },
    { pub entry: RefCell<Entry>, pub dirty: Cell<bool>, pub(crate) rows: RefCell<Vec<RowItem>>, pub markdown: RefCell<Option<markdown::Incremental>> });
gobj_model!(row_item_imp, pub RowItem, "LemmaTranscriptRowItem",
    Self { owner: glib::WeakRef::new(), block: RefCell::default(), observer: RefCell::default() },
    { pub(crate) owner: glib::WeakRef<TranscriptItem>, pub(crate) block: RefCell<Option<Block>>, pub(crate) observer: RefCell<Option<Rc<dyn Fn()>>> });
gobj_bin!(widget_imp, PanelWidget, "LemmaAgentPanel", { inner: RefCell<Option<Rc<Inner>>> }
    fn dispose(&self) { if let Some(i) = self.inner.take() { i.dispose(); } });
gobj_bin!(row_imp, TranscriptRow, "LemmaTranscriptRow", { item: RefCell<Option<RowItem>>, view: RefCell<Option<RowView>>, panel: RefCell<Weak<Inner>> });

impl TranscriptItem {
    one_liners! {
        fn new(e: Entry) -> Self { let i: Self = glib::Object::new(); i.imp().entry.replace(e); i }
        pub fn entry(&self) -> Entry { self.imp().entry.borrow().clone() }
        fn with_entry<R>(&self, f: impl FnOnce(&Entry) -> R) -> R { f(&self.imp().entry.borrow()) }
        fn with_entry_mut<R>(&self, f: impl FnOnce(&mut Entry) -> R) -> R { f(&mut self.imp().entry.borrow_mut()) }
        fn is_agent(&self) -> bool { matches!(*self.imp().entry.borrow(), Entry::Agent { .. }) }
        fn notify_changed(&self) { for r in self.imp().rows.borrow().clone() { r.notify_changed(); } }
        fn weight(&self) -> usize { 200 + match &*self.imp().entry.borrow() { Entry::User { heading, text, attachments, images, .. } => heading.len() + text.len() + attachments.iter().map(String::len).sum::<usize>() + images.iter().map(|t| usize::try_from(t.width()).unwrap_or(0) * usize::try_from(t.height()).unwrap_or(0) * 4).sum::<usize>(), Entry::Agent { text } => 2 * text.len(), Entry::Thought { text, .. } | Entry::Notice(text) | Entry::Error(text) => text.len(), Entry::Tool(c) => c.id.len() + c.title.len() + c.kind.len(), Entry::Plan(s) => s.iter().map(|(a, b)| a.len() + b.len()).sum(), Entry::Permission(c) => c.title.len() + c.options.iter().map(|o| o.id.len() + o.name.len()).sum::<usize>(), Entry::Summary { .. } => 0 } }
    }
}

impl RowItem {
    one_liners! {
        fn new(owner: &TranscriptItem, block: Option<Block>) -> Self { let r: Self = glib::Object::new(); r.imp().owner.set(Some(owner)); r.imp().block.replace(block); r }
        fn owner(&self) -> Option<TranscriptItem> { self.imp().owner.upgrade() }
        fn set_block(&self, block: Block) { if self.imp().block.borrow().as_ref() != Some(&block) { self.imp().block.replace(Some(block)); self.notify_changed(); } }
        fn notify_changed(&self) { if let Some(f) = self.imp().observer.borrow().clone() { f(); } }
    }
}

impl PanelWidget {
    one_liners! {
        fn new(inner: &Rc<Inner>) -> Self { let w: Self = set!(cls(glib::Object::new::<Self>(), &["lemma-agent-panel"]); set_child(Some(&inner.content))); w.imp().inner.replace(Some(inner.clone())); inner.root.set(Some(&w)); w.insert_action_group("agentpanel", Some(&inner.actions)); let keys = set!(gtk::EventControllerKey::new(); set_propagation_phase(gtk::PropagationPhase::Capture)); let weak = Rc::downgrade(inner); keys.connect_key_pressed(move |_, k, _, s| weak.upgrade().map_or(glib::Propagation::Proceed, |i| i.key_pressed(k, s))); w.add_controller(keys); w }
    }
}

// ----- transcript row rendering -----

impl Chunks {
    one_liners! {
        fn new(make: fn() -> gtk::Label) -> Self { Self { container: vbox(0, &[]), labels: Vec::new(), make } }
        fn set_text(&mut self, text: &str) { let parts = chunk_text(text, CHUNK_LINES, CHUNK_BYTES); for (i, part) in parts.iter().enumerate() { if let Some((l, shown)) = self.labels.get_mut(i) { if shown != part { l.set_text(part); *shown = (*part).to_owned(); } } else { let l = set!((self.make)(); set_text(part)); self.container.append(&l); self.labels.push((l, (*part).to_owned())); } } while self.labels.len() > parts.len() { if let Some((l, _)) = self.labels.pop() { self.container.remove(&l); } } }
    }
}

impl Cells {
    one_liners! {
        fn new(panel: &Weak<Inner>) -> Self { Self { grid: set!(cls(gtk::Grid::new(), &["lemma-md-table"]); set_halign(A::Start), set_valign(A::Start)), rows: Vec::new(), panel: panel.clone() } }
    }
    fn set(&mut self, header: &[String], rows: &[Vec<String>]) {
        let mut count = 0;
        for (r, cells) in std::iter::once(header)
            .chain(rows.iter().map(Vec::as_slice))
            .enumerate()
        {
            count = r + 1;
            if self.rows.len() == r {
                self.rows.push(Vec::new());
            }
            let shown = &mut self.rows[r];
            for (c, m) in cells.iter().enumerate() {
                if let Some((l, old)) = shown.get_mut(c) {
                    if old != m {
                        set_cell(l, m, r == 0);
                        old.clone_from(m);
                    }
                } else {
                    let cs = if r == 0 {
                        "lemma-md-table-head"
                    } else {
                        "lemma-md-table-cell"
                    };
                    let l = set!(cls(gtk::Label::new(None), &[cs]); set_wrap(true), set_wrap_mode(pango::WrapMode::WordChar), set_xalign(0.0), set_selectable(true));
                    set_cell(&l, m, r == 0);
                    connect_links(&l, &self.panel);
                    self.grid.attach(&l, c as i32, r as i32, 1, 1);
                    shown.push((l, m.clone()));
                }
            }
            for (l, _) in shown.drain(cells.len()..) {
                self.grid.remove(&l);
            }
        }
        for row in self.rows.drain(count..) {
            for (l, _) in row {
                self.grid.remove(&l);
            }
        }
    }
}

impl TranscriptRow {
    one_liners! {
        fn new(panel: Weak<Inner>) -> Self { let r: Self = cls(glib::Object::new(), &["lemma-agent-row"]); r.imp().panel.replace(panel); r }
        fn unbind(&self) { if let Some(it) = self.imp().item.take() { it.imp().observer.replace(None); } }
        fn bind(&self, item: &RowItem) { self.unbind(); self.imp().item.replace(Some(item.clone())); let w = self.downgrade(); item.imp().observer.replace(Some(Rc::new(move || if let Some(r) = w.upgrade() { r.update(); }))); self.imp().view.replace(None); if item.imp().block.borrow().is_some() { self.add_css_class("lemma-agent-message"); } else { self.remove_css_class("lemma-agent-message"); } self.update(); }
    }
    fn update(&self) {
        let Some(item) = self.imp().item.borrow().clone() else {
            return;
        };
        let (panel, mut view) = (
            self.imp().panel.borrow().clone(),
            self.imp().view.borrow_mut(),
        );
        if let Some(block) = item.imp().block.borrow().as_ref() {
            if let Some(RowView::Block {
                widget,
                block: shown,
            }) = view.as_mut()
            {
                if *shown == *block {
                    return;
                }
                if update_block_widget(widget, shown, block) {
                    *shown = block.clone();
                    return;
                }
            }
            let widget = block_widget(block, &panel);
            self.set_child(Some(&widget.root));
            *view = Some(RowView::Block {
                widget,
                block: block.clone(),
            });
            return;
        }
        let Some(owner) = item.owner() else { return };
        match (&*owner.imp().entry.borrow(), view.as_mut()) {
            (
                Entry::Thought { text, done },
                Some(RowView::Thought {
                    expander,
                    label,
                    spinner,
                    chunks,
                }),
            ) => {
                label.set_text(if *done { "Thought" } else { "Thinking…" });
                spinner.set_visible(!*done);
                if expander.is_expanded() {
                    chunks.set_text(text.trim());
                }
            }
            (Entry::Thought { done, .. }, _) => {
                let (chunks, spinner) = (Chunks::new(thought_label), spin14(!*done));
                let label = lbl(if *done { "Thought" } else { "Thinking…" }, &["dim-label"]);
                let exp = set!(cls(gtk::Expander::new(None), &["lemma-agent-thought-expander"]); set_label_widget(Some(&pack!(hbox(6, &[]); &spinner, &label))), set_child(Some(&chunks.container)));
                let w = self.downgrade();
                exp.connect_expanded_notify(move |_| {
                    if let Some(r) = w.upgrade() {
                        r.update();
                    }
                });
                self.set_child(Some(&exp));
                *view = Some(RowView::Thought {
                    expander: exp,
                    label,
                    spinner,
                    chunks,
                });
            }
            (entry, _) => {
                self.set_child(Some(&build_row(entry, &panel)));
                *view = Some(RowView::Other);
            }
        }
    }
}

fn update_block_widget(w: &mut BlockWidget, old: &Block, new: &Block) -> bool {
    match (old, new) {
        (Block::Markup(_), Block::Markup(m)) => {
            set_markup(&w.labels[0], m);
            if is_heading_markup(m) {
                w.labels[0].add_css_class("lemma-md-heading");
            } else {
                w.labels[0].remove_css_class("lemma-md-heading");
            }
            true
        }
        (Block::Quote(_), Block::Quote(m)) => {
            set_markup(&w.labels[0], m);
            true
        }
        (Block::Code { .. }, Block::Code { lang, text }) => {
            set!(&w.labels[0]; set_text(lang.as_deref().unwrap_or("")), set_visible(lang.is_some()));
            if let Some((ch, full)) = w.code.as_mut() {
                ch.set_text(text);
                full.replace(text.clone());
            }
            true
        }
        (Block::DisplayMath(_), Block::DisplayMath(t)) => {
            if let Some((ch, full)) = w.code.as_mut() {
                ch.set_text(t);
                full.replace(t.clone());
            }
            true
        }
        (
            Block::Item { depth: d0, .. },
            Block::Item {
                depth,
                marker,
                markup,
            },
        ) if d0 == depth => {
            w.labels[0].set_text(marker);
            set_markup(&w.labels[1], markup);
            true
        }
        (Block::Table { header: h0, .. }, Block::Table { header, rows })
            if h0.len() == header.len() =>
        {
            w.table.as_mut().is_some_and(|c| {
                c.set(header, rows);
                true
            })
        }
        _ => false,
    }
}

fn block_widget(block: &Block, panel: &Weak<Inner>) -> BlockWidget {
    let mk = |root, labels, code, table| BlockWidget {
        root,
        labels,
        code,
        table,
    };
    match block {
        Block::Markup(m) => {
            let l = wrapped_label(m, true);
            if is_heading_markup(m) {
                l.add_css_class("lemma-md-heading");
            }
            connect_links(&l, panel);
            mk(l.clone().upcast(), vec![l], None, None)
        }
        Block::Quote(m) => {
            let l = wrapped_label(m, true);
            connect_links(&l, panel);
            mk(
                pack!(vbox(0, &["lemma-md-quote"]); &l).upcast(),
                vec![l],
                None,
                None,
            )
        }
        Block::Item {
            depth,
            marker,
            markup,
        } => {
            let bullet = set!(cls(gtk::Label::new(Some(marker)), &["lemma-md-marker"]); set_valign(A::Start), set_xalign(1.0), set_width_chars(2));
            let l = wrapped_label(markup, true);
            connect_links(&l, panel);
            let row = set!(pack!(hbox(6, &[]); &bullet, &l); set_margin_start(i32::from(*depth) * 16 + 4));
            mk(row.upcast(), vec![bullet, l], None, None)
        }
        Block::Code { lang, text } => {
            let ll = set!(lbl(lang.as_deref().unwrap_or(""), &["dim-label", "caption"]); set_visible(lang.is_some()));
            let (mut ch, full) = (Chunks::new(code_label), Rc::new(RefCell::new(text.clone())));
            ch.set_text(text);
            let copy = set!(copy_button(full.clone(), "Copy code"); set_hexpand(true));
            let card =
                pack!(vbox(2, &["lemma-md-code"]); &pack!(hbox(4, &[]); &ll, &copy), &ch.container);
            mk(card.upcast(), vec![ll], Some((ch, full)), None)
        }
        Block::DisplayMath(text) => {
            let (mut ch, full) = (Chunks::new(math_label), Rc::new(RefCell::new(text.clone())));
            ch.container.set_hexpand(true);
            ch.set_text(text);
            let card = pack!(hbox(6, &["lemma-md-math"]); &ch.container, &copy_button(full.clone(), "Copy math"));
            mk(card.upcast(), Vec::new(), Some((ch, full)), None)
        }
        Block::Table { header, rows } => {
            let mut cells = Cells::new(panel);
            cells.set(header, rows);
            let sc = set!(cls(gtk::ScrolledWindow::new(), &["lemma-md-table-scroll"]); set_child(Some(&cells.grid)), set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never), set_propagate_natural_height(true));
            mk(sc.upcast(), Vec::new(), None, Some(cells))
        }
        Block::Rule => mk(
            gtk::Separator::new(O::Horizontal).upcast(),
            Vec::new(),
            None,
            None,
        ),
    }
}

fn build_row(entry: &Entry, panel: &Weak<Inner>) -> gtk::Widget {
    match entry {
        Entry::User {
            origin,
            heading,
            text,
            attachments,
            images,
            ..
        } => {
            let card = pack!(vbox(3, &["lemma-agent-user"]); &lbl(heading, &["caption-heading", "dim-label"]));
            let collapsed = |t: &str, body: &str| set!(gtk::Expander::new(Some(t)); set_child(Some(&cls(wrapped_label(body, false), &["dim-label"]))));
            match origin {
                PromptOrigin::Panel if text.is_empty() => {}
                PromptOrigin::Panel => card.append(&wrapped_label(text, false)),
                PromptOrigin::Inline { .. } => {
                    let (first, rest) = text.split_once("\n\n").unwrap_or((text, ""));
                    card.append(&wrapped_label(first.trim(), false));
                    if !rest.trim().is_empty() {
                        card.append(&collapsed("Full prompt", rest.trim()));
                    }
                }
                PromptOrigin::QuickAction(_) | PromptOrigin::FixDiagnostic => {
                    card.append(&collapsed("Prompt", text.trim()))
                }
            }
            if !images.is_empty() {
                let fb = set!(cls(gtk::FlowBox::new(), &["lemma-agent-user-images"]); set_selection_mode(gtk::SelectionMode::None), set_activate_on_single_click(false), set_column_spacing(4), set_row_spacing(4), set_max_children_per_line(images.len() as u32), set_halign(A::Start));
                for tex in images {
                    let pic = set!(gtk::Picture::for_paintable(tex); set_can_shrink(false), set_halign(A::Start), set_valign(A::Start));
                    fb.append(&set!(gtk::FlowBoxChild::new(); set_focusable(false), set_child(Some(&pic))));
                }
                card.append(&fb);
            }
            for name in attachments {
                card.append(&set!(lbl(&format!("📎 {name}"), &["caption", "dim-label"]); set_ellipsize(Ell::Middle)));
            }
            card.upcast()
        }
        Entry::Tool(c) => tool_row(c, panel),
        Entry::Plan(entries) => {
            let card = pack!(vbox(2, &["lemma-agent-plan"]); &lbl("Plan", &["caption-heading"]));
            for (content, status) in entries {
                let icon = match status.as_str() {
                    "completed" => "checkbox-checked-symbolic",
                    "in_progress" => "checkbox-mixed-symbolic",
                    _ => "checkbox-symbolic",
                };
                let img = set!(gtk::Image::from_icon_name(icon); set_valign(A::Start));
                let l = wrapped_label(content, false);
                if status == "completed" {
                    l.add_css_class("dim-label");
                }
                if status == "in_progress" {
                    l.add_css_class("heading");
                }
                card.append(&pack!(hbox(6, &[]); &img, &l));
            }
            card.upcast()
        }
        Entry::Permission(c) => permission_row(c, panel),
        Entry::Notice(t) => notice_row("dialog-information-symbolic", t, "lemma-agent-notice"),
        Entry::Error(t) => notice_row("dialog-error-symbolic", t, "lemma-agent-error"),
        Entry::Summary { files, hunks } => {
            let l = set!(lbl(&summary_text(*files, *hunks), &["dim-label"]); set_hexpand(true), set_wrap(true));
            let row = pack!(hbox(8, &["lemma-agent-summary"]); &l);
            if *hunks > 0 {
                let b = cls(gtk::Button::with_label("Review"), &["flat"]);
                let p = panel.clone();
                b.connect_clicked(move |_| {
                    if let Some(s) = p.upgrade().and_then(|p| p.state.upgrade()) {
                        review_ui::show_changes_panel(&s);
                    }
                });
                row.append(&b);
            }
            row.upcast()
        }
        Entry::Agent { .. } | Entry::Thought { .. } => vbox(0, &[]).upcast(),
    }
}

// ----- tool display, rows & permission cards -----

#[rustfmt::skip]
const LEMMA_TOOLS: &[(&str, &str, &str)] = &[
    ("read_file", "Read file", "document-open-symbolic"), ("edit", "Edit", "document-edit-symbolic"),
    ("write", "Write file", "document-new-symbolic"), ("list_files", "List files", "folder-open-symbolic"),
    ("outline", "Outline", "view-list-bullet-symbolic"), ("compile", "Compile", "media-playback-start-symbolic"),
    ("get_diagnostics", "Read diagnostics", "dialog-warning-symbolic"), ("get_selection", "Read selection", "edit-select-symbolic"),
    ("render_page", "Look at a PDF page", "image-x-generic-symbolic"), ("get_review_state", "Read review state", "view-reveal-symbolic"),
];

#[rustfmt::skip]
const BUILTIN_TOOLS: &[(&str, &str, &str)] = &[
    ("ToolSearch", "Loading tools", "system-search-symbolic"), ("Bash", "Run a command", "utilities-terminal-symbolic"),
    ("BashOutput", "Read a command's output", "utilities-terminal-symbolic"), ("KillShell", "Stop a command", "process-stop-symbolic"),
    ("KillBash", "Stop a command", "process-stop-symbolic"), ("Read", "Read a file", "document-open-symbolic"),
    ("Write", "Write a file", "document-new-symbolic"), ("Edit", "Edit a file", "document-edit-symbolic"),
    ("MultiEdit", "Edit a file", "document-edit-symbolic"), ("NotebookEdit", "Edit a notebook", "document-edit-symbolic"),
    ("NotebookRead", "Read a notebook", "document-open-symbolic"), ("Grep", "Search in files", "edit-find-symbolic"),
    ("Glob", "Find files", "edit-find-symbolic"), ("LS", "List a folder", "folder-open-symbolic"),
    ("WebFetch", "Fetch a web page", "web-browser-symbolic"), ("WebSearch", "Search the web", "system-search-symbolic"),
    ("TodoWrite", "Update the to-do list", "checkbox-checked-symbolic"), ("Task", "Run a subagent", "network-workgroup-symbolic"),
    ("Agent", "Run a subagent", "network-workgroup-symbolic"), ("ExitPlanMode", "Finish planning", "view-list-bullet-symbolic"),
    ("SlashCommand", "Run a slash command", "utilities-terminal-symbolic"), ("Skill", "Use a skill", "applications-science-symbolic"),
];

pub fn tool_display(title: &str, kind: &str) -> (String, &'static str) {
    let title = markdown::without_nul(title);
    let known = match lemma_tool(&title) {
        Some(t) => LEMMA_TOOLS.iter().find(|(id, _, _)| *id == t),
        None => BUILTIN_TOOLS.iter().find(|(id, _, _)| *id == title),
    };
    if let Some((_, n, ic)) = known {
        return ((*n).to_owned(), ic);
    }
    let name = if let Some(r) = title.strip_prefix("mcp__") {
        r.replacen("__", ": ", 1)
    } else if let Some((s, t)) = title.strip_prefix("mcp.").and_then(|r| r.split_once('.')) {
        format!("{s}: {t}")
    } else {
        title.into_owned()
    };
    let ic = match kind {
        "read" => "document-open-symbolic",
        "edit" => "document-edit-symbolic",
        "delete" => "edit-delete-symbolic",
        "move" => "go-jump-symbolic",
        "search" => "edit-find-symbolic",
        "execute" => "utilities-terminal-symbolic",
        "think" => "dialog-question-symbolic",
        "fetch" => "image-x-generic-symbolic",
        "switch_mode" => "view-list-bullet-symbolic",
        _ => "system-run-symbolic",
    };
    (name, ic)
}

fn tool_row(card: &ToolCard, panel: &Weak<Inner>) -> gtk::Widget {
    let wname = format!("tool-{}", card.id);
    if is_quiet_tool(&card.title) {
        let (st, txt): (gtk::Widget, &str) = match card.status {
            TS::Pending | TS::InProgress => (adw::Spinner::new().upcast(), "Loading tools…"),
            TS::Completed => (
                cls(
                    gtk::Image::from_icon_name("object-select-symbolic"),
                    &["success"],
                )
                .upcast(),
                "Loaded tools",
            ),
            TS::Failed => (
                gtk::Image::from_icon_name("window-close-symbolic").upcast(),
                "Could not load tools",
            ),
        };
        return set!(pack!(hbox(6, &["lemma-tool-quiet"]); &st, &lbl(txt, &["caption", "dim-label"])); set_widget_name(&wname)).upcast();
    }
    let (name, icon) = tool_display(&card.title, &card.kind);
    let text = set!(pack!(vbox(0, &[]); &set!(lbl(&name, &[]); set_ellipsize(Ell::End))); set_hexpand(true));
    if let Some(link) = &card.link {
        let sr = pack!(hbox(6, &[]); &set!(lbl(&link.label, &["caption", "lemma-tool-link"]); set_ellipsize(Ell::Middle)));
        if link.added > 0 {
            sr.append(&lbl(
                &format!("+{}", link.added),
                &["caption", "numeric", "success"],
            ));
        }
        if link.removed > 0 {
            sr.append(&lbl(
                &format!("−{}", link.removed),
                &["caption", "numeric", "error"],
            ));
        }
        if link.extra_hunks > 0 {
            sr.append(&lbl(
                &format!(
                    "(+{} {})",
                    link.extra_hunks,
                    if link.extra_hunks == 1 {
                        "hunk"
                    } else {
                        "hunks"
                    }
                ),
                &["caption", "dim-label"],
            ));
        }
        text.append(&sr);
    }
    let (st_w, tip): (gtk::Widget, &str) = match card.status {
        TS::Pending => (adw::Spinner::new().upcast(), "Pending"),
        TS::InProgress => (adw::Spinner::new().upcast(), "Running"),
        TS::Completed => (
            cls(
                gtk::Image::from_icon_name("object-select-symbolic"),
                &["success"],
            )
            .upcast(),
            "Done",
        ),
        TS::Failed => (
            cls(
                gtk::Image::from_icon_name("window-close-symbolic"),
                &["error"],
            )
            .upcast(),
            "Failed",
        ),
    };
    st_w.set_tooltip_text(Some(tip));
    let row = pack!(hbox(8, &[]); &gtk::Image::from_icon_name(icon), &text, &st_w);
    if card.link.is_none()
        && !(lemma_tool(&card.title) == Some("compile") && card.status != TS::Pending)
    {
        return set!(cls(row, &["lemma-tool-card"]); set_widget_name(&wname)).upcast();
    }
    row.append(&cls(
        gtk::Image::from_icon_name("go-next-symbolic"),
        &["dim-label"],
    ));
    let tip = card.link.as_ref().map_or_else(
        || "Show the build's problems".into(),
        |l| format!("Show the change in {}", l.label),
    );
    let btn = set!(cls(gtk::Button::new(), &["flat"]); set_child(Some(&row)), set_tooltip_text(Some(&tip)));
    let (pcb, id) = (panel.clone(), card.id.clone());
    btn.connect_clicked(move |_| {
        if let Some(i) = pcb.upgrade() {
            i.activate_tool(&id);
        }
    });
    if let Some(link) = &card.link
        && !link.preview.is_empty()
    {
        set!(&btn; set_hexpand(true), add_css_class("lemma-tool-main"));
        let tog = set!(cls(gtk::ToggleButton::new(), &["flat", "circular", "lemma-tool-diff-toggle"]); set_icon_name("pan-end-symbolic"), set_tooltip_text(Some("Show diff preview")), set_valign(A::Center));
        a11y(&tog, "Toggle diff preview");
        let r =
            set!(gtk::Revealer::new(); set_transition_type(gtk::RevealerTransitionType::SlideDown));
        let (prev, rcb) = (link.preview.clone(), r.clone());
        tog.connect_toggled(move |b| {
            let open = b.is_active();
            set!(b; set_icon_name(if open { "pan-down-symbolic" } else { "pan-end-symbolic" }), set_tooltip_text(Some(if open { "Hide diff preview" } else { "Show diff preview" })));
            if open && rcb.child().is_none() {
                let db = vbox(1, &["lemma-tool-diff-preview"]);
                for (sign, line) in &prev {
                    let t = if *sign == ' ' { line.clone() } else { format!("{sign} {line}") };
                    let c = match sign { '+' => "lemma-diff-add", '-' => "lemma-diff-del", _ => "dim-label" };
                    db.append(&set!(lbl(&t, &["monospace", c]); set_ellipsize(Ell::End), set_selectable(true)));
                }
                rcb.set_child(Some(&db));
            }
            rcb.set_reveal_child(open);
        });
        return set!(pack!(vbox(0, &["lemma-tool-card", "lemma-tool-card-clickable"]); &pack!(hbox(2, &[]); &btn, &tog), &r); set_widget_name(&wname)).upcast();
    }
    set!(cls(btn, &["lemma-tool-card", "lemma-tool-card-clickable"]); set_widget_name(&wname))
        .upcast()
}

fn permission_row(card: &PermissionCard, panel: &Weak<Inner>) -> gtk::Widget {
    let eyebrow = pack!(hbox(6, &[]); &cls(gtk::Image::from_icon_name("dialog-warning-symbolic"), &["warning"]), &lbl("Approval Required", &["caption-heading", "warning"]));
    let root = set!(pack!(vbox(6, &["lemma-permission"]); &eyebrow, &cls(wrapped_label(&card.title, false), &["heading"])); set_accessible_role(gtk::AccessibleRole::Group));
    match &card.answer {
        PA::Pending => {
            let keys = permission_keys(&card.options);
            let hints: Vec<&str> = keys
                .iter()
                .filter_map(|(k, _)| match k {
                    'y' => Some("y to allow once"),
                    'Y' => Some("Shift+Y to always allow"),
                    'n' => Some("n to reject"),
                    _ => None,
                })
                .collect();
            let clean = markdown::without_nul(&card.title);
            let label = if hints.is_empty() {
                format!("Permission request: {clean}.")
            } else {
                format!("Permission request: {clean}. Press {}.", hints.join(", "))
            };
            let wname = format!("permission-{}", card.request);
            set!(&root; set_focusable(true), set_widget_name(&wname));
            a11y(&root, &label);
            let fb = set!(gtk::FlowBox::new(); set_selection_mode(gtk::SelectionMode::None), set_column_spacing(6), set_row_spacing(6), set_max_children_per_line(4));
            let primary = card
                .options
                .iter()
                .find(|o| o.kind == "allow_once")
                .or_else(|| card.options.iter().find(|o| o.kind.starts_with("allow")))
                .map(|o| o.id.as_str());
            for opt in &card.options {
                let text = match keys.iter().find(|(_, id)| *id == opt.id) {
                    Some((k, _)) => format!("{} ({k})", opt.name),
                    None => opt.name.clone(),
                };
                let btn = set!(gtk::Button::with_label(&text); set_widget_name(&wname));
                if Some(opt.id.as_str()) == primary {
                    btn.add_css_class("suggested-action");
                } else if opt.kind.starts_with("reject") {
                    btn.add_css_class("destructive-action");
                }
                let (p, req, id) = (panel.clone(), card.request, opt.id.clone());
                btn.connect_clicked(move |_| {
                    if let Some(i) = p.upgrade() {
                        i.resolve_permission(req, Some(id.clone()), true);
                    }
                });
                fb.append(
                    &set!(gtk::FlowBoxChild::new(); set_focusable(false), set_child(Some(&btn))),
                );
            }
            root.append(&fb);
        }
        ans => {
            let text = match ans {
                PA::Chosen(id) => card.options.iter().find(|o| o.id == *id).map_or_else(
                    || format!("Answered: {id}"),
                    |o| format!("Answered: {}", o.name),
                ),
                _ => "Cancelled".into(),
            };
            root.append(&lbl(&text, &["dim-label"]));
        }
    }
    root.upcast()
}

// ----- data-driven backend specs & starters -----

#[rustfmt::skip]
const CLAUDE_SPEC: AdapterSpec = AdapterSpec { name: "Claude", target: "Claude Code", pkg: None, missing_note: " (about 60 MB)", mismatch_note: " (about 60 MB)", dir: |c| &c.adapter_dir, cmd_line: install::install_command_line };
#[rustfmt::skip]
const PI_SPEC: AdapterSpec = AdapterSpec { name: "Pi", target: "Pi", pkg: Some(install::PI_ADAPTER_PACKAGE), missing_note: "", mismatch_note: "", dir: |c| &c.pi_adapter_dir, cmd_line: install::pi_install_command_line };
#[rustfmt::skip]
const CODEX_SPEC: AdapterSpec = AdapterSpec { name: "Codex", target: "Codex", pkg: Some(install::CODEX_ADAPTER_PACKAGE), missing_note: " (it uses your own codex)", mismatch_note: "", dir: |c| &c.codex_adapter_dir, cmd_line: install::codex_install_command_line };
#[rustfmt::skip]
const STARTERS: &[(&str, &str, &str, &str)] = &[
    ("Proofread active section", "Tighten prose and fix typos", "document-edit-symbolic", "Proofread the active section, tightening the prose and fixing any typos while preserving mathematical notation."),
    ("Fix build errors", "Inspect diagnostics and resolve issues", "dialog-warning-symbolic", "Inspect the current build diagnostics and fix the LaTeX errors."),
    ("Check notation & labels", "Verify cross-references and symbols", "edit-find-symbolic", "Check notation consistency, undefined references, and unused labels across the document."),
    ("Check proof for gaps", "Verify hypotheses, logic, and edge cases", "object-select-symbolic", "Check the active proof for logical gaps, missing hypotheses, or edge cases, and suggest concrete fixes."),
];

// ----- Inner implementation -----

impl Inner {
    one_liners! {
        fn ctrl(&self) -> Option<Rc<AgentController>> { self.controller.upgrade() }
        fn command(&self, cmd: &PanelCommand) -> bool { self.life.command_hook.borrow().as_ref().is_none_or(|h| !h(cmd)) }
        fn toast(&self, t: &str) { if let Some(s) = self.state.upgrade() { s.toast(t); } }
        fn backend(&self) -> B { self.bui.st.shown.get() }
        fn config_backend(&self) -> B { self.state.upgrade().map_or(B::Claude, |s| s.config.agent.backend) }
        fn with_cfg<R>(&self, f: impl FnOnce(&lemma_config::AgentCfg) -> R) -> R { match self.state.upgrade() { Some(s) => f(&s.config.agent), None => f(&lemma_config::AgentCfg::default()) } }
        fn agent_label(&self) -> String { let b = self.backend(); self.with_cfg(|c| super::bridge::agent_label(b, c)) }
        fn backend_name(&self) -> String { let b = self.backend(); self.with_cfg(|c| super::bridge::backend_name(b, c)) }
        fn items(&self) -> Vec<TranscriptItem> { (0..self.store.n_items()).filter_map(|i| self.store.item(i).and_downcast()).collect() }
        fn row_items(&self) -> Vec<RowItem> { (0..self.rows.n_items()).filter_map(|i| self.rows.item(i).and_downcast()).collect() }
        fn position_of(&self, item: &TranscriptItem) -> Option<u32> { let t: &glib::Object = item.upcast_ref(); (0..self.store.n_items()).rev().find(|&i| self.store.item(i).as_ref() == Some(t)) }
        fn row_pos(&self, row: &RowItem) -> Option<u32> { let t: &glib::Object = row.upcast_ref(); (0..self.rows.n_items()).rev().find(|&i| self.rows.item(i).as_ref() == Some(t)) }
        fn offers_mode(&self, m: &str) -> bool { super::bridge::acp_flavor(self.backend()).offers_mode(m) }
        fn picker_option(&self, w: &str) -> Option<ConfigOpt> { let ids: &[&str] = if w == "effort" { super::bridge::EFFORT_OPTIONS } else { &[w] }; let opts = self.sess.options.borrow(); ids.iter().find_map(|id| opts.iter().find(|o| o.id == *id)).cloned() }
        fn refresh_usage_btn(&self) { let (u, c) = (self.sess.usage.get().is_some(), self.bui.cost_label.get_visible()); self.usage_cost_badge.set_visible(!u && c); self.usage_button.set_visible(u || c); }
        fn prompt_text(&self) -> String { let b = self.prompt.buffer(); b.text(&b.start_iter(), &b.end_iter(), false).into() }
        fn prompt_empty(&self) -> bool { !self.comp.preedit.get() && self.prompt_text().is_empty() }
        fn refresh_send(&self) { self.send_button.set_sensitive(!self.ctrl().is_some_and(|c| is_busy(&c)) && self.comp.attaching.get() == 0 && (!self.prompt_text().trim().is_empty() || !self.comp.attachments.borrow().is_empty())); }
        fn focus_widget(&self) -> Option<gtk::Widget> { self.root.upgrade()?.root()?.focus() }
        fn focus_in_panel(&self) -> bool { matches!((self.focus_widget(), self.root.upgrade()), (Some(f), Some(r)) if f.is_ancestor(&r)) }
        fn prompt_focused(&self) -> bool { self.focus_widget().is_some_and(|f| f == *self.prompt.upcast_ref::<gtk::Widget>()) }
        fn stop_focused(&self) -> bool { self.focus_widget().is_some_and(|f| f == *self.stop_button.upcast_ref::<gtk::Widget>()) }
        fn typing_outside(&self) -> bool { !self.focus_in_panel() && self.focus_widget().is_some_and(|f| f.is::<gtk::TextView>() || f.is::<gtk::Text>() || f.is::<gtk::Editable>()) }
        fn focus_best(&self) { self.dismiss_permission_toast(true); match self.find_pending(None, None) { Some((_, c)) => self.focus_permission(c.request), None => { self.prompt.grab_focus(); } } }
        fn dismiss_permission_toast(&self, always: bool) { if (always || self.find_pending(None, None).is_none()) && let Some(t) = self.comp.permission_toast.take() { t.dismiss(); } }
        fn focus_permission(&self, req: u64) { self.comp.auto_focus.replace(None); if !self.focus_card(req) { self.prompt.grab_focus(); self.schedule_card_focus(req, false); } }
        fn focus_card(&self, req: u64) -> bool { let row = self.tr.permissions.borrow().iter().find_map(|it| it.with_entry(|e| match e { Entry::Permission(c) if c.request == req => it.imp().rows.borrow().first().cloned(), _ => None })); if let Some(at) = row.and_then(|r| self.row_pos(&r)) { self.list.scroll_to(at, gtk::ListScrollFlags::NONE, None); } let name = format!("permission-{req}"); descendants(&self.list).into_iter().find(|w| w.widget_name() == name && w.is_focusable() && !w.is::<gtk::Button>()).is_some_and(|c| c.grab_focus()) }
        fn reset_usage(&self) { self.sess.usage.set(None); self.bui.st.turn_cost.set(Usd::default()); self.bui.st.session_cost.set(Usd::default()); self.bui.cost_label.set_visible(false); self.bui.cost_box.set_visible(false); self.usage_cost_badge.set_visible(false); self.refresh_ring(); }
        fn show_failure(&self, message: &str) { self.maybe_show_login_hint(message); self.show_setup(SetupState::Failed { message: message.to_owned(), toolchain: install::last_result().and_then(Result::err), crashed: self.life.session_up.get() }); }
        fn maybe_show_hint(&self) {
            if self.life.hint_dismissed.get() || self.hint.reveals_child() { return; }
            if let Some(Ok(tc)) = install::last_result() && tc.needs_claude_update() { let (a, b, c) = install::MIN_CLAUDE_VERSION; self.hint_label.set_markup(&format!("Claude Code {} is older than {a}.{b}.{c}, which the adapter needs. Run <tt>claude update</tt> in a terminal.", markdown::escape(tc.claude_version.as_deref().unwrap_or("?")))); self.hint.set_reveal_child(true); }
        }
        fn new_session(self: &Rc<Self>) { self.life.start_gen.set(self.life.start_gen.get() + 1); if self.command(&PanelCommand::NewSession) && let Some(c) = self.ctrl() { c.stop(); } self.clear(); self.reset_usage(); self.life.user_stopped.set(false); self.start(); }
        fn shutdown(self: &Rc<Self>) { let name = self.agent_label(); self.life.user_stopped.set(true); self.life.start_gen.set(self.life.start_gen.get() + 1); if self.command(&PanelCommand::Stop) && let Some(c) = self.ctrl() { c.stop(); } self.reset_usage(); self.push(Entry::Notice(format!("{name} was stopped and its memory freed. Send a prompt to start it again."))); self.show_setup(SetupState::Stopped); }
        fn append_log(&self, line: &str) { let b = self.setup.log.buffer(); let mut end = b.end_iter(); if b.char_count() > 0 { b.insert(&mut end, "\n"); } b.insert(&mut end, line); let ex = b.line_count() - MAX_LOG_LINES as i32; if ex > 0 && let Some(mut cut) = b.iter_at_line(ex) { b.delete(&mut b.start_iter(), &mut cut); } b.move_mark(&self.setup.log_end_mark, &b.end_iter()); self.setup.log.scroll_mark_onscreen(&self.setup.log_end_mark); }
        fn append_item(&self, item: &TranscriptItem) { self.store.append(item); if item.is_agent() { self.mark_dirty(item); } else { let r = RowItem::new(item, None); item.imp().rows.replace(vec![r.clone()]); self.rows.append(&r); } }
        fn remove_item(&self, item: &TranscriptItem) { for r in item.imp().rows.take() { r.imp().observer.replace(None); if let Some(at) = self.row_pos(&r) { self.rows.remove(at); } } if let Some(at) = self.position_of(item) { self.store.remove(at); } }
        fn refresh_summary(&self) { let (Some(it), Some(st)) = (self.tr.summary.borrow().clone(), self.state.upgrade()) else { return }; let (files, hunks) = review_ui::summary(&st.workspace); if it.with_entry_mut(|e| match e { Entry::Summary { files: f, hunks: h } if (*f, *h) != (files, hunks) => { (*f, *h) = (files, hunks); true } _ => false }) { it.notify_changed(); } }
        fn scroll_to_end(&self) { let n = self.rows.n_items(); if n == 0 { return; } self.tr.scrolling.set(true); self.list.scroll_to(n - 1, gtk::ListScrollFlags::NONE, None); let a = self.scroller.vadjustment(); a.set_value(a.upper() - a.page_size()); self.tr.scrolling.set(false); self.refresh_jump_latest(); }
        fn refresh_jump_latest(&self) { let a = self.scroller.vadjustment(); self.jump_latest.set_visible(!self.tr.stick.get() && self.rows.n_items() > 0 && a.upper() > a.page_size() + 32.0); }
        fn sync_mode_and_pickers(&self) { if let Some(m) = self.sess.options.borrow().iter().find(|o| o.id == "mode").map(|o| o.current.clone()) { self.set_mode_value(&m); } self.refresh_pickers(); }
        fn set_mode_value(&self, mode: &str) { let changed = *self.sess.mode.borrow() != mode; self.sess.mode.replace(mode.into()); if changed && !self.offers_mode(mode) { self.push(Entry::Notice(format!("The agent switched to the mode “{mode}”."))); } }
        fn remember(&self, text: &str) {
            let mut h = self.comp.history.borrow_mut();
            if text.is_empty() || h.back().is_some_and(|l| l == text) { return; }
            if h.len() == HISTORY_LEN { h.pop_front(); }
            h.push_back(text.to_owned());
        }
        fn restore_pending_prompt(self: &Rc<Self>) { if let Some(t) = self.comp.pending_prompt.take() && self.prompt_text().is_empty() { self.prompt.buffer().set_text(&t); } let atts = self.comp.pending_attachments.take(); if !atts.is_empty() && self.comp.attachments.borrow().is_empty() { self.comp.attachments.replace(atts); self.refresh_attachments(); } }
        fn hide_suggestions(&self) { self.comp.token.set(None); if !self.comp.suggestions.borrow().is_empty() { self.show_suggestions(Vec::new()); } self.suggest_revealer.set_reveal_child(false); }
        fn accept_suggestion(self: &Rc<Self>, idx: usize) { let (Some(s), Some((off, _))) = (self.comp.suggestions.borrow().get(idx).cloned(), self.comp.token.get()) else { return }; let b = self.prompt.buffer(); let (mut st, mut cur) = (b.iter_at_offset(off), b.iter_at_mark(&b.get_insert())); b.delete(&mut st, &mut cur); b.insert(&mut st, &s.insert); self.hide_suggestions(); self.prompt.grab_focus(); }
        fn remove_attachment(self: &Rc<Self>, idx: usize) { let ok = { let mut l = self.comp.attachments.borrow_mut(); idx < l.len() && { l.remove(idx); true } }; if ok { self.refresh_attachments(); self.prompt.grab_focus(); } }
        fn refresh_attachments(self: &Rc<Self>) { self.attach_box.remove_all(); let list = self.comp.attachments.borrow(); for (idx, att) in list.iter().enumerate() { let (chip, rem) = attachment_chip(att); rem.connect_clicked(weak_cb!(self, |i, _b| i.remove_attachment(idx))); self.attach_box.append(&set!(gtk::FlowBoxChild::new(); set_focusable(false), set_child(Some(&chip)))); } self.attach_box.set_visible(!list.is_empty()); drop(list); self.refresh_send(); }
        fn refresh_names(&self) { let name = self.agent_label(); let ask = format!("Ask {name}…"); if self.placeholder.label() == ask { return; } self.placeholder.set_label(&ask); self.setup.start.set_label(&format!("_Start {name}")); self.prompt.update_property(&[gtk::accessible::Property::Label(&format!("Ask {name}")), gtk::accessible::Property::Placeholder(&ask)]); set!(&self.empty_page; set_title(&format!("Ask {name}")), set_description(Some(&format!("{name}'s changes show up as red/green hunks to accept or reject.\nType / for commands and @ to mention a file. Drop or paste images and files to attach them.")))); }
        fn backend_labels_differ(&self) -> bool { let shown: Vec<_> = self.bui.picker.model().and_downcast::<gtk::StringList>().map(|l| (0..l.n_items()).filter_map(|i| l.string(i).map(|s| s.to_string())).collect()).unwrap_or_default(); shown != self.with_cfg(backend_labels) }
        fn refresh_backend_labels(self: &Rc<Self>) { if self.backend_labels_differ() && !self.bui.st.relabel_pending.replace(true) { glib::idle_add_local_once(weak_cb!(self, |i| { i.bui.st.relabel_pending.set(false); if !i.backend_labels_differ() { return; } let labels = i.with_cfg(backend_labels); let refs: Vec<&str> = labels.iter().map(String::as_str).collect(); let (sel, sync) = (i.bui.picker.selected(), i.bui.st.syncing.replace(true)); set!(&i.bui.picker; set_model(Some(&gtk::StringList::new(&refs))), set_selected(sel)); i.bui.st.syncing.set(sync); })); } }
        fn sync_backend_picker(self: &Rc<Self>) { let b = self.config_backend(); self.bui.st.shown.set(b); let idx = B::ALL.iter().position(|x| *x == b).unwrap_or(0) as u32; self.bui.st.syncing.set(true); self.refresh_backend_labels(); self.bui.picker.set_selected(idx); self.bui.st.syncing.set(false); self.refresh_key_status(); self.refresh_header(); if let Some(st) = self.state.upgrade() { super::quick::agent_changed(&st); } }
        fn switch_backend(self: &Rc<Self>, b: B) { let Some(st) = self.state.upgrade() else { return }; self.bui.st.shown.set(b); if let Err(e) = st.edit_config_file(|t| crate::prefs::set_keeping_comments(t, "agent", "backend", lemma_config::ConfigValue::Str(b.as_str()))) { tracing::warn!("the agent backend was not saved: {e}"); let mut cfg = (*st.config.get()).clone(); cfg.agent.backend = b; st.set_config(Rc::new(cfg)); } self.backend_switched(b, false); }
        fn add_cost(&self, usd: Usd) { let (mut t, mut s) = (self.bui.st.turn_cost.get(), self.bui.st.session_cost.get()); t += usd; s += usd; self.bui.st.turn_cost.set(t); self.bui.st.session_cost.set(s); let (tt, st) = (t.to_string(), s.to_string()); let tip = format!("This turn: {tt} · this session: {st} (estimated from list prices)"); set!(&self.bui.cost_label; set_text(&tt), set_tooltip_text(Some(&tip)), set_visible(true)); self.bui.session_cost_label.set_text(&st); self.bui.cost_box.set_visible(true); set!(&self.usage_cost_badge; set_text(&tt), set_tooltip_text(Some(&tip))); if self.sess.usage.get().is_none() { self.usage_button.set_tooltip_text(Some(&tip)); } self.refresh_usage_btn(); }
        fn dispose(&self) {
            if let Some(c) = self.life.install_cancel.take() { c.cancel(); }
            if let Some(c) = self.controller.upgrade() { for id in self.life.signal_ids.take() { c.disconnect(id); } if let Some(id) = self.tr.tool_done_id.take() { c.bridge().disconnect_tool_done(id); } }
            self.comp.selection_watch.borrow_mut().clear();
            for r in self.row_items() { r.imp().observer.replace(None); }
            if let Some(t) = self.comp.permission_toast.take() { t.dismiss(); }
        }
        fn resource_name(&self, uri: &str) -> String { let (base, frag) = uri.split_once('#').unwrap_or((uri, "")); let name = glib::filename_from_uri(base).map(|(p, _)| self.state.upgrade().map_or_else(|| p.display().to_string(), |s| review_ui::relative_name(&s, &p))).unwrap_or_else(|_| base.to_owned()); frag.strip_prefix('L').map_or(name.clone(), |l| format!("{name} (lines {})", l.replace("-L", "–"))) }
        fn find_pending(&self, req: Option<u64>, excl: Option<u64>) -> Option<(TranscriptItem, PermissionCard)> { self.tr.permissions.borrow().iter().find_map(|it| it.with_entry(|e| match e { Entry::Permission(c) if c.answer == PA::Pending && req.is_none_or(|r| c.request == r) && excl.is_none_or(|x| c.request != x) => Some((it.clone(), c.clone())), _ => None })) }
        fn flush(&self) { self.tr.flush_scheduled.set(false); for item in self.tr.dirty.take() { item.imp().dirty.set(false); if item.is_agent() { self.sync_agent(&item); if self.tr.stream.borrow().as_ref() != Some(&item) { item.imp().markdown.replace(None); } } else { item.notify_changed(); } } self.refresh_summary(); if self.tr.stick.get() { self.scroll_to_end(); } }
        fn connect(self: &Rc<Self>, state: &Rc<WindowState>, ctrl: &Rc<AgentController>) { self.life.signal_ids.replace(vec![ctrl.connect_event(weak_cb!(self, |i, ev| i.on_event(ev))), ctrl.connect_state_changed(weak_cb!(self, |i, st| i.on_state(st))), ctrl.connect_prompt(weak_cb!(self, |i, pr| i.on_prompt(pr)))]); self.tr.tool_done_id.set(Some(ctrl.bridge().connect_tool_done(weak_cb!(self, |i, r| i.on_tool_done(r))))); state.tab_view.connect_selected_page_notify(weak_cb!(self, |i, _tv| if i.state.upgrade().is_some_and(|s| s.agent.split.shows_sidebar()) { i.watch_selection(); } else { i.comp.selection_watch.borrow_mut().clear(); })); if let Some(rev) = state.review.get() { for p in ["visible", "tooltip-text"] { rev.summary_button().connect_notify_local(Some(p), weak_cb!(self, |i, _b, _p| i.refresh_summary())); } } }
        fn on_shown(self: &Rc<Self>) {
            if !self.bui.st.key_wanted.replace(true) { self.refresh_key_status(); }
            let Some(ctrl) = self.ctrl() else { return };
            self.watch_selection(); self.dismiss_permission_toast(true);
            if self.state.upgrade().is_some_and(|s| s.agent.split.is_collapsed()) { if !self.focus_in_panel() || self.stop_focused() { self.focus_best(); } glib::idle_add_local_once(weak_cb!(self, |i| if i.stop_focused() { i.focus_best(); })); }
            if ctrl.state() == AS::Stopped && !self.life.user_stopped.get() { self.start(); }
        }
        fn start(self: &Rc<Self>) { let Some(ctrl) = self.ctrl() else { return }; if self.life.starting.get() || !self.command(&PanelCommand::Start) { return; } self.life.starting.set(true); let generation = self.life.start_gen.get() + 1; self.life.start_gen.set(generation); install::clear_last_result(); self.show_setup(SetupState::Starting); let (weak, fut) = (Rc::downgrade(self), ctrl.ensure_started()); glib::spawn_future_local(async move { let res = fut.await; let Some(i) = weak.upgrade() else { return }; if i.life.start_gen.get() != generation || i.life.user_stopped.get() { return; } i.life.starting.set(false); let failed = i.ctrl().is_some_and(|c| matches!(c.state(), AS::Failed(_))); match res { Ok(()) => { i.show_setup(SetupState::Hidden); i.maybe_show_hint(); } Err(m) if failed => i.show_failure(&m), Err(_) => {} } }); }
        fn origin_heading(&self, origin: &PromptOrigin) -> String { match origin { PromptOrigin::Panel => "You".into(), PromptOrigin::Inline { path, range } => { let name = self.state.upgrade().map_or_else(|| path.display().to_string(), |s| review_ui::relative_name(&s, path)); match self.state.upgrade().and_then(|s| s.workspace.get(path)).map(|d| { let i = d.line_index(); (i.line_of(range.start) + 1, i.line_of(range.end.saturating_sub(1).max(range.start)) + 1) }) { Some((a, b)) if a == b => format!("Inline edit · {name}:{a}"), Some((a, b)) => format!("Inline edit · {name}:{a}–{b}"), None => format!("Inline edit · {name}") } } PromptOrigin::QuickAction(n) => format!("Quick action · {n}"), PromptOrigin::FixDiagnostic => "Ask agent to fix".into() } }
        fn push(&self, entry: Entry) -> TranscriptItem { let item = TranscriptItem::new(entry); if let Some(st) = self.tr.stream.take() { if st.with_entry_mut(|e| if let Entry::Thought { done, .. } = e { *done = true; true } else { false }) { self.mark_dirty(&st); } else if !st.imp().dirty.get() { st.imp().markdown.replace(None); } } self.append_item(&item); self.stack.set_visible_child_name("transcript"); if self.tr.stick.get() { self.scroll_to_end(); } item }
        fn append_stream(&self, text: &str, thought: bool) { self.streaming_label.set_text(if thought { "Thinking…" } else { "Working…" }); if let Some(it) = self.tr.stream.borrow().clone() && it.with_entry_mut(|e| match e { Entry::Agent { text: t } if !thought => { t.push_str(text); true } Entry::Thought { text: t, .. } if thought => { t.push_str(text); true } _ => false }) { self.mark_dirty(&it); return; } let e = if thought { Entry::Thought { text: text.into(), done: false } } else { Entry::Agent { text: text.into() } }; self.tr.stream.replace(Some(self.push(e))); }
        fn mark_dirty(&self, item: &TranscriptItem) {
            if !item.imp().dirty.replace(true) { self.tr.dirty.borrow_mut().push(item.clone()); }
            if self.tr.flush_scheduled.replace(true) { return; }
            let (root, w) = (self.root.upgrade(), self.root.clone());
            let run = move || if let Some(i) = w.upgrade().and_then(|w| w.imp().inner.borrow().clone()) { i.flush(); };
            match root { Some(r) if r.is_mapped() => { r.add_tick_callback(move |_, _| { run(); glib::ControlFlow::Break }); } _ => { glib::idle_add_local_once(run); } }
        }
        fn hunk_shapes(&self) -> HashMap<(PathBuf, u64), HunkShape> { let Some(st) = self.state.upgrade() else { return HashMap::new() }; for d in st.workspace.documents() { review_ui::recompute_if_stale(&d); } let mut shapes = HashMap::new(); for d in review_ui::reviewed_documents(&st.workspace) { if let Some(r) = d.review.borrow().as_ref() { for h in r.hunks() { shapes.insert((d.path().to_path_buf(), h.id.0), HunkShape { line: h.cur_lines.start, base: h.base_bytes.clone(), cur_len: h.cur_bytes.len() }); } } } shapes }
        fn on_tool_done(&self, rec: &ToolRecord) { if !matches!(rec.tool, "edit" | "write" | "fs/write_text_file") { return; } let shapes = self.hunk_shapes(); let link = (!rec.is_error).then(|| { let known = self.tr.known_hunks.borrow(); let tgt = self.state.upgrade().and_then(|s| s.workspace.root().resolve(rec.path.as_deref()?).ok()); let mut ch: Vec<_> = shapes.iter().filter(|(k, v)| known.get(*k) != Some(*v)).map(|((p, id), s)| (p, s.line, *id)).collect(); ch.sort_by(|(p1, l1, i1), (p2, l2, i2)| (tgt.as_deref() != Some(p1.as_path())).cmp(&(tgt.as_deref() != Some(p2.as_path()))).then_with(|| (p1, l1, i1).cmp(&(p2, l2, i2)))); ch.first().and_then(|&(p, l, id)| self.tool_link(p, l, id, &ch)) }).flatten(); self.tr.known_hunks.replace(shapes); self.tr.edit_links.borrow_mut().push_back(link); }
        fn tool_call(self: &Rc<Self>, id: &str, title: &str, kind: &str, status: TS) { self.streaming_label.set_text("Working…"); if let Some(it) = self.tr.tools.borrow().get(id).cloned() { it.with_entry_mut(|e| if let Entry::Tool(c) = e { (c.title, c.kind, c.status) = (title.into(), kind.into(), status); }); it.notify_changed(); return; } let it = self.push(Entry::Tool(ToolCard { id: id.into(), title: title.into(), kind: kind.into(), status, link: None })); self.tr.tools.borrow_mut().insert(id.into(), it); if matches!(status, TS::Completed | TS::Failed) { self.tool_update(id, None, Some(status)); } }
        fn tool_update(self: &Rc<Self>, id: &str, title: Option<&str>, status: Option<TS>) {
            let Some(it) = self.tr.tools.borrow().get(id).cloned() else { if let Some(s) = status { self.tool_call(id, title.unwrap_or(id), "other", s); } return; };
            let (edit, st) = it.with_entry_mut(|e| match e {
                Entry::Tool(c) => {
                    if let Some(t) = title { c.title = t.into(); }
                    if let Some(s) = status { c.status = s; }
                    (is_edit_tool(&c.title, &c.kind), Some(c.status))
                }
                _ => (false, None),
            });
            if edit && matches!(st, Some(TS::Completed | TS::Failed)) && self.tr.linked.borrow_mut().insert(id.into()) { let link = self.tr.edit_links.borrow_mut().pop_front().flatten(); if st == Some(TS::Completed) { it.with_entry_mut(|e| if let Entry::Tool(c) = e { c.link = link; }); } }
            it.notify_changed();
        }
        fn schedule_card_focus(&self, req: u64, auto: bool) {
            let (weak, mut tries) = (self.root.clone(), 0);
            glib::timeout_add_local(Duration::from_millis(16), move || {
                tries += 1;
                let Some(i) = weak.upgrade().and_then(|w| w.imp().inner.borrow().clone()) else { return glib::ControlFlow::Break };
                if i.find_pending(Some(req), None).is_none() || !i.prompt_focused() || !i.prompt_empty() { return glib::ControlFlow::Break; }
                if i.focus_card(req) { if auto && let Some(f) = i.focus_widget() { i.comp.auto_focus.replace(Some((f.downgrade(), Instant::now()))); } return glib::ControlFlow::Break; }
                if tries < 30 { glib::ControlFlow::Continue } else { glib::ControlFlow::Break }
            });
        }
        fn resolve_permission(&self, req: u64, opt: Option<String>, forward: bool) { let Some((item, _)) = self.find_pending(Some(req), None) else { return }; let move_focus = if forward { self.focus_in_panel() && !self.prompt_focused() } else { self.focus_widget().is_some_and(|f| f.widget_name() == format!("permission-{req}")) }; if move_focus { match self.find_pending(None, Some(req)) { Some((_, next)) => self.focus_permission(next.request), None => { self.prompt.grab_focus(); } } } item.with_entry_mut(|e| if let Entry::Permission(c) = e { c.answer = opt.as_ref().map_or(PA::Cancelled, |id| PA::Chosen(id.clone())); }); item.notify_changed(); self.dismiss_permission_toast(false); if forward && self.command(&PanelCommand::Permission { request: req, option_id: opt.clone() }) && let Some(c) = self.ctrl() { c.permission(req, opt); } }
        fn finish_turn_items(&self, ended: bool) {
            if let Some(st) = self.tr.stream.take() { st.with_entry_mut(|e| if let Entry::Thought { done, .. } = e { *done = true; }); self.mark_dirty(&st); }
            if self.find_pending(None, None).is_some() && self.focus_in_panel() && !self.prompt_focused() { self.prompt.grab_focus(); }
            self.dismiss_permission_toast(true);
            for it in self.tr.permissions.borrow().iter() { if it.with_entry_mut(|e| if let Entry::Permission(c) = e && c.answer == PA::Pending { c.answer = PA::Cancelled; true } else { false }) { it.notify_changed(); } }
            let st = if ended { TS::Completed } else { TS::Failed };
            for it in self.tr.tools.borrow().values().cloned().collect::<Vec<_>>() { if it.with_entry_mut(|e| if let Entry::Tool(c) = e && matches!(c.status, TS::Pending | TS::InProgress) { c.status = st; true } else { false }) { it.notify_changed(); } }
        }
        fn turn_ended(&self, reason: StopReason) {
            self.finish_turn_items(reason == StopReason::EndTurn);
            let note = match reason { StopReason::EndTurn => None, StopReason::Cancelled => Some("Stopped.".into()), StopReason::MaxTokens => Some("Stopped: the answer reached the token limit.".into()), StopReason::MaxTurnRequests => Some("Stopped: the turn reached its request limit.".into()), StopReason::Refusal => Some(format!("{} declined to continue.", self.agent_label())) };
            if let Some(n) = note { self.push(Entry::Notice(n)); }
            if let Some(st) = self.state.upgrade() { let (files, hunks) = review_ui::summary(&st.workspace); if hunks > 0 { if let Some(old) = self.tr.summary.take() { self.remove_item(&old); } self.tr.summary.replace(Some(self.push(Entry::Summary { files, hunks }))); } }
            self.flush(); self.refresh_header();
        }
        fn refresh_pickers(&self) { self.sess.updating.set(true); let mut shown: Vec<_> = self.sess.modes.borrow().iter().filter(|(id, _)| self.offers_mode(id)).cloned().collect(); let cur = self.sess.mode.borrow().clone(); if !shown.is_empty() && !shown.iter().any(|(id, _)| *id == cur) && !cur.is_empty() { let name = self.sess.modes.borrow().iter().find(|(id, _)| *id == cur).map_or_else(|| cur.clone(), |(_, n)| n.clone()); shown.push((cur.clone(), name)); } fill_picker(&self.mode_picker, &shown, &cur); for (p, w) in [(&self.model_picker, "model"), (&self.effort_picker, "effort")] { match self.picker_option(w) { Some(o) => fill_picker(p, &o.values, &o.current), None => fill_picker(p, &[], "") } } self.pickers.set_visible(self.mode_picker.get_visible() || self.model_picker.get_visible() || self.effort_picker.get_visible()); self.sess.updating.set(false); }
        fn picker_changed(&self, which: &str, selected: u32) {
            let (Ok(idx), Some(ctrl)) = (usize::try_from(selected), self.ctrl()) else { return };
            if which == "mode" { let modes: Vec<_> = self.sess.modes.borrow().iter().filter(|(id, _)| self.offers_mode(id)).map(|(id, _)| id.clone()).collect(); if let Some(m) = modes.get(idx) && *m != *self.sess.mode.borrow() && self.command(&PanelCommand::SetMode(m.clone())) { ctrl.set_mode(m); } return; }
            if let Some(opt) = self.picker_option(which) && let Some((val, _)) = opt.values.get(idx) && *val != opt.current && self.command(&PanelCommand::SetConfig { id: opt.id.clone(), value: val.clone() }) { ctrl.set_config(&opt.id, val); }
        }
        fn draw_ring(&self, area: &gtk::DrawingArea, cr: &cairo::Context, w: i32, h: i32) { let Some((used, size)) = self.sess.usage.get() else { return }; let frac = if size == 0 { 0.0 } else { (used as f64 / size as f64).clamp(0.0, 1.0) }; let (c, cx, cy) = (area.color(), f64::from(w) / 2.0, f64::from(h) / 2.0); let (r, st) = (cx.min(cy) - 2.0, -std::f64::consts::FRAC_PI_2); cr.set_line_width(3.0); cr.set_source_rgba(c.red().into(), c.green().into(), c.blue().into(), 0.2); cr.arc(cx, cy, r, 0.0, std::f64::consts::TAU); let _ = cr.stroke(); cr.set_source_rgba(c.red().into(), c.green().into(), c.blue().into(), c.alpha().into()); cr.arc(cx, cy, r, st, st + std::f64::consts::TAU * frac); let _ = cr.stroke(); }
        fn attach_files(self: &Rc<Self>, files: Vec<gio::File>) { if files.is_empty() { return; } self.comp.attaching.set(self.comp.attaching.get() + 1); self.refresh_send(); let (embed, weak) = (self.backend() == B::Api, Rc::downgrade(self)); glib::spawn_future_local(async move { let mut res = Vec::with_capacity(files.len()); for f in &files { res.push(attach::from_file(f, embed).await); } if let Some(i) = weak.upgrade() { i.end_attaching(res); } }); }
        fn attach_texture(self: &Rc<Self>, tex: gdk::Texture, name: &str) { self.comp.attaching.set(self.comp.attaching.get() + 1); self.refresh_send(); let (weak, name) = (Rc::downgrade(self), name.to_owned()); glib::spawn_future_local(async move { let res = attach::from_texture(tex).await.map(|mut a| { a.name = name; a }); if let Some(i) = weak.upgrade() { i.end_attaching(vec![res]); } }); }
        fn end_attaching(self: &Rc<Self>, results: Vec<Result<Attachment, String>>) { self.comp.attaching.set(self.comp.attaching.get().saturating_sub(1)); let mut probs = Vec::new(); { let mut list = self.comp.attachments.borrow_mut(); for r in results { match r { Ok(a) if list.iter().any(|b| b.same_file(&a)) => {} Ok(a) if list.len() >= MAX_ATTACHMENTS => probs.push(format!("{} was not attached: at most {MAX_ATTACHMENTS} attachments per message", a.name)), Ok(a) => list.push(a), Err(e) => probs.push(e) } } } for p in probs { self.toast(&p); } self.refresh_attachments(); }
        fn show_suggestions(&self, suggs: Vec<Suggestion>) { while let Some(r) = self.suggest_list.row_at_index(0) { self.suggest_list.remove(&r); } for s in &suggs { let row = pack!(hbox(8, &[]); &set!(lbl(&s.label, &[]); set_ellipsize(Ell::Middle))); if !s.detail.is_empty() { row.append(&set!(lbl(&s.detail, &["dim-label", "caption"]); set_hexpand(true), set_ellipsize(Ell::End))); } self.suggest_list.append(&row); } if let Some(f) = self.suggest_list.row_at_index(0) { self.suggest_list.select_row(Some(&f)); } let any = !suggs.is_empty(); self.comp.suggestions.replace(suggs); self.suggest_revealer.set_reveal_child(any); }
        fn project_files(self: &Rc<Self>) -> Option<Rc<Vec<String>>> { if let Some(f) = self.comp.files.borrow().as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(30)).map(|(_, f)| f.clone()) { return Some(f); } let stale = self.comp.files.borrow().as_ref().map(|(_, f)| f.clone()); if !self.comp.files_loading.replace(true) && let Some(st) = self.state.upgrade() { let (root, weak) = (st.workspace.root().path().to_path_buf(), Rc::downgrade(self)); glib::spawn_future_local(async move { let files = gio::spawn_blocking(move || list_project_files(&root)).await.unwrap_or_default(); if let Some(i) = weak.upgrade() { i.comp.files_loading.set(false); i.comp.files.replace(Some((Instant::now(), Rc::new(files)))); if i.comp.token.get().is_some() { i.update_suggestions(); } } }); } stale }
        fn watch_selection(self: &Rc<Self>) { self.comp.selection_watch.borrow_mut().clear(); let Some(ed) = self.state.upgrade().and_then(|s| s.active_editor()) else { self.chip.set_visible(false); return; }; let b = ed.buffer(); let mut sg = self.comp.selection_watch.borrow_mut(); sg.push(b, b.connect_has_selection_notify(weak_cb!(self, |i, _b| i.refresh_chip()))); sg.push(b, b.connect_mark_set(weak_cb!(self, |i, _b, _it, m| if matches!(m.name().as_deref(), Some("insert" | "selection_bound")) { i.refresh_chip(); }))); drop(sg); self.refresh_chip(); }
        fn refresh_chip(&self) { let Some(ed) = self.state.upgrade().and_then(|s| s.active_editor()) else { self.chip.set_visible(false); return; }; let Some((s, e)) = ed.buffer().selection_bounds() else { self.chip.set_visible(false); return; }; let (a, b) = (s.line() + 1, e.line() + 1 - i32::from(e.starts_line() && e.line() > s.line())); let span = if a == b { format!("line {a}") } else { format!("lines {a}–{b}") }; self.chip_label.set_text(&format!("Selection · {}, {span}", ed.document().display_name())); self.chip.set_visible(true); }
        fn open_link(self: &Rc<Self>, widget: &gtk::Widget, uri: &str) { let Some(st) = self.state.upgrade() else { return }; let lo = uri.to_ascii_lowercase(); if ["http://", "https://", "mailto:"].iter().any(|p| lo.starts_with(p)) { let win = widget.root().and_downcast::<gtk::Window>(); gtk::UriLauncher::new(uri).launch(win.as_ref(), None::<&gio::Cancellable>, |r| if let Err(e) = r { tracing::warn!("could not open a link: {e}"); }); return; } let (base, frag) = uri.split_once('#').map_or((uri, None), |(b, f)| (b, Some(f))); let mut p = glib::filename_from_uri(base).map(|(p, _)| p.display().to_string()).unwrap_or_else(|_| base.to_owned()); if let Some(f) = frag { p.push('#'); p.push_str(f); } let (p, line) = split_line(&p); let resolved = st.workspace.root().resolve(Path::new(p)); match resolved { Ok(p) if p.is_file() => { glib::spawn_future_local(async move { if let Err(e) = crate::diagnostics_panel::open_at_line(&st, &p, line).await { st.toast(&e); } }); } _ => st.toast(&format!("Cannot open “{uri}”")) } }
        fn connect_backend_ui(self: &Rc<Self>) { self.sync_backend_picker(); self.bui.picker.connect_selected_notify(weak_cb!(self, |i, p| if !i.bui.st.syncing.get() && let Some(&b) = B::ALL.get(p.selected() as usize) { i.request_backend(b); })); self.bui.key_button.connect_clicked(weak_cb!(self, |i, _b| i.ask_api_key())); if let Some(st) = self.state.upgrade() { st.connect_config_changed(weak_cb!(self, |i, _s, f| if f == crate::settings::ConfigFile::Config { i.config_backend_changed(); })); } }
        fn config_backend_changed(self: &Rc<Self>) {
            let b = self.config_backend();
            if b == self.backend() { self.bui.st.deferred.set(false); self.refresh_backend_labels(); self.refresh_header(); return; }
            if self.ctrl().is_some_and(|c| matches!(c.state(), AS::Idle | AS::Running { .. })) { let told = self.bui.st.deferred.replace(true) && self.bui.st.deferred_to.get() == Some(b); self.bui.st.deferred_to.set(Some(b)); if !told { let new = self.with_cfg(|c| super::bridge::backend_name(b, c)); self.push(Entry::Notice(format!("config.toml now selects {new}. {} goes on here; {new} starts after you stop it or start a new session.", self.backend_name()))); } return; }
            self.sync_backend_picker(); self.backend_switched(b, false);
        }
        fn request_backend(self: &Rc<Self>, b: B) {
            if b == self.backend() { return; }
            if !self.ctrl().is_some_and(|c| is_busy(&c)) { self.switch_backend(b); return; }
            let Some(st) = self.state.upgrade() else { return };
            let to = self.with_cfg(|c| super::bridge::backend_name(b, c));
            let dlg = alert_dlg(&format!("Switch to {to}?"), &format!("{} is working on a request. Switching stops it; the changes it made so far stay for review.", self.backend_name()), "cancel", ("switch", "_Switch"), adw::ResponseAppearance::Destructive, None);
            dlg.connect_response(None, weak_cb!(self, |i, _d, r| { i.bui.st.switch_dialog.replace(None); if r == "switch" { i.switch_backend(b); } else { i.sync_backend_picker(); } }));
            dlg.present(Some(&st.window)); self.bui.st.switch_dialog.replace(Some(dlg));
        }
        fn refresh_key_status(self: &Rc<Self>) {
            let api = self.backend() == B::Api; self.bui.key_row.set_visible(api);
            let generation = self.bui.st.key_gen.get() + 1; self.bui.st.key_gen.set(generation);
            if !api { return; }
            if !self.bui.st.key_wanted.get() { self.bui.key_label.set_text(""); return; }
            self.bui.key_label.set_text("Key: looking…");
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move { let src = gio::spawn_blocking(|| lemma_agent::keys::lookup().map(|(_, s)| s)).await.ok().flatten(); if let Some(i) = weak.upgrade() && i.bui.st.key_gen.get() == generation { i.bui.key_label.set_text(&src.map_or_else(|| "No API key".into(), |s| format!("Key: {}", s.describe()))); } });
        }
        fn ask_api_key(self: &Rc<Self>) { let Some(st) = self.state.upgrade() else { return }; let entry = set!(gtk::PasswordEntry::new(); set_show_peek_icon(true), set_activates_default(true), set_hexpand(true), set_widget_name("api-key-entry")); let dlg = alert_dlg("Anthropic API key", &format!("Lemma keeps the key in {}, never in config.toml. ANTHROPIC_API_KEY, when set, is used first.", lemma_agent::keys::KEYRING_DESCRIPTION), "save", ("save", "_Save"), adw::ResponseAppearance::Suggested, Some(entry.upcast_ref())); dlg.set_response_enabled("save", false); let wd = dlg.downgrade(); entry.connect_changed(move |e| if let Some(d) = wd.upgrade() { d.set_response_enabled("save", lemma_agent::keys::ApiKey::new(&e.text()).is_some()); }); dlg.connect_response(None, weak_cb!(self, |i, _d, resp| { i.bui.st.key_dialog.replace(None); let key = lemma_agent::keys::ApiKey::new(&entry.text()); entry.set_text(""); if resp == "save" && let Some(k) = key { i.store_api_key(k); } })); dlg.present(Some(&st.window)); self.bui.st.key_dialog.replace(Some(dlg)); }
        fn store_api_key(self: &Rc<Self>, key: lemma_agent::keys::ApiKey) { self.bui.st.key_gen.set(self.bui.st.key_gen.get() + 1); self.bui.key_label.set_text("Key: storing…"); let weak = Rc::downgrade(self); glib::spawn_future_local(async move { let stored = gio::spawn_blocking(move || lemma_agent::keys::store(&key)).await.unwrap_or_else(|_| Err(std::io::Error::other("the keyring job panicked"))); let Some(i) = weak.upgrade() else { return }; match stored { Ok(()) if i.ctrl().is_some_and(|c| matches!(c.state(), AS::Failed(_))) && i.backend() == B::Api => { i.life.user_stopped.set(false); i.start(); } Ok(()) => {} Err(e) => i.toast(&format!("The API key was not stored: {e}")) } i.refresh_key_status(); }); }
        fn maybe_show_login_hint(&self, msg: &str) { let b = self.backend(); if matches!(b, B::Claude | B::Api) || !lemma_agent::needs_login(msg) { return; } let name = markdown::escape(&self.agent_label()); if b == B::Pi && let Some(paths) = self.state.upgrade().and_then(|s| s.paths.clone()) { let generation = self.life.login_hint_gen.get().wrapping_add(1); self.life.login_hint_gen.set(generation); self.life.login_hint_pending.set(true); let root = self.root.clone(); glib::spawn_future_local(async move { let found = gio::spawn_blocking(move || install::find_pi(&paths, &install::Env::from_process(&paths)).is_some()).await.unwrap_or(false); if let Some(i) = root.upgrade().and_then(|w| w.imp().inner.borrow().clone()) && i.life.login_hint_gen.get() == generation { i.life.login_hint_pending.set(false); i.hint_label.set_markup(&login_hint(b, &name, found)); i.hint.set_reveal_child(true); } }); return; } self.hint_label.set_markup(&login_hint(b, &name, false)); self.hint.set_reveal_child(true); }
    }

    fn new(state: &Rc<WindowState>, controller: &Rc<AgentController>) -> Rc<Self> {
        let running_spinner = spin14(false);
        let status =
            set!(lbl("", &["lemma-agent-status"]); set_hexpand(true), set_ellipsize(Ell::End));
        let ring = set!(cls(gtk::DrawingArea::new(), &["lemma-agent-ring"]); set_content_width(18), set_content_height(18), set_valign(A::Center), set_visible(false), set_accessible_role(gtk::AccessibleRole::Meter));
        let ring_label = set!(lbl("", &["caption", "dim-label", "numeric"]); set_visible(false));
        let usage_cost_badge =
            set!(lbl("", &["caption", "dim-label", "numeric"]); set_visible(false));
        let bui = build_backend_ui();
        let usage_btn_box =
            set!(pack!(hbox(4, &[]); &ring, &ring_label, &usage_cost_badge); set_valign(A::Center));
        let (usage_detail_label, usage_bar) = (lbl("", &["numeric"]), gtk::ProgressBar::new());
        let usage_context_box = set!(pack!(vbox(4, &[]); &lbl("Context Usage", &["caption-heading", "dim-label"]), &usage_detail_label, &usage_bar); set_visible(false));
        let usage_pop = set!(pack!(vbox(10, &[]); &usage_context_box, &bui.cost_box); set_margin_top(8), set_margin_bottom(8), set_margin_start(8), set_margin_end(8), set_width_request(230));
        let upop = set!(gtk::Popover::new(); set_child(Some(&usage_pop)));
        let usage_button = set!(cls(gtk::MenuButton::new(), &["flat", "lemma-agent-usage-btn"]); set_child(Some(&usage_btn_box)), set_popover(Some(&upop)), set_valign(A::Center), set_visible(false));
        a11y(&usage_button, "Context usage and cost");

        let (menu, quick_menu, sess_menu) = (gio::Menu::new(), gio::Menu::new(), gio::Menu::new());
        menu.append_submenu(Some("_Quick Actions"), &quick_menu);
        for (l, a) in [
            ("_New Session", "agentpanel.new-session"),
            ("_Stop Agent (Free Memory)", "agentpanel.shutdown"),
            ("_Clear Transcript", "agentpanel.clear"),
        ] {
            sess_menu.append(Some(l), Some(a));
        }
        menu.append_section(None, &sess_menu);
        let menu_btn = set!(cls(gtk::MenuButton::new(), &["flat"]); set_icon_name("view-more-symbolic"), set_tooltip_text(Some("Agent Menu")), set_menu_model(Some(&menu)));
        a11y(&menu_btn, "Agent menu");
        let top =
            pack!(hbox(6, &[]); &running_spinner, &status, &bui.picker, &usage_button, &menu_btn);

        let mode_picker = picker_dd(&[], "Mode", 14, "Agent mode", false);
        let model_picker = picker_dd(&[], "Model", 16, "Agent model", false);
        let effort_picker = picker_dd(&[], "Effort", 12, "Reasoning effort", false);
        let pickers = set!(adw::WrapBox::new(); set_child_spacing(4), set_line_spacing(2), set_wrap_policy(adw::WrapPolicy::Minimum), set_visible(false), append(&mode_picker), append(&model_picker), append(&effort_picker));
        let header = pack!(vbox(2, &["lemma-agent-header"]); &top, &pickers, &bui.key_row);

        let setup = build_setup();
        let hint_label =
            set!(lbl("", &[]); set_wrap(true), set_hexpand(true), set_use_markup(true));
        let hint_close = set!(icon_button("window-close-symbolic", "Dismiss", &["flat", "circular"]); set_valign(A::Start));
        a11y(&hint_close, "Dismiss hint");
        let hint = rev(
            &pack!(hbox(6, &["lemma-agent-hint"]); &gtk::Image::from_icon_name("software-update-available-symbolic"), &hint_label, &hint_close),
            gtk::RevealerTransitionType::SlideDown,
        );

        let (store, rows, factory) = (
            gio::ListStore::new::<TranscriptItem>(),
            gio::ListStore::new::<RowItem>(),
            gtk::SignalListItemFactory::new(),
        );
        let list = set!(cls(gtk::ListView::new(Some(gtk::NoSelection::new(Some(rows.clone()))), Some(factory.clone())), &["lemma-agent-transcript", "navigation-sidebar"]); set_single_click_activate(false));
        let scroller = set!(gtk::ScrolledWindow::new(); set_child(Some(&list)), set_hscrollbar_policy(gtk::PolicyType::Never), set_min_content_height(0), set_vexpand(true));
        let starters_list = set!(cls(gtk::ListBox::new(), &["boxed-list", "lemma-agent-starters"]); set_selection_mode(gtk::SelectionMode::None));
        let starter_rows: Vec<_> = STARTERS
            .iter()
            .map(|&(t, sub, ic, pt)| {
                let r = set!(adw::ActionRow::new(); set_use_markup(false), set_title(t), set_subtitle(sub), set_activatable(true), add_prefix(&gtk::Image::from_icon_name(ic)), add_suffix(&cls(gtk::Image::from_icon_name("go-next-symbolic"), &["dim-label"])));
                starters_list.append(&r);
                (r, pt)
            })
            .collect();
        let clamp = set!(adw::Clamp::new(); set_maximum_size(340), set_child(Some(&starters_list)));
        let empty = set!(cls(adw::StatusPage::new(), &["compact"]); set_icon_name(Some("chat-message-new-symbolic")), set_title("Ask Claude"), set_vexpand(true), set_child(Some(&clamp)), set_description(Some("Claude's changes show up as red/green hunks to accept or reject.\nType / for commands and @ to mention a file. Drop or paste images and files to attach them.")));
        let empty_sc = set!(gtk::ScrolledWindow::new(); set_child(Some(&empty)), set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true));
        let jump_latest = set!(icon_button("go-down-symbolic", "Jump to latest", &["circular", "osd", "lemma-agent-jump-latest"]); set_halign(A::End), set_valign(A::End), set_margin_end(12), set_margin_bottom(12), set_visible(false));
        let tr_ov =
            set!(gtk::Overlay::new(); set_child(Some(&scroller)), add_overlay(&jump_latest));
        let stack = set!(gtk::Stack::new(); set_vexpand(true), set_vhomogeneous(false), set_hhomogeneous(false), add_named(&empty_sc, Some("empty")), add_named(&tr_ov, Some("transcript")), set_visible_child_name("empty"));

        let streaming_label = set!(lbl("Thinking…", &["caption", "dim-label"]); set_hexpand(true));
        let streaming_strip = rev(
            &pack!(hbox(6, &["lemma-agent-streaming"]); &spin14(true), &streaming_label),
            gtk::RevealerTransitionType::SlideUp,
        );
        let suggest_list = set!(cls(gtk::ListBox::new(), &["lemma-agent-suggest", "boxed-list"]); set_selection_mode(gtk::SelectionMode::Single), set_margin_bottom(6));
        let suggest_revealer = rev(&suggest_list, gtk::RevealerTransitionType::SlideUp);
        let chip_label = set!(lbl("", &[]); set_ellipsize(Ell::Middle));
        let chip = set!(pack!(hbox(4, &["lemma-agent-chip"]); &gtk::Image::from_icon_name("edit-select-symbolic"), &chip_label); set_halign(A::Start), set_margin_bottom(4), set_tooltip_text(Some("The selection and the cursor line are sent with your prompt")), set_visible(false));
        let attach_box = set!(cls(gtk::FlowBox::new(), &["lemma-agent-attachments"]); set_selection_mode(gtk::SelectionMode::None), set_activate_on_single_click(false), set_column_spacing(4), set_row_spacing(4), set_min_children_per_line(1), set_max_children_per_line(MAX_ATTACHMENTS as u32), set_margin_bottom(4), set_visible(false));
        let prompt = set!(cls(gtk::TextView::new(), &["lemma-agent-prompt-text"]); set_wrap_mode(gtk::WrapMode::WordChar), set_accepts_tab(false), set_top_margin(4), set_bottom_margin(4), set_left_margin(6), set_right_margin(6));
        prompt.update_property(&[
            gtk::accessible::Property::Label("Ask Claude"),
            gtk::accessible::Property::Placeholder("Ask Claude…"),
        ]);
        let placeholder = set!(lbl("Ask Claude…", &["dim-label"]); set_yalign(0.0), set_margin_start(8), set_margin_top(4), set_can_target(false));
        let psc = set!(gtk::ScrolledWindow::new(); set_child(Some(&prompt)), set_hscrollbar_policy(gtk::PolicyType::Never), set_propagate_natural_height(true), set_max_content_height(160), set_min_content_height(36), set_hexpand(true));
        let pov = set!(cls(gtk::Overlay::new(), &["lemma-agent-prompt"]); set_child(Some(&psc)), add_overlay(&placeholder));
        let send_button = set!(icon_button("go-up-symbolic", "Send (Enter; Shift+Enter for a new line)", &["circular", "suggested-action"]); set_valign(A::End), set_sensitive(false));
        let stop_button = set!(icon_button("media-playback-stop-symbolic", "Stop (Ctrl+Shift+Backspace)", &["circular", "destructive-action"]); set_action_name(Some("win.agent-stop")), set_valign(A::End), set_visible(false));
        a11y(&send_button, "Send message");
        a11y(&stop_button, "Stop agent");
        let action_stack = set!(gtk::Stack::new(); set_transition_type(gtk::StackTransitionType::Crossfade), set_transition_duration(120), set_valign(A::End), add_named(&send_button, Some("send")), add_named(&stop_button, Some("stop")), set_visible_child_name("send"));
        let quick_btn = set!(cls(gtk::MenuButton::new(), &["flat", "caption"]); set_label("Quick Actions"), set_menu_model(Some(&quick_menu)), set_always_show_arrow(true), set_valign(A::Center));
        let attach_button = set!(icon_button("mail-attachment-symbolic", "Attach Images or Files (or drop or paste them here)", &["flat"]); set_valign(A::Center));
        a11y(&attach_button, "Attach images or files");
        let khint = set!(lbl("Enter · / · @", &["caption", "dim-label"]); set_hexpand(true), set_halign(A::End), set_valign(A::Center));
        let bottom = set!(pack!(hbox(4, &["lemma-agent-composer-bar"]); &attach_button, &quick_btn, &khint); set_margin_top(4));
        let prompt_area = pack!(vbox(0, &["lemma-agent-prompt-area"]); &suggest_revealer, &chip, &attach_box, &pack!(hbox(6, &[]); &pov, &action_stack), &bottom);
        let content = set!(pack!(vbox(0, &["lemma-agent-content"]); &header, &setup.revealer, &hint, &stack, &streaming_strip, &prompt_area); set_vexpand(true));

        let tr = TrData {
            stick: Cell::new(true),
            ..TrData::default()
        };
        let inner = Rc::new(Self {
            state: Rc::downgrade(state),
            controller: Rc::downgrade(controller),
            root: glib::WeakRef::new(),
            content,
            actions: gio::SimpleActionGroup::new(),
            running_spinner,
            status,
            pickers,
            mode_picker,
            model_picker,
            effort_picker,
            usage_button,
            usage_context_box,
            usage_detail_label,
            usage_bar,
            usage_cost_badge,
            ring,
            ring_label,
            stop_button,
            setup,
            hint,
            hint_label,
            bui,
            stack,
            empty_page: empty,
            store,
            rows,
            list,
            scroller,
            jump_latest,
            streaming_strip,
            streaming_label,
            suggest_revealer,
            suggest_list,
            chip,
            chip_label,
            attach_box,
            prompt,
            placeholder,
            action_stack,
            send_button,
            attach_button,
            quick_menu,
            sess: SessData::default(),
            tr,
            comp: CompData::default(),
            life: LifeData::default(),
        });
        let weak = Rc::downgrade(&inner);
        factory.connect_setup(move |_, o| if let Some(i) = o.downcast_ref::<gtk::ListItem>() {
            set!(i; set_activatable(false), set_selectable(false), set_focusable(false), set_child(Some(&TranscriptRow::new(weak.clone()))));
        });
        factory.connect_bind(|_, o| {
            if let Some(i) = o.downcast_ref::<gtk::ListItem>()
                && let (Some(r), Some(e)) = (
                    i.child().and_downcast::<TranscriptRow>(),
                    i.item().and_downcast::<RowItem>(),
                )
            {
                r.bind(&e);
            }
        });
        factory.connect_unbind(|_, o| {
            if let Some(r) = o
                .downcast_ref::<gtk::ListItem>()
                .and_then(|i| i.child().and_downcast::<TranscriptRow>())
            {
                r.unbind();
            }
        });
        for (row, text) in starter_rows {
            row.connect_activated(weak_cb!(&inner, |i, _r| {
                let b = i.prompt.buffer();
                set!(&b; set_text(text), place_cursor(&b.end_iter()));
                i.prompt.grab_focus();
            }));
        }
        inner
            .ring
            .set_draw_func(weak_cb!(&inner, |i, a, cr, w, h| i.draw_ring(a, cr, w, h)));
        hint_close.connect_clicked(weak_cb!(&inner, |i, _b| {
            i.life.hint_dismissed.set(true);
            i.hint.set_reveal_child(false);
        }));
        inner.connect_widgets();
        inner.connect_backend_ui();
        add_action(
            &inner.actions,
            "new-session",
            weak_cb!(&inner, |i| i.new_session()),
        );
        add_action(
            &inner.actions,
            "shutdown",
            weak_cb!(&inner, |i| i.shutdown()),
        );
        add_action(&inner.actions, "clear", weak_cb!(&inner, |i| i.clear()));
        add_action(
            &inner.actions,
            "start",
            weak_cb!(&inner, |i| {
                i.life.user_stopped.set(false);
                i.start();
            }),
        );
        inner.refresh_header();
        inner
    }

    fn connect_widgets(self: &Rc<Self>) {
        for (p, w) in [
            (&self.mode_picker, "mode"),
            (&self.model_picker, "model"),
            (&self.effort_picker, "effort"),
        ] {
            p.connect_selected_notify(weak_cb!(self, |i, dd| if !i.sess.updating.get() {
                i.picker_changed(w, dd.selected());
            }));
        }
        let adj = self.scroller.vadjustment();
        adj.connect_value_changed(weak_cb!(self, |i, a| if !i.tr.scrolling.get() {
            i.tr.stick
                .set(a.value() + a.page_size() >= a.upper() - 32.0);
            i.refresh_jump_latest();
        }));
        adj.connect_upper_notify(weak_cb!(self, |i, _a| {
            if i.tr.stick.get() {
                i.scroll_to_end();
            }
            i.refresh_jump_latest();
        }));
        self.jump_latest.connect_clicked(weak_cb!(self, |i, _b| {
            i.tr.stick.set(true);
            i.scroll_to_end();
            i.refresh_jump_latest();
        }));
        let buf = self.prompt.buffer();
        buf.connect_changed(weak_cb!(self, |i, _b| {
            if !i.comp.recalling.get() {
                i.comp.recalled.set(None);
            }
            i.placeholder.set_visible(i.prompt_text().is_empty());
            i.refresh_send();
            i.update_suggestions();
        }));
        buf.connect_mark_set(weak_cb!(
            self,
            |i, _b, _it, m| if m.name().as_deref() == Some("insert") {
                i.update_suggestions();
            }
        ));
        let keys = set!(gtk::EventControllerKey::new(); set_propagation_phase(gtk::PropagationPhase::Capture));
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, k, _, s| {
            weak.upgrade()
                .map_or(glib::Propagation::Proceed, |i| i.prompt_key(k, s))
        });
        self.prompt.add_controller(keys);
        self.prompt
            .connect_preedit_changed(weak_cb!(self, |i, _v, t| i.comp.preedit.set(!t.is_empty())));
        self.send_button
            .connect_clicked(weak_cb!(self, |i, _b| i.send_from_box()));
        self.attach_button
            .connect_clicked(weak_cb!(self, |i, _b| i.choose_files()));
        let tgt = set!(gtk::DropTarget::new(glib::Type::INVALID, gdk::DragAction::COPY); set_types(&[gdk::Texture::static_type(), gdk::FileList::static_type()]), set_propagation_phase(gtk::PropagationPhase::Capture));
        let weak = Rc::downgrade(self);
        tgt.connect_drop(move |_, val, _, _| {
            let Some(i) = weak.upgrade() else {
                return false;
            };
            if let Ok(l) = val.get::<gdk::FileList>() {
                i.attach_files(l.files());
                true
            } else if let Ok(t) = val.get::<gdk::Texture>() {
                i.attach_texture(t, "Dropped image");
                true
            } else {
                false
            }
        });
        self.content.add_controller(tgt);
        self.prompt.connect_paste_clipboard(weak_cb!(self, |i, v| {
            let f = v.clipboard().formats();
            let img = crate::paste::clipboard_has_image(&f);
            if img || clipboard_has_files(&f) {
                v.stop_signal_emission_by_name("paste-clipboard");
                i.paste_attachments(img);
            }
        }));
        self.suggest_list
            .connect_row_activated(weak_cb!(self, |i, _l, r| i
                .accept_suggestion(usize::try_from(r.index()).unwrap_or(0))));
        self.setup
            .install
            .connect_clicked(weak_cb!(self, |i, _b| i.run_install()));
        self.setup
            .cancel
            .connect_clicked(weak_cb!(self, |i, _b| if let Some(c) =
                i.life.install_cancel.borrow().as_ref()
            {
                c.cancel();
            }));
    }

    fn clear(&self) {
        let (busy, had) = (
            self.ctrl().is_some_and(|c| is_busy(&c)),
            self.rows.n_items() > 0,
        );
        let keep: Vec<_> = if busy {
            self.tr
                .permissions
                .borrow()
                .iter()
                .filter(|it| {
                    it.with_entry(|e| matches!(e, Entry::Permission(c) if c.answer == PA::Pending))
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        for r in self.row_items() {
            r.imp().observer.replace(None);
        }
        for it in self.items() {
            it.imp().rows.borrow_mut().clear();
        }
        self.rows.remove_all();
        self.store.remove_all();
        self.tr.stream.replace(None);
        self.tr.dirty.borrow_mut().clear();
        if !busy {
            self.tr.tools.borrow_mut().clear();
        }
        self.tr.permissions.replace(Vec::new());
        self.tr.plan.replace(None);
        self.tr.summary.replace(None);
        self.tr.trim_note.replace(None);
        self.tr.trimmed.set(0);
        self.tr.stick.set(true);
        self.refresh_jump_latest();
        for it in keep {
            self.append_item(&it);
            self.tr.permissions.borrow_mut().push(it);
        }
        self.stack
            .set_visible_child_name(if self.store.n_items() == 0 {
                "empty"
            } else {
                "transcript"
            });
        if had {
            glib::timeout_add_local_once(Duration::from_millis(500), crate::heap::trim);
        }
    }

    fn on_state(self: &Rc<Self>, state: &AS) {
        if matches!(state, AS::Stopped | AS::Failed(_)) && self.bui.st.deferred.replace(false) {
            let b = self.config_backend();
            if b != self.backend() {
                self.backend_switched(b, true);
            }
        }
        self.refresh_header();
        if !matches!(state, AS::Starting) {
            self.life.starting.set(false);
        }
        match state {
            AS::Starting => {
                self.life.session_up.set(false);
                self.show_setup(SetupState::Starting);
            }
            AS::Failed(m) => {
                self.finish_turn_items(false);
                self.restore_pending_prompt();
                self.show_failure(m);
            }
            AS::Idle | AS::Running { .. } => {
                self.life.session_up.set(true);
                if !self.life.starting.get() && self.life.install_cancel.borrow().is_none() {
                    self.show_setup(SetupState::Hidden);
                }
                self.maybe_show_hint();
            }
            AS::Stopped => {
                self.finish_turn_items(false);
                self.restore_pending_prompt();
                if self.life.install_cancel.borrow().is_none() && !self.life.starting.get() {
                    self.show_setup(if self.life.user_stopped.get() {
                        SetupState::Stopped
                    } else {
                        SetupState::Hidden
                    });
                }
            }
        }
    }

    fn refresh_header(&self) {
        let st = self.ctrl().map_or(AS::Stopped, |c| c.state());
        let what = match &st {
            AS::Stopped => "stopped",
            AS::Starting => "starting…",
            AS::Idle => "idle",
            AS::Running { .. } => "running",
            AS::Failed(_) => "not running",
        };
        self.status.set_markup(&format!(
            "<b>{}</b> · {what}",
            glib::markup_escape_text(&self.backend_name())
        ));
        self.refresh_names();
        let an = self.sess.agent_name.borrow();
        self.status
            .set_tooltip_text((!an.is_empty()).then_some(an.as_str()));
        let (running, busy) = (
            matches!(st, AS::Running { .. }),
            self.ctrl().is_some_and(|c| is_busy(&c)),
        );
        self.running_spinner.set_visible(running);
        if !busy {
            self.streaming_label.set_text("Thinking…");
        }
        self.streaming_strip.set_reveal_child(busy);
        self.stop_button.set_visible(busy);
        self.send_button.set_visible(!busy);
        self.action_stack
            .set_visible_child_name(if busy { "stop" } else { "send" });
        self.refresh_send();
        self.pickers
            .set_sensitive(matches!(st, AS::Idle | AS::Running { .. }));
        if busy && !running && !self.life.header_poll.replace(true) {
            let weak = self.root.clone();
            glib::timeout_add_local(Duration::from_millis(100), move || {
                let Some(i) = weak.upgrade().and_then(|w| w.imp().inner.borrow().clone()) else {
                    return glib::ControlFlow::Break;
                };
                if i.ctrl().is_some_and(|c| is_busy(&c) && !c.is_running()) {
                    return glib::ControlFlow::Continue;
                }
                i.life.header_poll.set(false);
                i.refresh_header();
                glib::ControlFlow::Break
            });
        }
    }

    fn show_setup(&self, what: SetupState) {
        let s = &self.setup;
        for b in [&s.install, &s.retry, &s.cancel, &s.start] {
            b.set_visible(false);
        }
        s.spinner.set_visible(false);
        s.icon.set_visible(false);
        s.message.set_visible(true);
        s.log_expander.set_visible(false);
        match what {
            SetupState::Hidden => {
                s.revealer.set_reveal_child(false);
                return;
            }
            SetupState::Starting => {
                s.spinner.set_visible(true);
                s.title
                    .set_text(&format!("Starting {}…", self.backend_name()));
                s.message.set_visible(false);
            }
            SetupState::Stopped => {
                set!(&s.icon; set_icon_name(Some("media-playback-stop-symbolic")), set_visible(true));
                s.title
                    .set_text(&format!("{} is stopped", self.backend_name()));
                s.message
                    .set_text("Its memory is freed. It starts again with your next prompt.");
                s.start.set_visible(true);
            }
            SetupState::Failed {
                message,
                toolchain,
                crashed,
            } => {
                set!(&s.icon; set_icon_name(Some("dialog-warning-symbolic")), set_visible(true));
                s.title.set_text(&format!(
                    "{} {}",
                    self.backend_name(),
                    if crashed {
                        "stopped unexpectedly"
                    } else {
                        "could not start"
                    }
                ));
                let st = self.state.upgrade();
                let cfg = st.as_ref().map(|x| &x.config.agent);
                let detail = match &toolchain {
                    Some(install::ToolchainError::CodexAdapter { found, wanted }) => { s.install.set_visible(true); adapter_err(&CODEX_SPEC, cfg, found.as_deref(), wanted) }
                    Some(install::ToolchainError::PiAdapter { found, wanted }) => { s.install.set_visible(true); adapter_err(&PI_SPEC, cfg, found.as_deref(), wanted) }
                    Some(install::ToolchainError::Adapter { found, wanted }) => { s.install.set_visible(true); adapter_err(&CLAUDE_SPEC, cfg, found.as_deref(), wanted) }
                    Some(install::ToolchainError::ProgramNotFound { backend, program }) => missing_program_text(*backend, program),
                    Some(install::ToolchainError::NoCustomCommand) => "No custom agent is set up. Add the command that starts an agent speaking ACP on stdin and stdout to config.toml, for example:\n\n[agent.custom]\nname = \"Goose\"\ncommand = \"goose\"\nargs = [\"acp\"]".into(),
                    Some(install::ToolchainError::NodeNotFound) => "Node.js was not found on PATH or in mise's installs. Install it (for example `mise use -g node@lts`) or set agent.node in config.toml.".into(),
                    Some(install::ToolchainError::ClaudeNotFound) => "Claude Code was not found on PATH, in mise's installs or in ~/.local/bin. Install it, or set agent.claude in config.toml.".into(),
                    _ => message,
                };
                s.message.set_text(&markdown::without_nul(&detail));
                s.retry.set_visible(true);
                s.log_expander.set_visible(s.log.buffer().char_count() > 0);
            }
            SetupState::Installing => {
                let sp = adapter_spec(self.backend());
                s.spinner.set_visible(true);
                s.title
                    .set_text(&format!("Installing the {} ACP adapter…", sp.name));
                s.message.set_text(
                    &self
                        .state
                        .upgrade()
                        .and_then(|st| {
                            st.paths
                                .as_ref()
                                .map(|p| (sp.cmd_line)(&st.config.agent, p))
                        })
                        .unwrap_or_default(),
                );
                s.cancel.set_visible(true);
                set!(&s.log_expander; set_visible(true), set_expanded(true));
            }
            SetupState::InstallFailed(e) => {
                set!(&s.icon; set_icon_name(Some("dialog-error-symbolic")), set_visible(true));
                s.title.set_text("The installation failed");
                s.message.set_text(&e);
                s.install.set_visible(true);
                s.log_expander.set_visible(true);
            }
        }
        s.revealer.set_reveal_child(true);
    }

    fn run_install(self: &Rc<Self>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if self.life.install_cancel.borrow().is_some() {
            return;
        }
        let Some(paths) = state.paths.clone() else {
            self.show_setup(SetupState::InstallFailed(
                "The home directory is unknown, so the adapter has nowhere to go.".into(),
            ));
            return;
        };
        let (cfg, env, cancel) = (
            state.config.agent.clone(),
            install::Env::from_process(&paths),
            gio::Cancellable::new(),
        );
        self.life.install_cancel.replace(Some(cancel.clone()));
        self.setup.log.buffer().set_text("");
        self.show_setup(SetupState::Installing);
        let weak_log = Rc::downgrade(self);
        let on_line = move |l: &str| {
            if let Some(i) = weak_log.upgrade() {
                i.append_log(l);
            }
        };
        let fut: std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>>>> =
            match self.backend() {
                B::Pi => Box::pin(install::install_pi_adapter(
                    &cfg, &paths, &env, &cancel, on_line,
                )),
                B::Codex => Box::pin(install::install_codex_adapter(
                    &cfg, &paths, &env, &cancel, on_line,
                )),
                _ => Box::pin(install::install_adapter(
                    &cfg, &paths, &env, &cancel, on_line,
                )),
            };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let res = fut.await;
            let Some(i) = weak.upgrade() else { return };
            i.life.install_cancel.replace(None);
            match res {
                Ok(()) => {
                    i.append_log("Installed.");
                    install::clear_last_result();
                    i.life.user_stopped.set(false);
                    i.start();
                }
                Err(e) => i.show_setup(SetupState::InstallFailed(e)),
            }
        });
    }

    fn on_event(self: &Rc<Self>, ev: &AE) {
        match ev {
            AE::Ready {
                session,
                agent,
                modes,
                mode,
                options,
                ..
            } => {
                self.sess.agent_name.replace(agent.clone());
                self.sess.modes.replace(modes.clone());
                self.sess.mode.replace(mode.clone());
                self.sess.options.replace(options.clone());
                if self.sess.session.replace(session.clone()) != *session {
                    self.reset_usage();
                }
                self.sync_mode_and_pickers();
                self.refresh_header();
            }
            AE::MessageChunk(t) => self.append_stream(&markdown::without_nul(t), false),
            AE::ThoughtChunk(t) => self.append_stream(&markdown::without_nul(t), true),
            AE::ToolCall {
                id,
                title,
                kind,
                status,
            } => self.tool_call(
                &markdown::without_nul(id),
                &markdown::without_nul(title),
                kind,
                *status,
            ),
            AE::ToolUpdate { id, title, status } => self.tool_update(
                &markdown::without_nul(id),
                title.as_deref().map(markdown::without_nul).as_deref(),
                *status,
            ),
            AE::Plan(entries) => {
                if let Some(it) = self.tr.plan.borrow().clone()
                    && self.position_of(&it).is_some()
                {
                    it.with_entry_mut(|e| *e = Entry::Plan(entries.to_vec()));
                    it.notify_changed();
                } else {
                    self.tr
                        .plan
                        .replace(Some(self.push(Entry::Plan(entries.to_vec()))));
                }
            }
            AE::Commands(c) => _ = self.sess.commands.replace(c.clone()),
            AE::ModeChanged(m) => {
                self.set_mode_value(m);
                self.refresh_pickers();
            }
            AE::ConfigChanged(o) => {
                self.sess.options.replace(o.clone());
                self.sync_mode_and_pickers();
            }
            AE::Permission {
                request,
                title,
                options,
            } => {
                let opts: Vec<_> = options
                    .iter()
                    .map(|o| PermOption {
                        id: o.id.clone(),
                        name: markdown::without_nul(&o.name).into_owned(),
                        kind: o.kind.clone(),
                    })
                    .collect();
                self.permission_request(*request, &markdown::without_nul(title), &opts);
            }
            AE::PermissionWithdrawn { request } => self.resolve_permission(*request, None, false),
            AE::TurnEnded(r) => self.turn_ended(*r),
            AE::Error(msg) => {
                self.maybe_show_login_hint(msg);
                let msg = markdown::without_nul(msg).into_owned();
                self.refresh_pickers();
                let start_fail = self
                    .ctrl()
                    .is_some_and(|c| c.state() == AS::Failed(msg.clone()));
                let rep = self
                    .store
                    .item(self.store.n_items().saturating_sub(1))
                    .and_downcast::<TranscriptItem>()
                    .is_some_and(|l| l.with_entry(|e| matches!(e, Entry::Error(m) if *m == msg)));
                if !start_fail && !rep {
                    self.push(Entry::Error(msg));
                }
            }
            AE::Exited(code) => {
                self.finish_turn_items(false);
                if !self.life.user_stopped.get() && self.life.session_up.get() {
                    let s = code.map_or_else(
                        || format!("{} exited.", self.agent_label()),
                        |c| format!("{} exited (status {c}).", self.agent_label()),
                    );
                    self.push(Entry::Error(s));
                }
            }
            AE::Usage { used, size } => {
                self.sess.usage.set(Some((*used, *size)));
                self.refresh_ring();
            }
            AE::Cost { usd_estimate, .. } => self.add_cost(*usd_estimate),
            AE::Notice(t) => _ = self.push(Entry::Notice(markdown::without_nul(t).into_owned())),
        }
    }

    fn on_prompt(self: &Rc<Self>, prompt: &SentPrompt) {
        self.trim_transcript();
        self.comp.pending_prompt.replace(None);
        self.comp.pending_attachments.replace(Vec::new());
        self.bui.st.turn_cost.set(Usd::default());
        self.streaming_label.set_text("Thinking…");
        self.tr.known_hunks.replace(self.hunk_shapes());
        self.tr.edit_links.borrow_mut().clear();
        self.tr.linked.borrow_mut().clear();
        self.tr.plan.replace(None);
        let (mut texts, mut atts, mut imgs) = (Vec::new(), Vec::new(), Vec::new());
        for b in &prompt.blocks {
            match b {
                PromptBlock::Text(t) => texts.push(t.as_str()),
                PromptBlock::Resource { uri, .. } | PromptBlock::Document { uri, .. } => {
                    atts.push(self.resource_name(uri))
                }
                PromptBlock::Image { uri, data, .. } => {
                    atts.push(if uri.is_empty() {
                        "Pasted image".into()
                    } else {
                        self.resource_name(uri)
                    });
                    imgs.push(data.clone());
                }
            }
        }
        self.tr.stick.set(true);
        let item = self.push(Entry::User {
            turn: prompt.turn,
            origin: prompt.origin.clone(),
            heading: self.origin_heading(&prompt.origin),
            text: texts.join("\n\n"),
            attachments: atts,
            images: Vec::new(),
        });
        if !imgs.is_empty() {
            let w = item.downgrade();
            glib::spawn_future_local(async move {
                let mut prevs = Vec::with_capacity(imgs.len());
                for d in imgs {
                    prevs.extend(attach::thumbnail(d).await);
                }
                if let Some(it) = w.upgrade() {
                    it.with_entry_mut(|e| {
                        if let Entry::User { images, .. } = e {
                            *images = prevs;
                        }
                    });
                    it.notify_changed();
                }
            });
        }
        self.refresh_header();
    }

    fn trim_transcript(&self) {
        let items = self.items();
        let note = self.tr.trim_note.borrow().clone();
        let skip = usize::from(note.as_ref().is_some_and(|n| items.first() == Some(n)));
        let items = &items[skip..];
        let mut starts: Vec<_> = items
            .iter()
            .enumerate()
            .filter(|(_, i)| matches!(*i.imp().entry.borrow(), Entry::User { .. }))
            .map(|(k, _)| k)
            .collect();
        if let Some(f) = starts.first_mut() {
            *f = 0;
        }
        let weights: Vec<_> = items.iter().map(TranscriptItem::weight).collect();
        let (mut bytes, mut gone, mut turns) = (weights.iter().sum::<usize>(), 0, starts.len());
        while turns > 1 && (turns >= TRANSCRIPT_MAX_TURNS || bytes > TRANSCRIPT_MAX_BYTES) {
            let end = starts[starts.len() - turns + 1];
            if items[gone..end].iter().any(|i| matches!(&*i.imp().entry.borrow(), Entry::Permission(c) if c.answer == PA::Pending)) { break; }
            bytes -= weights[gone..end].iter().sum::<usize>();
            (gone, turns) = (end, turns - 1);
        }
        if gone == 0 {
            return;
        }
        let dropped: HashSet<_> = items[..gone].iter().cloned().collect();
        let rows: usize = items[..gone]
            .iter()
            .map(|i| {
                let rs = i.imp().rows.take();
                rs.iter().for_each(|r| _ = r.imp().observer.replace(None));
                rs.len()
            })
            .sum();
        let at = note.as_ref().map_or(0, |n| n.imp().rows.borrow().len()) as u32;
        self.rows.splice(
            at,
            u32::try_from(rows).unwrap_or(u32::MAX),
            &[] as &[RowItem],
        );
        self.store.splice(
            skip as u32,
            u32::try_from(gone).unwrap_or(u32::MAX),
            &[] as &[TranscriptItem],
        );
        self.tr
            .tools
            .borrow_mut()
            .retain(|_, i| !dropped.contains(i));
        self.tr
            .permissions
            .borrow_mut()
            .retain(|i| !dropped.contains(i));
        self.tr.dirty.borrow_mut().retain(|i| {
            let k = !dropped.contains(i);
            if !k {
                i.imp().dirty.set(false);
            }
            k
        });
        for s in [&self.tr.summary, &self.tr.plan, &self.tr.stream] {
            if s.borrow().as_ref().is_some_and(|i| dropped.contains(i)) {
                s.replace(None);
            }
        }
        let trimmed = self.tr.trimmed.get() + starts.len() - turns;
        self.tr.trimmed.set(trimmed);
        let text = if trimmed == 1 {
            "An earlier turn is no longer shown here.".into()
        } else {
            format!("{trimmed} earlier turns are no longer shown here.")
        };
        match note {
            Some(n) if skip == 1 => {
                n.with_entry_mut(|e| *e = Entry::Notice(text));
                n.notify_changed();
            }
            _ => {
                let n = TranscriptItem::new(Entry::Notice(text));
                self.store.insert(0, &n);
                let row = RowItem::new(&n, None);
                n.imp().rows.replace(vec![row.clone()]);
                self.rows.insert(0, &row);
                self.tr.trim_note.replace(Some(n));
            }
        }
        glib::timeout_add_local_once(Duration::from_millis(500), crate::heap::trim);
    }

    fn sync_agent(&self, item: &TranscriptItem) {
        let markdown::Update { unchanged, tail } = {
            let e = item.imp().entry.borrow();
            let Entry::Agent { text } = &*e else { return };
            item.imp()
                .markdown
                .borrow_mut()
                .get_or_insert_with(markdown::Incremental::default)
                .update(text)
        };
        let (total, rows, mut added) = (
            unchanged + tail.len(),
            item.imp().rows.borrow().clone(),
            Vec::new(),
        );
        for (i, block) in tail.into_iter().enumerate() {
            match rows.get(unchanged + i) {
                Some(r) => r.set_block(block),
                None => added.push(RowItem::new(item, Some(block))),
            }
        }
        if rows.len() > total {
            for r in &rows[total..] {
                r.imp().observer.replace(None);
            }
            if let Some(first) = self.row_pos(&rows[total]) {
                self.rows
                    .splice(first, (rows.len() - total) as u32, &[] as &[RowItem]);
            }
            item.imp().rows.borrow_mut().truncate(total);
        }
        if !added.is_empty() {
            let n = self.store.n_items();
            let is_tail = n > 0 && self.store.item(n - 1).as_ref() == Some(item.upcast_ref());
            let at = if is_tail {
                self.rows.n_items()
            } else if let Some(last) = rows
                .get(..total.min(rows.len()))
                .and_then(<[RowItem]>::last)
            {
                self.row_pos(last).map_or(self.rows.n_items(), |p| p + 1)
            } else {
                self.position_of(item).map_or(self.rows.n_items(), |at| {
                    (0..at)
                        .rev()
                        .filter_map(|p| self.store.item(p).and_downcast::<TranscriptItem>())
                        .find_map(|b| {
                            self.row_pos(&b.imp().rows.borrow().last()?.clone())
                                .map(|p| p + 1)
                        })
                        .unwrap_or(0)
                })
            };
            item.imp().rows.borrow_mut().extend(added.iter().cloned());
            self.rows.splice(at, 0, &added);
        }
    }

    fn tool_link(
        &self,
        path: &Path,
        line: u32,
        hunk: u64,
        changed: &[(&PathBuf, u32, u64)],
    ) -> Option<ToolLink> {
        let state = self.state.upgrade()?;
        let (mut added, mut removed, mut trunc, mut preview) = (0, 0, false, Vec::new());
        let mut push = |sign: char, raw: &str| {
            if preview.len() >= 12 {
                trunc = true;
                return;
            }
            let l = raw.trim_end_matches('\r');
            preview.push((
                sign,
                l.char_indices()
                    .nth(120)
                    .map_or_else(|| l.to_owned(), |(c, _)| format!("{}…", &l[..c])),
            ));
        };
        for &(p, _, id) in changed {
            let Some(doc) = state.workspace.get(p) else {
                continue;
            };
            let rev = doc.review.borrow();
            let Some(h) = rev
                .as_ref()
                .and_then(|r| r.hunks().iter().find(|h| h.id.0 == id))
            else {
                continue;
            };
            (added, removed) = (added + h.cur_lines.len(), removed + h.base_lines.len());
            for l in h.old_text.lines() {
                push('-', l);
            }
            if !h.cur_bytes.is_empty() {
                doc.with_text(|t| {
                    if let Some(sl) = t.get(h.cur_bytes.clone()) {
                        for l in sl.lines() {
                            push('+', l);
                        }
                    }
                });
            }
        }
        if trunc {
            preview.push((' ', "…".into()));
        }
        Some(ToolLink {
            path: path.to_path_buf(),
            line,
            hunk,
            label: format!("{}:{}", review_ui::relative_name(&state, path), line + 1),
            added,
            removed,
            extra_hunks: changed.len().saturating_sub(1),
            preview,
        })
    }

    fn activate_tool(self: &Rc<Self>, id: &str) {
        let Some(st) = self.state.upgrade() else {
            return;
        };
        let Some((compile, link)) = self.tr.tools.borrow().get(id).and_then(|it| {
            it.with_entry(|e| match e {
                Entry::Tool(c) => Some((
                    lemma_tool(&c.title) == Some("compile") && c.link.is_none(),
                    c.link.as_ref().map(|l| (l.path.clone(), l.line, l.hunk)),
                )),
                _ => None,
            })
        }) else {
            return;
        };
        if compile {
            crate::diagnostics_panel::reveal(&st);
            return;
        }
        let Some((path, def_line, hunk)) = link else {
            return;
        };
        let line = st
            .workspace
            .get(&path)
            .and_then(|d| {
                d.review
                    .borrow()
                    .as_ref()?
                    .hunks()
                    .iter()
                    .find(|h| h.id.0 == hunk)
                    .map(|h| h.cur_lines.start)
            })
            .unwrap_or(def_line);
        match st.workspace.get(&path) {
            Some(doc) => review_ui::show_line(&st, &doc, line),
            None => {
                glib::spawn_future_local(async move {
                    if let Err(e) =
                        crate::diagnostics_panel::open_at_line(&st, &path, Some(line + 1)).await
                    {
                        st.toast(&e);
                    }
                });
            }
        }
    }

    fn permission_request(self: &Rc<Self>, request: u64, title: &str, options: &[PermOption]) {
        let mut offered = offered_options(options);
        if offered.is_empty() {
            offered = options
                .iter()
                .filter(|o| o.kind.starts_with("reject"))
                .cloned()
                .collect();
        }
        let it = self.push(Entry::Permission(PermissionCard {
            request,
            title: title.into(),
            options: offered,
            answer: PA::Pending,
        }));
        self.tr.permissions.borrow_mut().push(it);
        self.list.announce(
            &format!("{} asks for permission: {title}", self.agent_label()),
            gtk::AccessibleAnnouncementPriority::Medium,
        );
        if let Some(st) = self.state.upgrade() {
            let sp = &st.agent.split;
            if sp.is_collapsed() && !sp.shows_sidebar() && self.typing_outside() {
                if let Some(old) = self.comp.permission_toast.take() {
                    old.dismiss();
                }
                let mut short: String = title.chars().take(80).collect();
                if short.len() < title.len() {
                    short.push('…');
                }
                let t = set!(adw::Toast::new(&format!("{} asks for permission: {short}", self.agent_label())); set_use_markup(false), set_button_label(Some("Answer")), set_action_name(Some("win.agent-focus")), set_timeout(0), set_priority(adw::ToastPriority::High));
                st.toasts.add_toast(t.clone());
                self.comp.permission_toast.replace(Some(t));
            } else {
                sp.set_show_sidebar(true);
                if sp.is_collapsed() && (!self.focus_in_panel() || self.stop_focused()) {
                    self.focus_best();
                }
            }
        }
        if self.prompt_focused() && self.prompt_empty() {
            self.schedule_card_focus(request, true);
        }
    }

    fn key_pressed(
        &self,
        keyval: gtk::gdk::Key,
        state: gtk::gdk::ModifierType,
    ) -> glib::Propagation {
        use gtk::gdk::ModifierType as M;
        if state.intersects(M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK) || self.prompt_focused()
        {
            return glib::Propagation::Proceed;
        }
        let focus = self.focus_widget();
        let key = match keyval.to_lower().to_unicode() {
            Some('y') if state.contains(M::SHIFT_MASK) => 'Y',
            Some(c @ ('y' | 'n')) => c,
            _ => return glib::Propagation::Proceed,
        };
        if self
            .comp
            .auto_focus
            .borrow()
            .as_ref()
            .is_some_and(|(w, at)| {
                at.elapsed() < AUTO_FOCUS_GRACE
                    && w.upgrade().is_some_and(|w| focus.as_ref() == Some(&w))
            })
        {
            self.list.error_bell();
            return glib::Propagation::Stop;
        }
        let req = focus.and_then(|f| f.widget_name().strip_prefix("permission-")?.parse().ok());
        let Some((_, card)) = self.find_pending(req, None) else {
            return glib::Propagation::Proceed;
        };
        match permission_keys(&card.options)
            .into_iter()
            .find(|(k, _)| *k == key)
        {
            Some((_, id)) => self.resolve_permission(card.request, Some(id), true),
            None => self.list.error_bell(),
        }
        glib::Propagation::Stop
    }

    fn refresh_ring(&self) {
        let Some((used, size)) = self.sess.usage.get() else {
            self.ring.set_visible(false);
            self.ring_label.set_visible(false);
            self.usage_context_box.set_visible(false);
            self.refresh_usage_btn();
            return;
        };
        let frac = if size == 0 {
            0.0
        } else {
            (used as f64 / size as f64).clamp(0.0, 1.0)
        };
        let pct = frac * 100.0;
        let tip = format!(
            "Context: {} of {} tokens ({pct:.0}%)",
            group_digits(used),
            group_digits(size)
        );
        set!(&self.ring; set_visible(true), set_tooltip_text(Some(&tip)), remove_css_class("warning"), remove_css_class("error"));
        self.ring.update_property(&[
            gtk::accessible::Property::Label("Context used"),
            gtk::accessible::Property::ValueMin(0.0),
            gtk::accessible::Property::ValueMax(100.0),
            gtk::accessible::Property::ValueNow(pct.round()),
            gtk::accessible::Property::ValueText(&tip),
        ]);
        if frac >= 0.95 {
            self.ring.add_css_class("error");
        } else if frac >= 0.8 {
            self.ring.add_css_class("warning");
        }
        set!(&self.ring_label; set_text(&format!("{pct:.0}%")), set_tooltip_text(Some(&tip)), set_visible(true));
        self.usage_detail_label.set_text(&format!(
            "{} / {} tokens ({pct:.0}%)",
            group_digits(used),
            group_digits(size)
        ));
        self.usage_bar.set_fraction(frac);
        self.usage_context_box.set_visible(true);
        self.usage_button.set_tooltip_text(Some(&tip));
        self.refresh_usage_btn();
        self.ring.queue_draw();
    }

    fn prompt_key(
        self: &Rc<Self>,
        k: gtk::gdk::Key,
        st: gtk::gdk::ModifierType,
    ) -> glib::Propagation {
        use gtk::gdk::{Key, ModifierType as M};
        if self.comp.preedit.get() {
            return glib::Propagation::Proceed;
        }
        if self.suggest_revealer.reveals_child() && !self.comp.suggestions.borrow().is_empty() {
            match k {
                Key::Up | Key::KP_Up | Key::Down | Key::KP_Down => {
                    let n = self.comp.suggestions.borrow().len() as i32;
                    let cur = self.suggest_list.selected_row().map_or(-1, |r| r.index());
                    let d = if matches!(k, Key::Down | Key::KP_Down) {
                        1
                    } else {
                        -1
                    };
                    if let Some(r) = self.suggest_list.row_at_index((cur + d).rem_euclid(n)) {
                        self.suggest_list.select_row(Some(&r));
                    }
                    return glib::Propagation::Stop;
                }
                Key::Tab | Key::Return | Key::KP_Enter | Key::ISO_Enter => {
                    self.accept_suggestion(
                        self.suggest_list
                            .selected_row()
                            .map_or(0, |r| usize::try_from(r.index()).unwrap_or(0)),
                    );
                    return glib::Propagation::Stop;
                }
                Key::Escape => {
                    self.hide_suggestions();
                    return glib::Propagation::Stop;
                }
                _ => {}
            }
        }
        let mods = st.intersects(
            M::SHIFT_MASK | M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK,
        );
        if k == Key::Escape
            && !mods
            && self.prompt_empty()
            && !self.ctrl().is_some_and(|c| is_busy(&c))
            && let Some(ed) = self.state.upgrade().and_then(|s| s.active_editor())
        {
            ed.view().grab_focus();
            return glib::Propagation::Stop;
        }
        let older = matches!(k, Key::Up | Key::KP_Up);
        if (older || matches!(k, Key::Down | Key::KP_Down)) && !mods && self.recall(older) {
            return glib::Propagation::Stop;
        }
        if matches!(k, Key::Return | Key::KP_Enter | Key::ISO_Enter) && !st.contains(M::SHIFT_MASK)
        {
            self.send_from_box();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    }

    fn recall(&self, older: bool) -> bool {
        let (buf, rec) = (self.prompt.buffer(), self.comp.recalled.get());
        if rec.is_none() && buf.char_count() > 0 {
            return false;
        }
        let mut cur = buf.iter_at_mark(&buf.get_insert());
        let edge = if older {
            if !self.prompt.starts_display_line(&cur) {
                self.prompt.backward_display_line_start(&mut cur);
            }
            cur.is_start()
        } else {
            if !cur.ends_line() {
                self.prompt.forward_display_line_end(&mut cur);
            }
            cur.is_end()
        };
        if !edge {
            return false;
        }
        let len = self.comp.history.borrow().len();
        let next = match (rec, older) {
            (None, true) if len > 0 => Some(len - 1),
            (Some(i), true) if i > 0 => Some(i - 1),
            (Some(i), false) if i + 1 < len => Some(i + 1),
            (Some(_), false) => None,
            _ => return false,
        };
        let text = next
            .and_then(|i| self.comp.history.borrow().get(i).cloned())
            .unwrap_or_default();
        self.comp.recalled.set(next);
        self.comp.recalling.set(true);
        buf.set_text(&text);
        buf.place_cursor(&if older {
            buf.end_iter()
        } else {
            buf.start_iter()
        });
        self.comp.recalling.set(false);
        self.prompt.scroll_mark_onscreen(&buf.get_insert());
        true
    }

    fn send_from_box(self: &Rc<Self>) {
        let trimmed = self.prompt_text();
        let trimmed = trimmed.trim();
        if trimmed.is_empty() && self.comp.attachments.borrow().is_empty() {
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if self.ctrl().is_some_and(|c| is_busy(&c)) {
            state.toast(&format!(
                "{} is still working on the last request; wait for it or press Stop",
                self.agent_label()
            ));
            return;
        }
        if self.comp.attaching.get() > 0 {
            state.toast("The attachments are still being read; send again in a moment");
            return;
        }
        let text = trimmed.to_owned();
        self.prompt.buffer().set_text("");
        self.hide_suggestions();
        self.comp.pending_prompt.replace(Some(text.clone()));
        let atts = self.comp.attachments.take();
        self.comp.pending_attachments.replace(atts.clone());
        self.refresh_attachments();
        let ms = mentions(&text);
        if ms.is_empty() {
            let mut blocks: Vec<_> = (!text.is_empty())
                .then(|| PromptBlock::Text(text.clone()))
                .into_iter()
                .collect();
            blocks.extend(atts.into_iter().map(|a| a.block));
            if send_prompt(&state, blocks, PromptOrigin::Panel) {
                self.remember(&text);
            } else {
                self.restore_pending_prompt();
            }
            return;
        }
        let (sent, weak) = (text.clone(), Rc::downgrade(self));
        glib::spawn_future_local(async move {
            let mut blocks: Vec<_> = (!text.is_empty())
                .then_some(PromptBlock::Text(text))
                .into_iter()
                .collect();
            for m in ms {
                match attachment(&state, &m).await {
                    Ok(Some(b)) => blocks.push(b),
                    Ok(None) => {}
                    Err(e) => state.toast(&e),
                }
            }
            blocks.extend(atts.into_iter().map(|a| a.block));
            if let Some(i) = weak.upgrade() {
                if send_prompt(&state, blocks, PromptOrigin::Panel) {
                    i.remember(&sent);
                } else {
                    i.restore_pending_prompt();
                }
            }
        });
    }

    fn choose_files(self: &Rc<Self>) {
        let Some(st) = self.state.upgrade() else {
            return;
        };
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        let mk = |n, m: &[&str], p: Option<&str>| {
            let f = set!(gtk::FileFilter::new(); set_name(Some(n)));
            for x in m {
                f.add_mime_type(x);
            }
            if let Some(p) = p {
                f.add_pattern(p);
            }
            f
        };
        let sup = mk(
            "Images, PDFs and Text Files",
            &["image/*", "application/pdf", "text/*"],
            None,
        );
        filters.append(&sup);
        filters.append(&mk("Images", &["image/*"], None));
        filters.append(&mk("All Files", &[], Some("*")));
        let dlg = gtk::FileDialog::builder()
            .title("Attach Files")
            .accept_label("_Attach")
            .modal(true)
            .filters(&filters)
            .default_filter(&sup)
            .initial_folder(&gio::File::for_path(st.workspace.root().path()))
            .build();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(m) = dlg.open_multiple_future(Some(&st.window)).await else {
                return;
            };
            let files = (0..m.n_items())
                .filter_map(|i| m.item(i).and_downcast())
                .collect();
            if let Some(i) = weak.upgrade() {
                i.attach_files(files);
                i.prompt.grab_focus();
            }
        });
    }

    fn paste_attachments(self: &Rc<Self>, image: bool) {
        let (cb, weak) = (self.prompt.clipboard(), Rc::downgrade(self));
        glib::spawn_future_local(async move {
            if image {
                let tex = cb.read_texture_future().await;
                if let Some(i) = weak.upgrade() {
                    match tex {
                        Ok(Some(t)) => i.attach_texture(t, "Pasted image"),
                        _ => i.toast("Cannot read the image on the clipboard"),
                    }
                }
                return;
            }
            let files = cb
                .read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT)
                .await
                .ok()
                .and_then(|v| v.get::<gdk::FileList>().ok())
                .map(|l| l.files())
                .unwrap_or_default();
            if !files.is_empty() && files.iter().all(|f| f.path().is_some()) {
                if let Some(i) = weak.upgrade() {
                    i.attach_files(files);
                }
                return;
            }
            if let (Some(i), Ok(Some(t))) = (weak.upgrade(), cb.read_text_future().await) {
                let b = i.prompt.buffer();
                b.delete_selection(true, true);
                b.insert_interactive_at_cursor(&t, true);
                i.prompt.scroll_mark_onscreen(&b.get_insert());
            }
        });
    }

    fn update_suggestions(self: &Rc<Self>) {
        let tok = self
            .comp
            .recalled
            .get()
            .is_none()
            .then(|| {
                let b = self.prompt.buffer();
                let before = b
                    .text(&b.start_iter(), &b.iter_at_mark(&b.get_insert()), false)
                    .to_string();
                if let Some(r) = before.strip_prefix('/')
                    && !r.contains(char::is_whitespace)
                {
                    return Some((0, TokenKind::Command, r.to_owned()));
                }
                let s = before
                    .char_indices()
                    .rev()
                    .find(|(_, c)| c.is_whitespace())
                    .map_or(0, |(i, c)| i + c.len_utf8());
                Some((
                    before[..s].chars().count() as i32,
                    TokenKind::File,
                    before[s..].strip_prefix('@')?.to_owned(),
                ))
            })
            .flatten();
        let Some((off, kind, q)) = tok else {
            self.hide_suggestions();
            return;
        };
        let suggs = match kind {
            TokenKind::Command => {
                let ql = q.to_lowercase();
                self.sess
                    .commands
                    .borrow()
                    .iter()
                    .filter(|(n, _)| n.to_lowercase().starts_with(&ql))
                    .take(MAX_SUGGESTIONS)
                    .map(|(n, d)| Suggestion {
                        label: format!("/{n}"),
                        detail: d.clone(),
                        insert: format!("/{n} "),
                    })
                    .collect()
            }
            TokenKind::File => self
                .project_files()
                .map(|fs| {
                    match_files(&fs, &q)
                        .into_iter()
                        .map(|p| Suggestion {
                            insert: format!("@{p} "),
                            label: p,
                            detail: String::new(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };
        self.comp.token.set(Some((off, kind)));
        self.show_suggestions(suggs);
    }

    fn backend_switched(self: &Rc<Self>, b: B, adopted: bool) {
        self.bui.st.deferred.set(false);
        self.bui.st.shown.set(b);
        let resumable = !adopted
            && self
                .ctrl()
                .is_some_and(|c| c.bridge().resumable_session().is_some());
        if !adopted {
            self.life.start_gen.set(self.life.start_gen.get() + 1);
            self.life.starting.set(false);
            if self.command(&PanelCommand::SwitchBackend(b))
                && let Some(c) = self.ctrl()
            {
                c.stop();
            }
            self.reset_usage();
            self.life.user_stopped.set(false);
            self.life
                .login_hint_gen
                .set(self.life.login_hint_gen.get().wrapping_add(1));
            self.life.login_hint_pending.set(false);
            self.hint.set_reveal_child(false);
            self.show_setup(SetupState::Hidden);
        }
        install::clear_last_result();
        self.sess.agent_name.replace(String::new());
        self.sess.options.replace(Vec::new());
        self.sess.modes.replace(Vec::new());
        self.pickers.set_visible(false);
        if adopted {
            self.sync_backend_picker();
        } else {
            self.refresh_header();
            self.refresh_key_status();
            if let Some(st) = self.state.upgrade() {
                super::quick::agent_changed(&st);
            }
        }
        let name = self.with_cfg(|c| super::bridge::backend_name(b, c));
        self.push(Entry::Notice(format!(
            "Switched to {name}. It starts {}with your next prompt.",
            if resumable { "a new conversation " } else { "" }
        )));
    }
}

async fn attachment(state: &Rc<WindowState>, rel: &str) -> Result<Option<PromptBlock>, String> {
    let Ok(path) = state.workspace.root().resolve(Path::new(rel)) else {
        return Ok(None);
    };
    let file = gio::File::for_path(&path);
    let size = match file
        .query_info_future(
            "standard::type,standard::size",
            gio::FileQueryInfoFlags::NONE,
            glib::Priority::DEFAULT,
        )
        .await
    {
        Ok(i) if i.file_type() == gio::FileType::Regular => {
            u64::try_from(i.size()).unwrap_or(u64::MAX)
        }
        _ => return Ok(None),
    };
    let text = match state.workspace.get(&path) {
        Some(doc) => doc.text(),
        None if size > MAX_ATTACHMENT as u64 => {
            return Err(format!("{rel} is too large to attach"));
        }
        None => {
            let (b, _) = file
                .load_contents_future()
                .await
                .map_err(|e| format!("Could not attach {rel}: {e}"))?;
            if b.len() > MAX_ATTACHMENT {
                return Err(format!("{rel} is too large to attach"));
            }
            String::from_utf8(b.to_vec())
                .map_err(|_| format!("{rel} is not a text file; it was not attached"))?
        }
    };
    if text.len() > MAX_ATTACHMENT {
        return Err(format!("{rel} is too large to attach"));
    }
    let uri = glib::filename_to_uri(&path, None)
        .map(String::from)
        .unwrap_or_else(|_| format!("file://{}", lemma_core::agent_path(&path)));
    Ok(Some(PromptBlock::Resource {
        uri,
        mime: mime_for(&path).into(),
        text,
    }))
}

pub fn list_project_files(root: &Path) -> Vec<String> {
    let (mut out, mut stack, mut visited) = (Vec::new(), vec![root.to_path_buf()], 0usize);
    'walk: while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for e in entries {
            visited += 1;
            if visited > MAX_FILES * 10 || out.len() >= MAX_FILES {
                break 'walk;
            }
            let n = e.file_name();
            let n = n.to_string_lossy();
            if n.starts_with('.') || n == "node_modules" {
                continue;
            }
            let Ok(k) = e.file_type() else { continue };
            let p = e.path();
            if k.is_dir() {
                stack.push(p);
            } else if k.is_file()
                && p.extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| TEXT_EXTS.split(' ').any(|e| e.eq_ignore_ascii_case(x)))
                && let Ok(rel) = p.strip_prefix(root)
            {
                out.push(lemma_core::agent_path(rel));
            }
        }
    }
    out.sort();
    out
}

const CSS: &str = "
.lemma-agent-header { padding: 6px 6px 4px 12px; border-bottom: 1px solid var(--border-color); }
.lemma-agent-header dropdown > button { padding: 2px 6px; min-height: 24px; font-size: 0.9em; }
.lemma-agent-usage-btn > button { padding: 2px 6px; min-height: 24px; min-width: 24px; }
.lemma-agent-transcript { background: none; } .lemma-agent-transcript > row { padding: 4px 10px; background: none; }
.lemma-agent-transcript > row:hover, .lemma-agent-transcript > row:selected { background: none; }
.lemma-agent-user { margin-top: 8px; background-color: color-mix(in srgb, var(--accent-bg-color) 12%, transparent); border-radius: 8px; padding: 6px 10px; }
.lemma-agent-message label { line-height: 1.35; } .lemma-md-heading { margin-top: 6px; } .lemma-agent-thought { font-style: italic; }
.lemma-md-code { border: 1px solid var(--border-color); background-color: alpha(currentColor, 0.06); border-radius: 8px; padding: 4px 8px 6px 8px; }
.lemma-md-code-text { font-size: 0.92em; } .lemma-md-math-text { font-size: 0.94em; } .lemma-md-copy { min-height: 22px; min-width: 22px; padding: 0; }
.lemma-md-math { border: 1px solid var(--border-color); border-left: 3px solid color-mix(in srgb, var(--accent-color) 65%, transparent); background-color: alpha(currentColor, 0.04); border-radius: 8px; padding: 6px 8px 6px 10px; }
.lemma-md-quote { border-left: 3px solid alpha(currentColor, 0.25); padding-left: 8px; } .lemma-md-table { border: 1px solid var(--border-color); border-radius: 6px; }
.lemma-md-table label { padding: 4px 8px; border-bottom: 1px solid color-mix(in srgb, var(--border-color) 65%, transparent); border-right: 1px solid color-mix(in srgb, var(--border-color) 45%, transparent); }
.lemma-md-table label.lemma-md-table-head { background-color: alpha(currentColor, 0.06); border-bottom: 1px solid var(--border-color); }
.lemma-tool-card { padding: 4px 8px; border-radius: 6px; border: 1px solid var(--border-color); background-color: alpha(currentColor, 0.04); }
.lemma-tool-card-clickable:hover, button.lemma-tool-card:hover { background-color: alpha(currentColor, 0.09); border-color: color-mix(in srgb, var(--accent-color) 45%, var(--border-color)); }
.lemma-tool-main { padding: 2px 4px; } .lemma-tool-diff-toggle { min-height: 24px; min-width: 24px; padding: 0; } .lemma-tool-link { color: var(--accent-color); }
.lemma-tool-diff-preview { margin-top: 4px; padding: 4px 6px 2px 6px; border-top: 1px solid var(--border-color); font-size: 0.86em; }
.lemma-diff-add { color: var(--success-color); } .lemma-diff-del { color: var(--error-color); }
.lemma-agent-plan { padding: 6px 10px; border-radius: 8px; border: 1px solid var(--border-color); background-color: alpha(currentColor, 0.04); }
.lemma-permission { padding: 8px 10px; border-radius: 8px; border: 1px solid color-mix(in srgb, var(--warning-color) 60%, transparent); background-color: color-mix(in srgb, var(--warning-color) 8%, transparent); }
.lemma-permission:focus-visible { outline: 2px solid color-mix(in srgb, var(--accent-color) 80%, transparent); outline-offset: -2px; }
.lemma-tool-quiet { padding: 0 8px; } .lemma-agent-notice { font-size: 0.92em; opacity: 0.8; } .lemma-agent-error { color: var(--error-color); }
.lemma-agent-setup { margin: 6px 8px; padding: 8px 10px; border-radius: 8px; border: 1px solid var(--border-color); background-color: alpha(currentColor, 0.05); }
.lemma-agent-setup textview { font-size: 0.85em; background: none; }
.lemma-agent-hint { margin: 0 8px 6px 8px; padding: 6px 8px; border-radius: 8px; background-color: color-mix(in srgb, var(--accent-bg-color) 12%, transparent); }
.lemma-agent-streaming { padding: 4px 12px; border-top: 1px solid var(--border-color); } .lemma-agent-jump-latest { min-width: 32px; min-height: 32px; padding: 0; }
.lemma-agent-prompt-area { padding: 8px 10px 8px 10px; border-top: 1px solid var(--border-color); }
.lemma-agent-prompt { border-radius: 8px; border: 1px solid var(--border-color); background-color: var(--view-bg-color); }
.lemma-agent-prompt:focus-within { border-color: color-mix(in srgb, var(--accent-color) 80%, transparent); }
.lemma-agent-prompt textview, .lemma-agent-prompt textview text { background: none; }
.lemma-agent-composer-bar button, .lemma-agent-composer-bar menubutton > button { min-height: 26px; padding: 2px 6px; }
.lemma-agent-chip { font-size: 0.85em; padding: 1px 6px; border-radius: 4px; background-color: color-mix(in srgb, var(--accent-bg-color) 15%, transparent); }
.lemma-agent-suggest row { padding: 2px 8px; } .lemma-agent-attachments > flowboxchild { padding: 0; }
.lemma-agent-attachment { font-size: 0.85em; padding: 2px 2px 2px 4px; border-radius: 6px; background-color: alpha(currentColor, 0.07); }
.lemma-agent-attachment button { min-height: 20px; min-width: 20px; padding: 0; } .lemma-agent-attachment-preview { border-radius: 4px; }
.lemma-agent-user-images picture { border-radius: 6px; } .lemma-agent-content:drop(active) .lemma-agent-prompt { border-color: var(--accent-color); }
.lemma-agent-ring.warning { color: var(--warning-color); } .lemma-agent-ring.error { color: var(--error-color); }
";

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(id: &str, kind: &str) -> PermOption {
        PermOption {
            id: id.into(),
            name: id.into(),
            kind: kind.into(),
        }
    }

    #[test]
    #[rustfmt::skip]
    fn panel_helpers() {
        let opts = [opt("allow-once", "allow_once"), opt("allow-with-updates", "allow_always"), opt("reject", "reject_once")];
        assert_eq!(permission_keys(&opts), [('y', "allow-once".into()), ('Y', "allow-with-updates".into()), ('n', "reject".into())]);
        let plan = [opt("exit-plan-clear-auto", "allow_always"), opt("exit-plan-auto", "allow_always"), opt("exit-plan-bypass", "allow_always"), opt("exit-plan-accept-edits", "allow_always"), opt("exit-plan-default", "allow_once"), opt("reject", "reject_once")];
        let off = offered_options(&plan);
        assert_eq!(off.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(), ["exit-plan-default", "reject"]);
        assert_eq!(permission_keys(&off), [('y', "exit-plan-default".into()), ('n', "reject".into())]);
        assert_eq!(tool_display("mcp__lemma__edit", "other"), ("Edit".into(), "document-edit-symbolic"));
        assert_eq!(tool_display("mcp__other__thing", "fetch"), ("other: thing".into(), "image-x-generic-symbolic"));
        assert_eq!(tool_display("`ls -la`", "execute"), ("`ls -la`".into(), "utilities-terminal-symbolic"));
        assert!(is_edit_tool("mcp__lemma__write", "other") && !is_edit_tool("mcp__lemma__read_file", "read") && is_edit_tool("mcp.lemma.edit", "execute"));
        assert_eq!((tool_display("mcp.lemma.compile", "execute").0.as_str(), tool_display("lemma__read_file", "other").0.as_str(), tool_display("mcp.github.search", "other").0.as_str()), ("Compile", "Read file", "github: search"));
        assert_eq!((lemma_tool("lemma.nothing"), lemma_tool("lemmas.edit")), (None, None));
        for t in LEMMA_TOOLS.iter().map(|(t, _, _)| format!("mcp__lemma__{t}")).chain(BUILTIN_TOOLS.iter().map(|(t, _, _)| (*t).to_owned())) {
            let (n, ic) = tool_display(&t, "other");
            assert!(n != t && !n.contains("__") && ic != "system-run-symbolic", "{t}: {n}/{ic}");
        }
        assert_eq!((tool_display("ToolSearch", "other"), tool_display("WebFetch", "fetch"), tool_display("Read /home/u/main.tex", "read")), (("Loading tools".into(), "system-search-symbolic"), ("Fetch a web page".into(), "web-browser-symbolic"), ("Read /home/u/main.tex".into(), "document-open-symbolic")));
        assert!(is_quiet_tool("ToolSearch") && !is_quiet_tool("Bash") && tool_display("Bash", "execute").0 == "Run a command" && tool_display("a\0b", "other").0 == "a\u{FFFD}b");
        assert_eq!((chunk_text("", 2, 100), chunk_text("a\nb\nc", 2, 100), chunk_text("a\nb\nc\nd\n", 2, 100), chunk_text("aaaa\nb\nc", 9, 4)), (vec![""], vec!["a\nb", "c"], vec!["a\nb", "c\nd\n"], vec!["aaaa", "b\nc"]));
        let text: String = (0..100).map(|i| format!("line {i}\n")).collect();
        for end in 1..text.len() { let (a, b) = (chunk_text(&text[..end], 16, 1500), chunk_text(&text, 16, 1500)); assert_eq!(a[..a.len() - 1], b[..a.len() - 1]); }
        assert_eq!(mentions("look at @main.tex, and @chapters/yoneda.tex. Also @main.tex! me@x.org"), ["main.tex", "chapters/yoneda.tex"]);
        assert!(mentions("no @ here").is_empty());
        for (i, e) in [("main.tex:12", ("main.tex", Some(12))), ("a/b.tex#L3-L5", ("a/b.tex", Some(3))), ("a/b.tex", ("a/b.tex", None)), ("C:/p/a.tex", ("C:/p/a.tex", None)), ("C:/p/a.tex:12", ("C:/p/a.tex", Some(12))), (r"C:\p\a.tex:12", (r"C:\p\a.tex", Some(12)))] { assert_eq!(split_line(i), e); }
        assert_eq!((group_digits(41250).as_str(), group_digits(200000).as_str(), group_digits(999).as_str()), ("41,250", "200,000", "999"));
        assert_eq!((summary_text(1, 1).as_str(), summary_text(2, 4).as_str()), ("1 change in 1 file to review", "4 changes in 2 files to review"));
        let files: Vec<String> = ["chapters/yoneda.tex", "main.tex", "refs.bib", "notes.md"].map(String::from).to_vec();
        assert_eq!((match_files(&files, "")[0].as_str(), match_files(&files, "yon")[0].as_str(), match_files(&files, "bib")[0].as_str()), ("main.tex", "chapters/yoneda.tex", "refs.bib"));
        assert!(match_files(&files, "zzzzq").is_empty() && match_files(&files, "chapters/yon")[0] == "chapters/yoneda.tex");
        if cfg!(windows) { assert_eq!(match_files(&files, r"chapters\yon")[0], "chapters/yoneda.tex"); }
    }
}
