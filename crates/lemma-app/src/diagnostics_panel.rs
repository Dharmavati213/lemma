//! Build diagnostics & section findings (Lint, References): Problems sidebar page,
//! gutter marks, underline tags, in-editor diagnostic hover, quick fixes, and build log viewer.

mod rows;

use crate::document::{DocRef, Document, ObserverId};
use crate::editor::{Editor, hover, remove_tag_everywhere};
use crate::ui::{add_action, icon_button};
use crate::weak_cb;
use crate::window::{PAGE_PROBLEMS, WindowState};
use crate::workspace::normalize;
use adw::prelude::*;
use lemma_core::{DiagSource, Diagnostic, Severity};
use rows::{DiagId, Group, HeaderWidgets, Heading, Row, RowsModel};
use sourceview5::prelude::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

const HOVER_PRIORITY: i32 = 350;
const MAX_LOG_BYTES: u64 = 4 << 20;
const TOGGLE_WIDTH: i32 = 22;
const FILTER_ALL: &str = "all";
const FILTER_BUILD: &str = "build";

pub const ERROR_CATEGORY: &str = "lemma-error";
pub const WARNING_CATEGORY: &str = "lemma-warning";
pub const ERROR_TAG: &str = "lemma-diag-error";
pub const WARNING_TAG: &str = "lemma-diag-warning";
pub const MAX_SECTION_ROWS: usize = 500;

const ERROR_ICON: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><circle cx="8" cy="8" r="6.5" fill="#e01b24"/><rect x="4.5" y="7" width="7" height="2" rx="1" fill="#fff"/></svg>"##;
const WARNING_ICON: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path d="M8 2 14.5 14H1.5Z" fill="#e5a50a" stroke="#e5a50a" stroke-width="1.5" stroke-linejoin="round"/><rect x="7.15" y="6" width="1.7" height="4.5" rx=".85" fill="#241f31"/><circle cx="8" cy="12.2" r=".95" fill="#241f31"/></svg>"##;

pub(crate) const CSS: &str = ".lemma-problems-toolbar{margin:6px 8px 2px 12px;}.lemma-problems>header{padding:0;font-weight:normal;}.lemma-problems-heading{margin:20px 12px 6px 12px;}.lemma-problems-heading.first{margin-top:10px;}.lemma-problems-header{margin:10px 8px 2px 8px;}.lemma-problems row{padding-top:3px;padding-bottom:3px;}.lemma-problems-filter{margin:8px 10px 2px 10px;}.lemma-problems-section{margin:16px 12px 0 12px;}.lemma-problem-details{margin:4px 0 2px 24px;}.lemma-problem-details button{padding:3px 10px;min-height:26px;}.lemma-problem-toggle{min-width:22px;min-height:22px;padding:0;margin:-2px 0;}.lemma-problems-more{margin:4px 2px;}";
const DARK_ERR: (f32, f32, f32) = (246.0 / 255.0, 97.0 / 255.0, 81.0 / 255.0);

const GENERATED_EXTS: &[&str] = &[
    "aux", "bbl", "toc", "lof", "lot", "out", "nav", "snm", "ind", "gls", "glo", "idx", "bcf",
];
const ACCELS: &[(&str, &[&str])] = &[
    ("win.problem-next", &["F4"]),
    ("win.problem-prev", &["<Shift>F4"]),
    ("win.quick-fix", &["<Control>period"]),
];

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}
macro_rules! pack {
    ($ori:ident, $sp:expr, [$($c:expr),*], $($w:expr),* $(,)?) => {{
        let b = gtk::Box::new(gtk::Orientation::$ori, $sp);
        $(b.add_css_class($c);)*
        $(b.append($w);)*
        b
    }};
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
macro_rules! compact {
    ($($item:item)*) => { $($item)* };
}

// ───────────────────────── Public types ─────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub path: PathBuf,
    pub line: Option<u32>,
    pub severity: Severity,
    pub message: String,
    pub context: Option<String>,
    pub source: DiagSource,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProblemFilter {
    #[default]
    All,
    Build,
    Source(DiagSource),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub problem: Problem,
    pub columns: Option<Range<u32>>,
    pub code: Option<u32>,
}

pub type FindingRunFn = dyn Fn(&Rc<WindowState>, &Finding);

#[derive(Clone)]
pub struct FindingAction {
    pub label: String,
    pub tooltip: Option<String>,
    pub run: Rc<FindingRunFn>,
}

impl std::fmt::Debug for FindingAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FindingAction")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

type FindingActionsFn = dyn Fn(&Finding) -> Vec<FindingAction>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FindingStyle {
    pub tag: &'static str,
    pub color: (f32, f32, f32, f32),
}

// ───────────────────────── Pure helpers & line tracking ─────────────────────────

type LineChange = (u32, u32, u32);
struct DocGuard(Weak<Document>, ObserverId);
impl Drop for DocGuard {
    fn drop(&mut self) {
        if let Some(d) = self.0.upgrade() {
            d.disconnect(self.1);
        }
    }
}

type JournalEntry = (DocGuard, Rc<RefCell<Vec<LineChange>>>);

pub struct EditJournal {
    docs: HashMap<PathBuf, JournalEntry>,
}

compact! {
    impl EditJournal {
        pub fn start(documents: &[DocRef]) -> Self {
            Self {
                docs: documents.iter().map(|doc| {
                    let ch = Rc::new(RefCell::new(Vec::new()));
                    let sink = Rc::downgrade(&ch);
                    let obs = doc.connect_lines_changed(move |f, r, a| if let Some(s) = sink.upgrade() { s.borrow_mut().push((f, r, a)); });
                    (doc.path().to_path_buf(), (DocGuard(Rc::downgrade(doc), obs), ch))
                }).collect(),
            }
        }
    }
    pub fn problems_from(diagnostics: &[Diagnostic], root: &Path, outdir: &str) -> Vec<Problem> {
        let root = normalize(root);
        let rdir = root.parent().map(Path::to_path_buf).unwrap_or_default();
        let odir = crate::fsutil::clean_path(&rdir.join(outdir));
        let sep = !rdir.starts_with(&odir);
        let (mut tgts, mut tids, mut map) = (Vec::new(), HashMap::new(), HashMap::new());
        let mut out = Vec::with_capacity(diagnostics.len());
        for d in diagnostics {
            let (tid, mv) = map.entry(d.path.as_path()).or_insert_with(|| {
                let p = normalize(&d.path);
                let is_gen = (sep && p.starts_with(&odir)) || p.extension().and_then(|e| e.to_str()).is_some_and(|e| GENERATED_EXTS.contains(&e));
                let mv = (is_gen || !p.starts_with(&rdir)).then(|| p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into()));
                let t = if mv.is_some() { root.clone() } else { p };
                let id = *tids.entry(t.clone()).or_insert_with(|| { tgts.push(t); tgts.len() - 1 });
                (id, mv)
            });
            let (path, line, context) = match mv {
                Some(n) => (root.clone(), None, Some(d.context.as_ref().map_or_else(|| format!("in {n}"), |c| format!("in {n}: {c}")))),
                None => (tgts[*tid].clone(), d.line, d.context.clone()),
            };
            out.push((*tid, Problem { path, line, severity: d.severity, message: d.message.clone(), context, source: d.source }));
        }
        let mut worst = vec![u8::MAX; tgts.len()];
        for (t, p) in &out { worst[*t] = worst[*t].min(sev_rank(p.severity)); }
        let mut ord: Vec<usize> = (0..tgts.len()).collect();
        ord.sort_by(|&a, &b| (worst[a], tgts[a] != root, &tgts[a]).cmp(&(worst[b], tgts[b] != root, &tgts[b])));
        let mut rank = vec![0; tgts.len()];
        ord.iter().enumerate().for_each(|(i, &t)| rank[t] = i);
        out.sort_by_key(|(t, p)| (rank[*t], sev_rank(p.severity), p.line));
        let mut ps: Vec<Problem> = out.into_iter().map(|(_, p)| p).collect();
        ps.dedup();
        ps
    }
    fn moved_line(line: u32, (first, rem, add): LineChange) -> u32 {
        let l = line.saturating_sub(1);
        (if l < first { l } else if l >= first.saturating_add(rem) { l - rem + add } else { first }) + 1
    }
    fn track_doc(lines: &Rc<RefCell<Vec<Option<u32>>>>, idxs: Option<Vec<usize>>, path: &Path, journal: Option<&EditJournal>, doc: Option<&DocRef>) -> Option<DocGuard> {
        let rec = journal.and_then(|j| j.docs.get(path));
        if let Some((_, ch)) = rec {
            let (ch, mut ls) = (ch.borrow(), lines.borrow_mut());
            let upd = |l: &mut Option<u32>| *l = l.map(|v| ch.iter().fold(v, |v, &c| moved_line(v, c)));
            match &idxs { Some(is) => is.iter().for_each(|&i| upd(&mut ls[i])), None => ls.iter_mut().for_each(upd) }
        }
        let doc = doc?;
        if !(journal.is_none() || rec.and_then(|(g, _)| g.0.upgrade()).is_some_and(|d| Rc::ptr_eq(&d, doc)) || doc.version() == 0) {
            let mut ls = lines.borrow_mut();
            match &idxs { Some(is) => is.iter().for_each(|&i| ls[i] = None), None => ls.iter_mut().for_each(|l| *l = None) }
            return None;
        }
        let weak = Rc::downgrade(lines);
        let obs = doc.connect_lines_changed(move |f, r, a| if let Some(lines) = weak.upgrade() {
            let mut ls = lines.borrow_mut();
            match &idxs {
                Some(is) => is.iter().for_each(|&i| if let Some(Some(l)) = ls.get_mut(i) { *l = moved_line(*l, (f, r, a)); }),
                None => ls.iter_mut().flatten().for_each(|l| *l = moved_line(*l, (f, r, a))),
            }
        });
        Some(DocGuard(Rc::downgrade(doc), obs))
    }
    fn sev_rank(s: Severity) -> u8 { match s { Severity::Error => 0, Severity::Warning => 1, Severity::BadBox => 2, Severity::Info => 3 } }
    fn sev_icon(s: Severity) -> (&'static str, &'static str) {
        match s { Severity::Error => ("dialog-error-symbolic", "error"), Severity::Warning => ("dialog-warning-symbolic", "warning"), Severity::BadBox => ("format-justify-fill-symbolic", "dim-label"), Severity::Info => ("dialog-information-symbolic", "dim-label") }
    }
    pub fn display_message(message: &str) -> &str {
        let t = message.trim_end().trim_end_matches('.');
        let w = t.trim_end_matches(|c: char| c.is_ascii_digit());
        match w.strip_suffix("on input line ") {
            Some(r) if w.len() < t.len() => r.trim_end().trim_end_matches("; reported").trim_end_matches([';', ',']),
            _ => message,
        }
    }
    pub fn counts(problems: &[Problem]) -> (usize, usize, usize) {
        problems.iter().fold((0, 0, 0), |(e, w, b), p| match p.severity {
            Severity::Error => (e + 1, w, b), Severity::Warning => (e, w + 1, b), Severity::BadBox => (e, w, b + 1), Severity::Info => (e, w, b),
        })
    }
    pub fn summary(errors: usize, warnings: usize, bad_boxes: usize) -> String {
        [(errors, "error", "errors"), (warnings, "warning", "warnings"), (bad_boxes, "bad box", "bad boxes")]
            .into_iter().filter(|(n, ..)| *n > 0).map(|(n, s, p)| format!("{n} {}", if n == 1 { s } else { p })).collect::<Vec<_>>().join(" · ")
    }
    fn filter_name(s: DiagSource) -> String { format!("source-{s:?}").to_lowercase() }
    fn filter_name_of(f: ProblemFilter) -> String { match f { ProblemFilter::All => FILTER_ALL.into(), ProblemFilter::Build => FILTER_BUILD.into(), ProblemFilter::Source(s) => filter_name(s) } }
    fn section_names(s: DiagSource) -> (&'static str, &'static str, &'static str, &'static str) {
        match s { DiagSource::Lint => ("Lint", "Lint (chktex)", "lint warning", "lint warnings"), DiagSource::Labels => ("References", "References", "unresolved reference", "unresolved references"), _ => ("Other", "Other", "problem", "problems") }
    }
    fn mk_label(text: Option<&str>, cls: &[&str], wrap: bool) -> gtk::Label {
        let l = set!(gtk::Label::new(text); set_xalign(0.0), set_css_classes(cls));
        if wrap { l.set_wrap(true); l.set_wrap_mode(pango::WrapMode::WordChar); }
        l
    }
}

// ───────────────────────── Unified Item & Panel state ─────────────────────────

struct Explain {
    text: String,
    has_fix: bool,
    asked: bool,
    fix: Option<(String, String)>,
}

struct Item {
    finding: Finding,
    mark: Option<String>,
    expanded: bool,
    explain: Option<Explain>,
}

struct SectionFile {
    items: Vec<Item>,
    lines: Rc<RefCell<Vec<Option<u32>>>>,
    tracker: Option<DocGuard>,
}

struct Section {
    source: DiagSource,
    files: BTreeMap<PathBuf, SectionFile>,
    rows: Vec<(PathBuf, usize)>,
    style: Option<FindingStyle>,
    actions: Option<Rc<FindingActionsFn>>,
}

struct RowWidgets {
    root: gtk::Box,
    row: RefCell<Option<Row>>,
    icon: gtk::Image,
    message: gtk::Label,
    location: gtk::Label,
    content: gtk::Box,
    toggle: gtk::ToggleButton,
    details: gtk::Revealer,
    more: gtk::Label,
    binding: Cell<bool>,
}

struct PanelUi {
    stack: gtk::Stack,
    page: gtk::Box,
    scroller: gtk::ScrolledWindow,
    filtered_empty: adw::StatusPage,
    view: gtk::ListView,
    model: RowsModel,
    summary: gtk::Label,
    prev_btn: gtk::Button,
    next_btn: gtk::Button,
    filter_bar: gtk::Box,
    filter: adw::ToggleGroup,
    build_empty: gtk::Label,
}

#[derive(Default)]
struct PanelData {
    errors_only: bool,
    filter: ProblemFilter,
    summary_text: String,
    built: bool,
    stale: bool,
    refreshing: bool,
    build: Vec<Item>,
    build_lines: Rc<RefCell<Vec<Option<u32>>>>,
    build_trackers: HashMap<PathBuf, DocGuard>,
    root: PathBuf,
    next_mark: u64,
    build_version: u64,
    listed: Vec<usize>,
    build_rows_ready: bool,
    sections: Vec<Section>,
    at: Option<usize>,
    opening: bool,
    row_widgets: Vec<Weak<RowWidgets>>,
}

pub struct DiagnosticsPanel(Rc<Inner>);

struct Inner {
    state: Weak<WindowState>,
    host: adw::Bin,
    ui: OnceCell<PanelUi>,
    d: RefCell<PanelData>,
    tooltips: Rc<RefCell<HashMap<String, String>>>,
    mark_attrs: OnceCell<(sourceview5::MarkAttributes, sourceview5::MarkAttributes)>,
    holding_top: Rc<Cell<u32>>,
}

compact! {
    impl Item {
        fn from_problem(p: Problem) -> Self { Self::from_finding(Finding { problem: p, columns: None, code: None }) }
        fn from_finding(finding: Finding) -> Self { Self { finding, mark: None, expanded: false, explain: None } }
    }
    impl Section { fn total(&self) -> usize { self.files.values().map(|f| f.items.len()).sum() } }
    impl PanelData {
        fn sec(&self, s: DiagSource) -> Option<&Section> { self.sections.iter().find(|x| x.source == s) }
        fn sec_mut(&mut self, s: DiagSource) -> Option<&mut Section> { self.sections.iter_mut().find(|x| x.source == s) }
        fn item(&self, id: &DiagId) -> Option<&Item> { match id { DiagId::Build(i) => self.build.get(*i), DiagId::Finding(s, p, i) => self.sec(*s)?.files.get(p.as_ref())?.items.get(*i) } }
        fn item_mut(&mut self, id: &DiagId) -> Option<&mut Item> { match id { DiagId::Build(i) => self.build.get_mut(*i), DiagId::Finding(s, p, i) => self.sec_mut(*s)?.files.get_mut(p.as_ref())?.items.get_mut(*i) } }
        fn tracked_line(&self, id: &DiagId) -> Option<u32> {
            match id {
                DiagId::Build(i) => self.build_lines.borrow().get(*i).copied().flatten().or_else(|| self.build.get(*i)?.finding.problem.line),
                DiagId::Finding(s, p, i) => self.sec(*s)?.files.get(p.as_ref())?.lines.borrow().get(*i).copied().flatten(),
            }
        }
    }
    impl RowWidgets {
        fn new(inner: &Rc<Inner>) -> Rc<Self> {
            let icon = set!(gtk::Image::new(); set_valign(gtk::Align::Start));
            let message = set!(mk_label(None, &[], true); set_valign(gtk::Align::Start), set_hexpand(true), set_lines(3), set_ellipsize(pango::EllipsizeMode::End));
            let location = set!(mk_label(None, &["dim-label", "numeric"], false); set_valign(gtk::Align::Start), set_xalign(1.0), set_width_chars(4));
            let toggle = set!(gtk::ToggleButton::new(); set_icon_name("pan-end-symbolic"), set_valign(gtk::Align::Start), set_tooltip_text(Some("Explain and Fix")), set_css_classes(&["flat", "circular", "lemma-problem-toggle"]), set_visible(false));
            toggle.update_property(&[gtk::accessible::Property::Label("Explain and Fix")]);
            let slot = set!(pack!(Horizontal, 0, [], &toggle); set_width_request(TOGGLE_WIDTH), set_valign(gtk::Align::Start));
            let content = pack!(Horizontal, 8, [], &icon, &message, &location, &slot);
            let details = gtk::Revealer::new();
            let more = set!(mk_label(None, &["dim-label", "lemma-problems-more"], true); set_visible(false));
            let root = set!(pack!(Vertical, 0, ["lemma-problem-row"], &content, &details, &more); set_valign(gtk::Align::Center));
            let w = Rc::new(Self { root, row: RefCell::new(None), icon, message, location, content, toggle, details, more, binding: Cell::new(false) });
            let (wi, wr) = (Rc::downgrade(inner), Rc::downgrade(&w));
            w.toggle.connect_toggled(move |b| if let (Some(i), Some(w)) = (wi.upgrade(), wr.upgrade()) && !w.binding.get() { i.toggled(&w, b.is_active()); });
            let click = set!(gtk::GestureClick::new(); set_button(3));
            let (wi, wr) = (Rc::downgrade(inner), Rc::downgrade(&w));
            click.connect_pressed(move |g, _, x, y| if let (Some(i), Some(w)) = (wi.upgrade(), wr.upgrade()) && w.row.borrow().is_some() { g.set_state(gtk::EventSequenceState::Claimed); i.show_context_menu(&w, Some((x, y))); });
            w.root.add_controller(click);
            let press = gtk::GestureLongPress::new();
            let (wi, wr) = (Rc::downgrade(inner), Rc::downgrade(&w));
            press.connect_pressed(move |_, x, y| if let (Some(i), Some(w)) = (wi.upgrade(), wr.upgrade()) { i.show_context_menu(&w, Some((x, y))); });
            w.root.add_controller(press);
            w
        }
        fn set_toggle(&self, toggle: Option<bool>) {
            let Some(on) = toggle else { self.toggle.set_visible(false); return; };
            self.toggle.set_visible(true); self.binding.set(true); self.toggle.set_active(on); self.binding.set(false);
            self.toggle.set_icon_name(if on { "pan-down-symbolic" } else { "pan-end-symbolic" });
        }
        fn set_details(&self, content: Option<gtk::Widget>, animate: bool, show: bool) {
            if !animate || content.is_some() { self.details.set_child(content.as_ref()); }
            self.details.set_transition_type(if animate { gtk::RevealerTransitionType::SlideDown } else { gtk::RevealerTransitionType::None });
            self.details.set_reveal_child(show);
            if animate { self.toggle.set_icon_name(if show { "pan-down-symbolic" } else { "pan-end-symbolic" }); }
        }
    }
}

// ───────────────────────── Public DiagnosticsPanel API ─────────────────────────

compact! {
    impl DiagnosticsPanel {
        pub fn new(state: &Rc<WindowState>) -> Self {
            let host = adw::Bin::new();
            let inner = Rc::new(Inner { state: Rc::downgrade(state), host: host.clone(), ui: OnceCell::new(), d: RefCell::new(PanelData::default()), tooltips: Default::default(), mark_attrs: OnceCell::new(), holding_top: Rc::new(Cell::new(0)) });
            inner.install_host_actions();
            host.connect_map(weak_cb!(&inner, |i, _w| { i.ensure_ui(); if i.d.borrow().stale { i.show_rows(); } }));
            let sid = RefCell::new(Some(adw::StyleManager::default().connect_dark_notify(weak_cb!(&inner, |i, _sm| i.restyle_tags()))));
            state.window.connect_destroy(move |_| if let Some(id) = sid.take() { adw::StyleManager::default().disconnect(id); });
            Self(inner)
        }
        pub fn widget(&self) -> gtk::Widget { self.0.ensure_ui(); self.0.host.clone().upcast() }
        pub fn list_view(&self) -> gtk::ListView { self.0.ensure_ui().view.clone() }
        pub fn problems(&self) -> Vec<Problem> { self.0.d.borrow().build.iter().map(|x| x.finding.problem.clone()).collect() }
        pub fn counts(&self) -> (usize, usize, usize) { counts(&self.problems()) }
        pub fn activate(&self, index: usize) { self.0.open_item(&DiagId::Build(index)); }
        pub fn goto_problem(&self, forward: bool) { self.0.goto_problem(forward); }
        pub fn problem_for_agent(&self, index: usize) -> Option<Problem> { self.0.current_finding(&DiagId::Build(index), None).map(|f| f.problem) }
        pub fn ask_agent(&self, index: usize) { self.0.ask_agent_for(&DiagId::Build(index)); }
        pub fn apply_fix(&self, index: usize) { if let (Some(st), Some(p)) = (self.0.state.upgrade(), self.problem_for_agent(index)) { spawn_apply_fix(&st, p); } }
        pub fn filter(&self) -> ProblemFilter { self.0.d.borrow().filter }
        pub fn shows_filter_bar(&self) -> bool { self.0.d.borrow().sections.iter().any(|s| s.total() > 0) }
        pub fn summary_text(&self) -> String { self.0.d.borrow().summary_text.clone() }
        pub fn listed(&self) -> Vec<usize> { self.0.d.borrow().listed.clone() }
        pub fn is_expanded(&self, index: usize) -> bool { self.0.d.borrow().build.get(index).is_some_and(|x| x.expanded) }
        pub fn explanation(&self, index: usize) -> Option<String> { crate::quickfix::explanation(&self.0.d.borrow().build.get(index)?.finding.problem).map(|e| e.text) }
        pub fn fix_label(&self, index: usize) -> Option<String> { self.0.d.borrow().build.get(index)?.explain.as_ref()?.fix.as_ref().map(|(l, _)| l.clone()) }
        pub fn finding_at(&self, editor: &Editor, offset: usize) -> Option<(Finding, Range<usize>)> { self.0.finding_at(editor, offset) }
        pub fn context_menu(&self, index: usize) -> Option<gio::Menu> { (index < self.0.d.borrow().build.len()).then(|| self.0.menu_for(&DiagId::Build(index))).flatten() }
        pub fn problems_for_agent(&self) -> Vec<Problem> {
            let eds = self.0.editors_by_path();
            (0..self.0.d.borrow().build.len()).filter_map(|i| self.0.current_finding(&DiagId::Build(i), Some(&eds)).map(|f| f.problem)).collect()
        }
        pub fn set(&self, problems: Vec<Problem>, root: &Path) {
            let docs = self.0.state.upgrade().map(|s| s.workspace.documents()).unwrap_or_default();
            self.set_from_build(problems, root, EditJournal::start(&docs));
        }
        pub fn set_from_build(&self, problems: Vec<Problem>, root: &Path, journal: EditJournal) {
            let mut by_path: HashMap<PathBuf, Vec<usize>> = HashMap::new();
            let lines = {
                let mut d = self.0.d.borrow_mut();
                (d.root, d.built, d.build_rows_ready, d.at, d.opening) = (root.to_path_buf(), true, false, None, false);
                d.build_version += 1; d.listed.clear(); d.build_trackers.clear(); self.0.tooltips.borrow_mut().clear();
                for (i, p) in problems.iter().enumerate() { if p.line.is_some() { by_path.entry(p.path.clone()).or_default().push(i); } }
                d.build_lines.replace(problems.iter().map(|p| p.line).collect());
                d.build = problems.into_iter().map(Item::from_problem).collect();
                d.build_lines.clone()
            };
            if let Some(st) = self.0.state.upgrade() {
                self.0.d.borrow_mut().build_trackers = by_path.into_iter().filter_map(|(p, is)| Some((p.clone(), track_doc(&lines, Some(is), &p, Some(&journal), st.workspace.get(&p).as_ref())?))).collect();
            }
            drop(journal);
            self.0.refresh_page();
            if let Some(st) = self.0.state.upgrade() { st.editors().iter().for_each(|e| self.0.apply(e)); }
        }
        pub fn problems_on_line(&self, editor: &Editor, line: u32) -> Vec<(usize, Problem)> {
            let (path, d) = (editor.document().path(), self.0.d.borrow());
            d.build.iter().enumerate().filter(|(_, x)| x.finding.problem.path == path).filter_map(|(i, x)| {
                let m = Inner::item_line(&d, &DiagId::Build(i), Some(editor))?;
                (m == line).then(|| (i, Problem { line: Some(m), ..x.finding.problem.clone() }))
            }).collect()
        }
        pub fn quick_fix_at_cursor(&self, state: &Rc<WindowState>) {
            let Some(ed) = state.active_editor() else { return state.toast("No active document"); };
            let on = self.problems_on_line(&ed, ed.cursor_position().0);
            if on.is_empty() { return state.toast("No quick fix available on this line"); }
            match on.into_iter().find(|(_, p)| crate::quickfix::explanation(p).is_some_and(|e| e.fix.is_some())) {
                Some((_, p)) => spawn_apply_fix(state, p),
                None => state.toast("No automatic quick fix for this problem"),
            }
        }
        pub fn attach_editor(&self, editor: &Editor) {
            let (ea, wa) = self.0.mark_attrs();
            editor.view().set_mark_attributes(ERROR_CATEGORY, ea, 20);
            editor.view().set_mark_attributes(WARNING_CATEGORY, wa, 10);
            self.0.follow_doc(editor.document());
            self.0.apply(editor);
        }
        pub fn set_findings(&self, source: DiagSource, path: &Path, findings: Vec<Finding>, journal: Option<EditJournal>) {
            self.0.set_findings_many(source, vec![(path.to_path_buf(), findings)], journal);
        }
        pub fn set_findings_many(&self, source: DiagSource, files: Vec<(PathBuf, Vec<Finding>)>, journal: Option<EditJournal>) {
            self.0.set_findings_many(source, files, journal);
        }
        pub fn clear_findings(&self, source: DiagSource) {
            let fs: Vec<_> = self.0.d.borrow().sec(source).map(|s| s.files.keys().map(|p| (p.clone(), Vec::new())).collect()).unwrap_or_default();
            if !fs.is_empty() { self.0.set_findings_many(source, fs, None); }
        }
        pub fn findings(&self, source: DiagSource) -> Vec<Finding> {
            let (eds, rows) = (self.0.editors_by_path(), self.0.d.borrow().sec(source).map(|s| s.rows.clone()).unwrap_or_default());
            rows.into_iter().filter_map(|(p, i)| self.0.current_finding(&DiagId::Finding(source, Rc::from(p.as_path()), i), Some(&eds))).collect()
        }
        pub fn finding_files(&self, source: DiagSource) -> Vec<PathBuf> {
            self.0.d.borrow().sec(source).map(|s| s.files.keys().cloned().collect()).unwrap_or_default()
        }
        pub fn set_finding_style(&self, source: DiagSource, style: FindingStyle) { self.0.section_mut(source, |s| s.style = Some(style)); }
        pub fn set_finding_actions(&self, source: DiagSource, actions: impl Fn(&Finding) -> Vec<FindingAction> + 'static) {
            let rc: Rc<FindingActionsFn> = Rc::new(actions);
            self.0.section_mut(source, |s| s.actions = Some(rc));
        }
        pub fn finding_actions(&self, source: DiagSource, index: usize) -> Vec<FindingAction> {
            let acts = self.0.d.borrow().sec(source).and_then(|s| s.actions.clone());
            match (self.0.finding_id(source, index).and_then(|id| self.0.current_finding(&id, None)), acts) { (Some(f), Some(a)) => a(&f), _ => Vec::new() }
        }
        pub fn run_finding_action(&self, source: DiagSource, index: usize, action: usize) {
            if let Some(id) = self.0.finding_id(source, index) && let Some(f) = self.0.current_finding(&id, None) { self.0.run_action(source, &f, action); }
        }
        pub fn activate_finding(&self, source: DiagSource, index: usize) { if let Some(id) = self.0.finding_id(source, index) { self.0.open_item(&id); } }
        pub fn finding_context_menu(&self, source: DiagSource, index: usize) -> Option<gio::Menu> { self.0.menu_for(&self.0.finding_id(source, index)?) }
        pub fn set_filter(&self, filter: ProblemFilter) {
            if let ProblemFilter::Source(src) = filter && !self.0.d.borrow().sec(src).is_some_and(|s| s.total() > 0) { return; }
            self.0.d.borrow_mut().filter = filter;
            if let Some(ui) = self.0.ui.get() {
                let n = filter_name_of(filter);
                if ui.filter.toggle_by_name(&n).is_some() { ui.filter.set_active_name(Some(&n)); }
            }
            self.0.refresh_page();
        }
        pub fn set_expanded(&self, index: usize, expanded: bool) {
            if self.0.d.borrow_mut().build.get_mut(index).filter(|x| x.explain.is_some()).map(|x| x.expanded = expanded).is_some() { self.0.refresh_build_row(index); }
        }
    }
}

// ───────────────────────── Unified Inner implementation ─────────────────────────

compact! {
    impl Inner {
        fn mark_attrs(&self) -> &(sourceview5::MarkAttributes, sourceview5::MarkAttributes) {
            self.mark_attrs.get_or_init(|| {
                let mk = |ic: &'static [u8]| {
                    let a = sourceview5::MarkAttributes::new();
                    a.set_gicon(&gio::BytesIcon::new(&glib::Bytes::from_static(ic)));
                    let tips = self.tooltips.clone();
                    a.connect_query_tooltip_text(move |_, m| m.name().and_then(|n| tips.borrow().get(n.as_str()).cloned()).unwrap_or_default());
                    a
                };
                (mk(ERROR_ICON), mk(WARNING_ICON))
            })
        }
        fn section_mut(&self, source: DiagSource, f: impl FnOnce(&mut Section)) {
            let mut d = self.d.borrow_mut();
            if let Some(s) = d.sec_mut(source) { f(s); } else {
                let mut s = Section { source, files: BTreeMap::new(), rows: Vec::new(), style: None, actions: None };
                f(&mut s); d.sections.push(s);
            }
        }
        fn finding_id(&self, src: DiagSource, row: usize) -> Option<DiagId> {
            let (p, i) = self.d.borrow().sec(src)?.rows.get(row)?.clone();
            Some(DiagId::Finding(src, Rc::from(p.as_path()), i))
        }
        fn editors_by_path(&self) -> HashMap<PathBuf, Rc<Editor>> {
            self.state.upgrade().map(|s| s.editors().into_iter().map(|e| (e.document().path().to_path_buf(), e)).collect()).unwrap_or_default()
        }
        fn source_named(&self, n: &str) -> Option<DiagSource> { self.d.borrow().sections.iter().find(|s| filter_name(s.source) == n).map(|s| s.source) }
        fn run_action(&self, src: DiagSource, f: &Finding, a: usize) {
            let Some(st) = self.state.upgrade() else { return };
            let acts = self.d.borrow().sec(src).and_then(|s| s.actions.clone());
            if let Some(act) = acts.and_then(|g| g(f).into_iter().nth(a)) { (act.run)(&st, f); }
        }

        fn ensure_ui(self: &Rc<Self>) -> &PanelUi {
            if let Some(ui) = self.ui.get() { return ui; }
            let mk_st = |ic, t, desc, child: Option<&gtk::Widget>| {
                let p = set!(adw::StatusPage::new(); set_icon_name(Some(ic)), set_title(t), set_description(Some(desc)), add_css_class("compact"));
                if let Some(c) = child { p.set_child(Some(c)); }
                p
            };
            let bbtn = set!(gtk::Button::with_label("Build Document"); set_action_name(Some("win.build")), add_css_class("pill"), set_halign(gtk::Align::Center));
            let none = mk_st("dialog-warning-symbolic", "No Problems", "Errors and warnings of the last build appear here.", Some(bbtn.upcast_ref()));
            let clean = mk_st("object-select-symbolic", "No Problems", "The last build succeeded cleanly.", None);
            let summary = set!(mk_label(None, &["caption", "dim-label"], true); set_hexpand(true));
            let etog = set!(gtk::ToggleButton::new(); set_icon_name("dialog-error-symbolic"), set_tooltip_text(Some("Show Errors Only")), add_css_class("flat"), set_valign(gtk::Align::Center));
            etog.update_property(&[gtk::accessible::Property::Label("Show Errors Only")]);

            let prev_btn = set!(icon_button("go-up-symbolic", "Previous Problem (Shift+F4)", &[]); set_action_name(Some("win.problem-prev")), set_sensitive(false), set_valign(gtk::Align::Center));
            prev_btn.update_property(&[gtk::accessible::Property::Label("Previous Problem")]);
            let next_btn = set!(icon_button("go-down-symbolic", "Next Problem (F4)", &[]); set_action_name(Some("win.problem-next")), set_sensitive(false), set_valign(gtk::Align::Center));
            next_btn.update_property(&[gtk::accessible::Property::Label("Next Problem")]);
            let nav = set!(pack!(Horizontal, 0, ["linked"], &prev_btn, &next_btn); set_valign(gtk::Align::Center));
            let log_btn = set!(icon_button("utilities-terminal-symbolic", "View Build Log", &["flat"]); set_action_name(Some("win.show-build-log")), set_valign(gtk::Align::Center));
            let toolbar = pack!(Horizontal, 6, ["lemma-problems-toolbar"], &summary, &log_btn, &etog, &nav);

            let model = RowsModel::default();
            let view = set!(gtk::ListView::new(Some(gtk::NoSelection::new(Some(model.clone()))), None::<gtk::ListItemFactory>); set_single_click_activate(true), set_css_classes(&["navigation-sidebar", "lemma-problems"]));
            view.update_property(&[gtk::accessible::Property::Label("Problems")]);
            let scroller = set!(gtk::ScrolledWindow::new(); set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true), set_child(Some(&view)));
            let filter = set!(adw::ToggleGroup::new(); set_homogeneous(false), set_hexpand(true));
            for (n, l, t) in [(FILTER_ALL, "All", "Every problem"), (FILTER_BUILD, "Build", "Errors and warnings of the last build")] {
                filter.add(adw::Toggle::builder().name(n).label(l).tooltip(t).build());
            }
            filter.set_active_name(Some(FILTER_ALL));
            filter.upcast_ref::<gtk::Widget>().update_property(&[gtk::accessible::Property::Label("Filter problems by source")]);
            let filter_bar = set!(pack!(Horizontal, 0, ["lemma-problems-filter"], &filter); set_visible(false));
            let build_empty = set!(mk_label(None, &["dim-label", "lemma-problems-section"], true); set_visible(false));
            let show_all = set!(gtk::Button::with_label("Show All"); add_css_class("pill"), set_halign(gtk::Align::Center));
            let et_w = etog.downgrade();
            show_all.connect_clicked(move |_| if let Some(t) = et_w.upgrade() { t.set_active(false); });
            let filtered_empty = set!(mk_st("object-select-symbolic", "No Errors", "All current problems are warnings or notes.", Some(show_all.upcast_ref())); set_vexpand(true), set_visible(false));

            let page = pack!(Vertical, 0, [], &filter_bar, &toolbar, &build_empty, &filtered_empty, &scroller);
            let stack = gtk::Stack::new();
            stack.add_named(&none, Some("none")); stack.add_named(&clean, Some("clean")); stack.add_named(&page, Some("list"));
            stack.set_visible_child_name("none");

            let rf = gtk::SignalListItemFactory::new();
            rf.connect_setup(weak_cb!(self, |inner, _f, o| if let Some(it) = o.downcast_ref::<gtk::ListItem>() {
                let w = RowWidgets::new(&inner);
                it.set_child(Some(&w.root));
                { let mut d = inner.d.borrow_mut(); d.row_widgets.retain(|r| r.strong_count() > 0); d.row_widgets.push(Rc::downgrade(&w)); }
                it.connect_item_notify(weak_cb!(&inner, |i, it| i.bind_row(&w, it)));
            }));
            rf.connect_teardown(|_, o| if let Some(i) = o.downcast_ref::<gtk::ListItem>() { i.set_child(None::<&gtk::Widget>); });
            view.set_factory(Some(&rf));

            let (hf, m) = (gtk::SignalListItemFactory::new(), model.clone());
            hf.connect_setup(move |_, o| if let Some(h) = o.downcast_ref::<gtk::ListHeader>() {
                let w = HeaderWidgets::new();
                h.set_child(Some(&w.root));
                let (m1, w1) = (m.clone(), w.clone());
                let upd = move |h: &gtk::ListHeader| if h.item().is_some() && let Some(hd) = m1.heading(h.start()) { w1.show(&hd, h.start() == 0); };
                let u2 = upd.clone();
                h.connect_item_notify(move |h| upd(h)); h.connect_start_notify(move |h| u2(h));
            });
            hf.connect_teardown(|_, o| if let Some(h) = o.downcast_ref::<gtk::ListHeader>() { h.set_child(None::<&gtk::Widget>); });
            view.set_header_factory(Some(&hf));

            view.connect_activate(weak_cb!(self, |i, _v, pos| if let Some(Row::Item(id)) = i.ui.get().and_then(|u| u.model.row(pos)) { i.open_item(&id); }));
            if let Some(adj) = view.vadjustment() {
                let h = self.holding_top.clone();
                adj.connect_value_changed(move |a| if h.get() > 0 && a.value() > a.lower() { a.set_value(a.lower()); });
            }
            view.connect_map(weak_cb!(self, |i, _v| if i.d.borrow().stale { i.show_rows(); }));
            filter.connect_active_name_notify(weak_cb!(self, |i, g| {
                let f = match g.active_name().as_deref() { None | Some(FILTER_ALL) => ProblemFilter::All, Some(FILTER_BUILD) => ProblemFilter::Build, Some(n) => i.source_named(n).map_or(ProblemFilter::All, ProblemFilter::Source) };
                i.d.borrow_mut().filter = f; i.refresh_page();
            }));
            etog.connect_toggled(weak_cb!(self, |i, b| {
                let on = b.is_active();
                if on { b.add_css_class("error"); } else { b.remove_css_class("error"); }
                { let mut d = i.d.borrow_mut(); d.errors_only = on; d.build_rows_ready = false; d.build_version += 1; }
                i.refresh_page();
            }));
            let keys = gtk::ShortcutController::new();
            let weak = Rc::downgrade(self);
            keys.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string("Menu|<Shift>F10"), Some(gtk::CallbackAction::new(move |view, _| {
                if let Some(i) = weak.upgrade() && let Some(f) = view.root().and_then(|r| r.focus())
                    && let Some(w) = i.d.borrow().row_widgets.iter().filter_map(Weak::upgrade).find(|w| w.row.borrow().is_some() && (w.root.parent().as_ref() == Some(&f) || w.root.upcast_ref::<gtk::Widget>() == &f || f.is_ancestor(&w.root)))
                { i.show_context_menu(&w, None); return glib::Propagation::Stop; }
                glib::Propagation::Proceed
            }))));
            view.add_controller(keys);
            self.host.set_child(Some(&stack));

            let _ = self.ui.set(PanelUi { stack, page, scroller, filtered_empty, view, model, summary, prev_btn, next_btn, filter_bar, filter, build_empty });
            self.refresh_page();
            self.ui.get().unwrap()
        }

        fn install_host_actions(self: &Rc<Self>) {
            let grp = gio::SimpleActionGroup::new();
            for (name, is_fix) in [("ask-agent-fix", false), ("apply-fix", true)] {
                let a = gio::SimpleAction::new(name, Some(glib::VariantTy::UINT32));
                a.connect_activate(weak_cb!(self, |i, _a, v| if let Some(idx) = v.and_then(|v| v.get::<u32>()) {
                    if is_fix { if let (Some(st), Some(f)) = (i.state.upgrade(), i.current_finding(&DiagId::Build(idx as usize), None)) { spawn_apply_fix(&st, f.problem); } }
                    else { i.ask_agent_for(&DiagId::Build(idx as usize)); }
                }));
                grp.add_action(&a);
            }
            let run = gio::SimpleAction::new("finding-run", Some(glib::VariantTy::new("(suu)").unwrap()));
            run.connect_activate(weak_cb!(self, |i, _a, v| if let Some((n, r, a)) = v.and_then(|v| v.get::<(String, u32, u32)>()) && let Some(src) = i.source_named(&n) && let Some(id) = i.finding_id(src, r as usize) && let Some(f) = i.current_finding(&id, None) { i.run_action(src, &f, a as usize); }));
            let ask = gio::SimpleAction::new("finding-ask-agent", Some(glib::VariantTy::new("(su)").unwrap()));
            ask.connect_activate(weak_cb!(self, |i, _a, v| if let Some((n, r)) = v.and_then(|v| v.get::<(String, u32)>()) && let Some(src) = i.source_named(&n) && let Some(id) = i.finding_id(src, r as usize) { i.ask_agent_for(&id); }));
            grp.add_action(&run); grp.add_action(&ask);
            self.host.insert_action_group("problems", Some(&grp));
        }

        fn follow_doc(&self, doc: &DocRef) {
            let (path, empty) = (doc.path(), EditJournal { docs: HashMap::new() });
            let mut d = self.d.borrow_mut();
            if !d.build_trackers.get(path).and_then(|t| t.0.upgrade()).is_some_and(|x| Rc::ptr_eq(&x, doc)) {
                let is: Vec<usize> = d.build.iter().enumerate().filter(|(_, x)| x.finding.problem.line.is_some() && x.finding.problem.path == path).map(|(i, _)| i).collect();
                if !is.is_empty() && let Some(t) = track_doc(&d.build_lines, Some(is), path, Some(&empty), Some(doc)) { d.build_trackers.insert(path.to_path_buf(), t); }
            }
            for sec in &mut d.sections {
                if let Some(f) = sec.files.get_mut(path) && !f.tracker.as_ref().and_then(|t| t.0.upgrade()).is_some_and(|x| Rc::ptr_eq(&x, doc)) {
                    f.tracker = track_doc(&f.lines, None, path, Some(&empty), Some(doc));
                }
            }
        }
        fn item_line(d: &PanelData, id: &DiagId, editor: Option<&Editor>) -> Option<u32> {
            if let (Some(ed), Some(name)) = (editor, d.item(id)?.mark.as_deref()) {
                let buf = ed.buffer();
                if let Some(m) = buf.mark(name).filter(|m| !m.is_deleted()) && let Ok(l) = u32::try_from(buf.iter_at_mark(&m).line()) { return Some(l + 1); }
            }
            d.tracked_line(id)
        }
        fn current_finding(&self, id: &DiagId, editors: Option<&HashMap<PathBuf, Rc<Editor>>>) -> Option<Finding> {
            let d = self.d.borrow();
            let item = d.item(id)?;
            let mut f = item.finding.clone();
            let ed_owned;
            let ed = match editors {
                Some(map) => map.get(&f.problem.path).map(|e| e.as_ref()),
                None => { ed_owned = self.state.upgrade().and_then(|s| s.editors().into_iter().find(|e| e.document().path() == f.problem.path)); ed_owned.as_deref() }
            };
            if let (Some(ed), Some(name)) = (ed, item.mark.as_deref()) {
                let (buf, doc) = (ed.buffer(), ed.document());
                if let Some(m) = buf.mark(name).filter(|m| !m.is_deleted()) {
                    let it = buf.iter_at_mark(&m);
                    let pos = if doc.gtk_lines_match() {
                        u32::try_from(it.line()).ok().zip(u32::try_from(it.line_index()).ok()).map(|(l, c)| (l + 1, c))
                    } else { let (l, c) = doc.line_index().position(doc.byte_offset(&it)); Some((l + 1, c)) };
                    if let Some((line, col)) = pos {
                        f.problem.line = Some(line);
                        if let Some(cs) = &mut f.columns { *cs = col..col + (cs.end - cs.start); }
                        return Some(f);
                    }
                }
            }
            f.problem.line = d.tracked_line(id);
            Some(f)
        }
        fn bind_row(self: &Rc<Self>, w: &RowWidgets, list_item: &gtk::ListItem) {
            let row = list_item.item().and_downcast::<glib::BoxedAnyObject>().map(|o| o.borrow::<Row>().clone());
            w.row.replace(row.clone());
            match row {
                Some(Row::Item(id)) => {
                    list_item.set_activatable(true);
                    let info = self.d.borrow().item(&id).map(|it| {
                        let mut p = it.finding.problem.clone();
                        if let Some(c) = it.finding.code { p.context = Some(if p.source == DiagSource::Lint { lemma_build::chktex::code_label(c) } else { c.to_string() }); }
                        let mut tip = p.context.as_ref().map_or_else(|| p.message.clone(), |c| format!("{}\n\n{c}", p.message));
                        let toggle = match &id {
                            DiagId::Build(_) => it.explain.as_ref().map(|e| { tip.push_str("\n\n"); tip.push_str(&e.text); it.expanded }),
                            DiagId::Finding(..) => Some(it.expanded),
                        };
                        (p, tip, (it.finding.problem.source == DiagSource::Lint).then_some(("dialog-information-symbolic", "accent")), toggle)
                    });
                    if let Some((p, tip, ov, toggle)) = info {
                        let (ic, cls) = ov.unwrap_or_else(|| sev_icon(p.severity));
                        set!(&w.icon; set_icon_name(Some(ic)), set_css_classes(&[cls]));
                        w.message.set_label(display_message(&p.message));
                        let (loc, lt) = match (p.line, p.source) { (Some(l), _) => (l.to_string(), Some("Line")), (None, DiagSource::Biber) => ("biber".into(), Some("Biber bibliography tool")), (None, DiagSource::Bibtex) => ("bibtex".into(), Some("BibTeX bibliography tool")), _ => (String::new(), None) };
                        set!(&w.location; set_label(&loc), set_tooltip_text(lt));
                        w.root.set_tooltip_text(Some(&tip)); w.content.set_visible(true); w.more.set_visible(false);
                        w.set_toggle(toggle);
                        let exp = toggle == Some(true);
                        w.set_details(exp.then(|| self.build_details(&id)), false, exp);
                    }
                }
                Some(Row::More(n)) => {
                    list_item.set_activatable(false);
                    w.more.set_label(&format!("{n} more not listed")); w.more.set_visible(true); w.content.set_visible(false);
                    w.root.set_tooltip_text(None); w.set_toggle(None); w.set_details(None, false, false);
                }
                None => w.set_details(None, false, false),
            }
        }
        fn build_details(self: &Rc<Self>, id: &DiagId) -> gtk::Widget {
            let (caption, build_fix, ask_idx, finding_btns) = {
                let mut d = self.d.borrow_mut();
                match id {
                    DiagId::Build(idx) => {
                        let it = some_or!(d.build.get_mut(*idx), details_box(None).0);
                        let ex = some_or!(it.explain.as_mut(), details_box(None).0);
                        let ask = ex.has_fix && !ex.asked; ex.asked |= ask;
                        (Some(ex.text.clone()), ex.fix.clone(), ask.then_some(*idx), Vec::new())
                    }
                    DiagId::Finding(src, path, i) => {
                        let sec = some_or!(d.sec(*src), details_box(None).0);
                        let f = some_or!(sec.files.get(path.as_ref()).and_then(|sf| sf.items.get(*i)).map(|it| it.finding.clone()), details_box(None).0);
                        let cap = match (*src, f.code) {
                            (DiagSource::Lint, Some(c)) => Some(format!("chktex warning {c}. Disable it on this line with a “% chktex {c}” comment, or everywhere.")),
                            _ => f.problem.context.clone(),
                        };
                        (cap, None, None, sec.actions.as_ref().map(|a| a(&f)).unwrap_or_default())
                    }
                }
            };
            let (det, acts) = details_box(caption.as_deref());
            if let (DiagId::Build(idx), Some((l, desc))) = (id, build_fix) {
                let idx = *idx;
                let b = fix_button(&l, &desc, 22, true);
                b.connect_clicked(weak_cb!(self, |i, _b| if let (Some(st), Some(f)) = (i.state.upgrade(), i.current_finding(&DiagId::Build(idx), None)) { spawn_apply_fix(&st, f.problem); }));
                acts.append(&b);
            }
            if let DiagId::Finding(src, path, i) = id {
                let (src, path, i) = (*src, path.clone(), *i);
                for (k, act) in finding_btns.into_iter().enumerate() {
                    let b = set!(gtk::Button::with_label(&act.label); set_tooltip_text(act.tooltip.as_deref()));
                    let p = path.clone();
                    b.connect_clicked(weak_cb!(self, |inner, _b| if let Some(f) = inner.current_finding(&DiagId::Finding(src, p.clone(), i), None) { inner.run_action(src, &f, k); }));
                    acts.append(&b);
                }
            }
            let (ab, id2) = (ask_agent_button(true), id.clone());
            ab.connect_clicked(weak_cb!(self, |i, _b| i.ask_agent_for(&id2)));
            acts.append(&ab);
            if let Some(idx) = ask_idx { self.ask_fix(idx); }
            det
        }
        fn ask_fix(self: &Rc<Self>, idx: usize) {
            let (st, f) = (some_or!(self.state.upgrade()), some_or!(self.current_finding(&DiagId::Build(idx), None)));
            let (prop, weak, ver) = (crate::quickfix::proposal(&st, &f.problem), Rc::downgrade(self), self.d.borrow().build_version);
            glib::spawn_future_local(async move {
                let (Some(prop), Some(i)) = (prop.await, weak.upgrade()) else { return };
                let ok = {
                    let mut d = i.d.borrow_mut();
                    d.build_version == ver && d.build.get_mut(idx).and_then(|x| x.explain.as_mut()).map(|e| e.fix = Some((prop.label, prop.description))).is_some()
                };
                if ok { i.refresh_build_row(idx); }
            });
        }
        fn refresh_build_row(self: &Rc<Self>, idx: usize) {
            let id = DiagId::Build(idx);
            let target = Row::Item(id.clone());
            let (exp, bound) = {
                let mut d = self.d.borrow_mut();
                d.row_widgets.retain(|w| w.strong_count() > 0);
                let b: Vec<_> = d.row_widgets.iter().filter_map(Weak::upgrade).filter(|w| w.row.borrow().as_ref() == Some(&target)).collect();
                (d.build.get(idx).and_then(|x| x.explain.as_ref().map(|_| x.expanded)), b)
            };
            for w in bound { w.set_toggle(exp); w.set_details((exp == Some(true)).then(|| self.build_details(&id)), false, exp == Some(true)); }
        }
        fn toggled(self: &Rc<Self>, w: &RowWidgets, active: bool) {
            let Some(Row::Item(id)) = w.row.borrow().clone() else { return };
            if let Some(it) = self.d.borrow_mut().item_mut(&id) { it.expanded = active; }
            w.set_details((active && w.details.child().is_none()).then(|| self.build_details(&id)), true, active);
        }
        fn open_item(self: &Rc<Self>, id: &DiagId) {
            let (st, f) = (some_or!(self.state.upgrade()), some_or!(self.current_finding(id, None)));
            let build_idx = if let DiagId::Build(i) = id { let mut d = self.d.borrow_mut(); (d.at, d.opening) = (Some(*i), true); Some(*i) } else { None };
            st.sidebar.dismiss_overlay();
            let (weak, id) = (Rc::downgrade(self), id.clone());
            glib::spawn_future_local(async move {
                let opened = st.open_file(&f.problem.path).await;
                let inner = weak.upgrade();
                if let (Some(inner), Some(idx)) = (&inner, build_idx) { let mut d = inner.d.borrow_mut(); if d.at == Some(idx) { d.opening = false; } }
                match opened {
                    Ok(ed) => {
                        let line = match (build_idx, &inner) { (Some(_), Some(i)) => Self::item_line(&i.d.borrow(), &id, Some(&ed)), _ => f.problem.line };
                        if let Some(l) = line {
                            goto_line(&ed, l);
                            if let Some(cols) = f.columns && let Some(it) = ed.document().iter_at_byte(ed.document().line_index().line_start(l - 1) + cols.start as usize) { ed.buffer().place_cursor(&it); }
                            scroll_after_frame(&ed);
                        }
                    }
                    Err(e) => st.toast(&e),
                }
            });
        }
        fn ask_agent_for(&self, id: &DiagId) {
            if let (Some(st), Some(mut f)) = (self.state.upgrade(), self.current_finding(id, None)) {
                if let (DiagSource::Lint, Some(c)) = (f.problem.source, f.code) { f.problem.message = format!("chktex warning {c}: {}", f.problem.message); }
                crate::agent::quick::fix_diagnostic(&st, &f.problem);
            }
        }
        fn menu_for(&self, id: &DiagId) -> Option<gio::Menu> {
            let menu = gio::Menu::new();
            let add = |l: &str, act: &str, v: glib::Variant| {
                let it = gio::MenuItem::new(Some(l), None);
                it.set_action_and_target_value(Some(act), Some(&v)); menu.append_item(&it);
            };
            match id {
                DiagId::Build(i) => {
                    let idx = u32::try_from(*i).ok()?;
                    add("Ask Agent to _Fix", "problems.ask-agent-fix", idx.to_variant());
                    if let Some((l, _)) = self.d.borrow().build.get(*i).and_then(|x| x.explain.as_ref()?.fix.as_ref()) { add(&format!("Apply Fix: {l}"), "problems.apply-fix", idx.to_variant()); }
                }
                DiagId::Finding(src, path, i) => {
                    let (row_u, acts) = {
                        let d = self.d.borrow(); let s = d.sec(*src)?;
                        let r = s.rows.iter().position(|(p, j)| p.as_path() == path.as_ref() && j == i)?;
                        (u32::try_from(r).unwrap_or(u32::MAX), s.actions.clone())
                    };
                    let name = filter_name(*src);
                    if let (Some(f), Some(acts)) = (self.current_finding(id, None), acts) {
                        for (k, a) in acts(&f).into_iter().enumerate() { add(&a.label, "problems.finding-run", (name.as_str(), row_u, k as u32).to_variant()); }
                    }
                    add("Ask Agent to _Fix", "problems.finding-ask-agent", (name.as_str(), row_u).to_variant());
                }
            }
            Some(menu)
        }
        fn show_context_menu(&self, w: &RowWidgets, at: Option<(f64, f64)>) {
            if let (Some(ui), Some(Row::Item(id))) = (self.ui.get(), w.row.borrow().clone()) && let Some(m) = self.menu_for(&id) {
                popup_menu(&m, ui.page.upcast_ref(), w.root.upcast_ref(), at);
            }
        }
        fn goto_problem(self: &Rc<Self>, forward: bool) {
            let st = some_or!(self.state.upgrade());
            let target = {
                let d = self.d.borrow();
                if d.build.is_empty() { return st.toast(if d.sections.iter().any(|s| s.total() > 0) { "No build problems" } else { "No problems" }); }
                let ed = st.active_editor();
                let cur = ed.as_ref().map(|e| (e.document().path(), e.cursor_position().0));
                let ps: Vec<Problem> = d.build.iter().map(|x| x.finding.problem.clone()).collect();
                let line = |i: usize| match &ed {
                    Some(e) => Self::item_line(&d, &DiagId::Build(i), Some(e)).map(|l| l.min(u32::try_from(e.buffer().line_count()).unwrap_or(u32::MAX))),
                    None => ps[i].line,
                };
                let from = d.at.filter(|&i| d.opening || cur.as_ref().is_some_and(|(p, l)| ps.get(i).is_some_and(|pr| pr.path == *p) && line(i) == Some(*l)));
                step_target(&ps, from, cur, line, forward)
            };
            match target { Some(i) => self.open_item(&DiagId::Build(i)), None => st.toast("No problem has a line to go to") }
        }

        fn set_findings_many(&self, source: DiagSource, files: Vec<(PathBuf, Vec<Finding>)>, journal: Option<EditJournal>) {
            let (eds, mut touched): (_, Vec<Rc<Editor>>) = (self.editors_by_path(), Vec::new());
            self.section_mut(source, |sec| for (path, findings) in files {
                let path = normalize(&path);
                let ed = eds.get(&path);
                if let Some(old) = sec.files.remove(&path) && let Some(e) = ed { remove_marks(e, old.items.iter().filter_map(|x| x.mark.as_deref())); }
                if let Some(e) = ed && !touched.iter().any(|x| Rc::ptr_eq(x, e)) { touched.push(e.clone()); }
                if findings.is_empty() { continue; }
                let lines = Rc::new(RefCell::new(findings.iter().map(|f| f.problem.line).collect()));
                let doc = self.state.upgrade().and_then(|s| s.workspace.get(&path));
                let tracker = track_doc(&lines, None, &path, journal.as_ref(), doc.as_ref());
                sec.files.insert(path, SectionFile { items: findings.into_iter().map(Item::from_finding).collect(), lines, tracker });
            });
            drop(journal);
            {
                let mut d = self.d.borrow_mut();
                let root = d.root.clone();
                if let Some(sec) = d.sec_mut(source) {
                    let mut paths: Vec<PathBuf> = sec.files.keys().cloned().collect();
                    paths.sort_by_key(|p| (*p != root, p.clone()));
                    sec.rows.clear();
                    for p in paths {
                        if sec.rows.len() >= MAX_SECTION_ROWS { break; }
                        let xs = &sec.files[&p].items;
                        let mut ord: Vec<usize> = (0..xs.len()).collect();
                        ord.sort_by_key(|&i| (xs[i].finding.problem.line, xs[i].finding.columns.as_ref().map(|c| c.start), sev_rank(xs[i].finding.problem.severity)));
                        ord.truncate(MAX_SECTION_ROWS - sec.rows.len());
                        sec.rows.extend(ord.into_iter().map(|i| (p.clone(), i)));
                    }
                }
            }
            touched.iter().for_each(|e| self.apply_findings(e));
            self.refresh_page();
        }
        fn show_rows(&self) {
            let Some(ui) = self.ui.get() else { self.d.borrow_mut().stale = true; return; };
            if !ui.view.is_mapped() {
                if ui.model.n_items() > 0 { ui.model.replace(Vec::new()); }
                self.d.borrow_mut().stale = true; return;
            }
            let anchor = self.state.upgrade().map(|s| s.workspace.root().path().join("root")).unwrap_or_default();
            let groups = {
                let mut d = self.d.borrow_mut();
                d.stale = false;
                let (filter, err_only, mut groups) = (d.filter, d.errors_only, Vec::new());
                if matches!(filter, ProblemFilter::All | ProblemFilter::Build) {
                    let (listed, total_m) = if err_only {
                        let mut m: Vec<usize> = (0..d.build.len()).filter(|&i| d.build[i].finding.problem.severity == Severity::Error).collect();
                        let t = m.len(); m.truncate(MAX_SECTION_ROWS); (m, t)
                    } else {
                        let mut l: Vec<usize> = (0..d.build.len()).collect();
                        if l.len() > MAX_SECTION_ROWS { l.sort_by_key(|&i| (sev_rank(d.build[i].finding.problem.severity), i)); l.truncate(MAX_SECTION_ROWS); l.sort_unstable(); }
                        (l, d.build.len())
                    };
                    if !d.build_rows_ready {
                        let mut kinds = HashSet::new();
                        d.build.iter_mut().for_each(|x| { x.explain = None; x.expanded = false; });
                        for &i in &listed {
                            let p = &d.build[i].finding.problem;
                            if let Some(exp) = crate::quickfix::explanation(p) {
                                d.build[i].expanded = p.severity == Severity::Error && kinds.insert(exp.kind);
                                d.build[i].explain = Some(Explain { text: exp.text, has_fix: exp.fix.is_some(), asked: false, fix: None });
                            }
                        }
                        d.listed = listed.clone(); d.build_rows_ready = true;
                    }
                    let mut fc: HashMap<&Path, usize> = HashMap::new();
                    for x in d.build.iter().filter(|x| !err_only || x.finding.problem.severity == Severity::Error) { *fc.entry(x.finding.problem.path.as_path()).or_insert(0) += 1; }
                    let mut bg = group_by_file(listed.iter().map(|&i| (d.build[i].finding.problem.path.as_path(), Row::Item(DiagId::Build(i)))), |p| file_name(p, &d.root), |p| fc.get(p).copied().unwrap_or(0));
                    if total_m > listed.len() && let Some(g) = bg.last_mut() { g.rows.push(Row::More(total_m - listed.len())); }
                    groups.extend(bg.into_iter().map(Rc::new));
                }
                for sec in &d.sections {
                    if filter != ProblemFilter::All && filter != ProblemFilter::Source(sec.source) { continue; }
                    let mut sg = group_by_file(
                        sec.rows.iter().filter(|(p, i)| !err_only || sec.files[p].items[*i].finding.problem.severity == Severity::Error).map(|(p, i)| (p.as_path(), Row::Item(DiagId::Finding(sec.source, Rc::from(p.as_path()), *i)))),
                        |p| file_name(p, &anchor),
                        |p| if err_only { 0 } else { sec.files[p].items.len() },
                    );
                    if err_only { sg.iter_mut().for_each(|g| g.heading.count = g.rows.len()); }
                    let total = if err_only { sg.iter().map(|g| g.rows.len()).sum() } else { sec.total() };
                    if let Some(first) = sg.first_mut() {
                        first.heading.section = Some((section_names(sec.source).1, total));
                    }
                    groups.extend(sg.into_iter().map(Rc::new));
                }
                groups
            };
            let at_top = ui.view.vadjustment().is_some_and(|a| a.value() <= a.lower());
            ui.model.replace(groups);
            if at_top && let Some(adj) = ui.view.vadjustment() {
                adj.set_value(adj.lower());
                self.holding_top.set(self.holding_top.get() + 1);
                let (h, f) = (self.holding_top.clone(), Cell::new(0));
                ui.view.add_tick_callback(move |_, _| { f.set(f.get() + 1); if f.get() < 3 { glib::ControlFlow::Continue } else { h.set(h.get().saturating_sub(1)); glib::ControlFlow::Break } });
            }
        }
        fn refresh_page(&self) {
            if self.d.borrow().refreshing { return; }
            self.d.borrow_mut().refreshing = true;
            let (total_count, has_errors, page_name) = {
                let mut d = self.d.borrow_mut();
                if let ProblemFilter::Source(s) = d.filter && !d.sec(s).is_some_and(|sec| sec.total() > 0) { d.filter = ProblemFilter::All; }
                let (any_f, filter, err_only) = (d.sections.iter().any(|s| s.total() > 0), d.filter, d.errors_only);
                let shows_b = matches!(filter, ProblemFilter::All | ProblemFilter::Build);
                let (be, bw, bb) = d.build.iter().fold((0, 0, 0), |(e, w, b), x| match x.finding.problem.severity {
                    Severity::Error => (e + 1, w, b), Severity::Warning => (e, w + 1, b), Severity::BadBox => (e, w, b + 1), Severity::Info => (e, w, b),
                });
                let mut parts: Vec<String> = shows_b.then(|| if err_only { summary(be, 0, 0) } else { summary(be, bw, bb) }).filter(|s| !s.is_empty()).into_iter().collect();
                let (mut f_tot, mut f_err, mut shown_fe) = (0, 0, 0);
                for sec in &d.sections {
                    let (tot, errs) = (sec.total(), sec.files.values().flat_map(|f| &f.items).filter(|x| x.finding.problem.severity == Severity::Error).count());
                    f_tot += tot; f_err += errs;
                    if filter == ProblemFilter::All || filter == ProblemFilter::Source(sec.source) {
                        shown_fe += errs;
                        let n = if err_only { errs } else { tot };
                        if n > 0 { let (_, _, one, many) = section_names(sec.source); parts.push(format!("{n} {}", if n == 1 { one } else { many })); }
                    }
                }
                d.summary_text = parts.join(" · ");
                let has_b = !d.build.is_empty();
                let filt_all = err_only && !((shows_b && be > 0) || shown_fe > 0) && (has_b || any_f);
                if let Some(ui) = self.ui.get() {
                    for sec in &d.sections {
                        let name = filter_name(sec.source);
                        match (sec.total() > 0, ui.filter.toggle_by_name(&name)) {
                            (false, Some(t)) => { if ui.filter.active_name().as_deref() == Some(name.as_str()) { ui.filter.set_active_name(Some(FILTER_ALL)); } ui.filter.remove(&t); }
                            (true, None) => { let (l, _, _, many) = section_names(sec.source); ui.filter.add(adw::Toggle::builder().name(&name).label(l).tooltip(format!("Only {many}")).build()); }
                            _ => {}
                        }
                    }
                    let want = filter_name_of(filter);
                    if ui.filter.active_name().as_deref() != Some(want.as_str()) && ui.filter.toggle_by_name(&want).is_some() { ui.filter.set_active_name(Some(&want)); }
                    ui.filter_bar.set_visible(any_f);
                    let nav = if err_only { be > 0 } else { has_b };
                    ui.prev_btn.set_sensitive(nav); ui.next_btn.set_sensitive(nav);
                    ui.filtered_empty.set_visible(filt_all); ui.scroller.set_visible(!filt_all);
                    ui.build_empty.set_visible(!filt_all && any_f && !has_b && filter == ProblemFilter::Build);
                    if !filt_all { ui.build_empty.set_text(if d.built { "The last build finished without errors or warnings." } else { "Not built yet." }); }
                    ui.summary.set_text(&d.summary_text); ui.summary.set_visible(!d.summary_text.is_empty());
                }
                (u32::try_from(d.build.len() + f_tot).unwrap_or(u32::MAX), be + f_err > 0, if has_b || any_f { "list" } else if d.built { "clean" } else { "none" })
            };
            if let Some(s) = self.state.upgrade() { s.set_sidebar_badge(PAGE_PROBLEMS, total_count, has_errors); }
            self.show_rows();
            if let Some(ui) = self.ui.get() { ui.stack.set_visible_child_name(page_name); }
            self.d.borrow_mut().refreshing = false;
        }
        fn restyle_tags(&self) {
            let st = some_or!(self.state.upgrade());
            let (ec, wc) = diag_colors(adw::StyleManager::default().is_dark());
            for ed in st.editors() {
                let t = ed.buffer().tag_table();
                if let Some(tag) = t.lookup(ERROR_TAG) { tag.set_underline_rgba(Some(&ec)); }
                if let Some(tag) = t.lookup(WARNING_TAG) { tag.set_underline_rgba(Some(&wc)); }
            }
        }
        fn apply(&self, editor: &Editor) {
            let buf = editor.buffer();
            let (s, e) = buf.bounds();
            for cat in [ERROR_CATEGORY, WARNING_CATEGORY] { buf.remove_source_marks(&s, &e, Some(cat)); }
            let (ec, wc) = diag_colors(adw::StyleManager::default().is_dark());
            let (et, wt) = (ensure_tag(buf, ERROR_TAG, ec), ensure_tag(buf, WARNING_TAG, wc));
            remove_tag_everywhere(buf, &et); remove_tag_everywhere(buf, &wt);
            let (path, mut marked) = (editor.document().path(), false);
            {
                let (mut d, mut tips) = (self.d.borrow_mut(), self.tooltips.borrow_mut());
                let (lines, mut nm) = (d.build_lines.borrow().clone(), d.next_mark);
                for (i, item) in d.build.iter_mut().enumerate() {
                    if item.finding.problem.path != path { continue; }
                    if let Some(old) = item.mark.take() { tips.remove(&old); }
                    let (cat, tag) = match item.finding.problem.severity { Severity::Error => (ERROR_CATEGORY, &et), Severity::Warning => (WARNING_CATEGORY, &wt), _ => continue };
                    let Some(line) = lines.get(i).copied().flatten() else { continue };
                    let last = buf.line_count().saturating_sub(1);
                    let Some(mut ls) = buf.iter_at_line(i32::try_from(line.saturating_sub(1)).map_or(last, |l| l.min(last))) else { continue };
                    let name = format!("lemma-diag-{nm}"); nm += 1;
                    buf.create_source_mark(Some(&name), cat, &ls);
                    let p = &item.finding.problem;
                    tips.insert(name.clone(), crate::quickfix::explanation(p).map_or_else(|| display_message(&p.message).into(), |x| format!("{}\n{}", display_message(&p.message), x.text)));
                    item.mark = Some(name); marked = true;
                    while !ls.ends_line() && ls.char().is_whitespace() { ls.forward_char(); }
                    let mut le = ls; if !le.ends_line() { le.forward_to_line_end(); }
                    buf.apply_tag(tag, &ls, &le);
                }
                d.next_mark = nm;
            }
            editor.view().set_show_line_marks(marked);
            self.apply_findings(editor);
        }
        fn apply_findings(&self, editor: &Editor) {
            let (doc, buf) = (editor.document(), editor.buffer());
            let (path, mut d) = (doc.path(), self.d.borrow_mut());
            let mut nm = d.next_mark;
            for sec in &mut d.sections {
                let Some(style) = sec.style else { continue };
                let file = sec.files.get_mut(path);
                let tag = match buf.tag_table().lookup(style.tag) {
                    Some(t) => t,
                    None if file.is_none() => continue,
                    None => ensure_tag(buf, style.tag, gtk::gdk::RGBA::new(style.color.0, style.color.1, style.color.2, style.color.3)),
                };
                remove_tag_everywhere(buf, &tag);
                let Some(file) = file else { continue };
                remove_marks(editor, file.items.iter().filter_map(|x| x.mark.as_deref()));
                file.items.iter_mut().for_each(|x| x.mark = None);
                let placed: Vec<_> = {
                    let (lines, idx) = (file.lines.borrow(), doc.line_index());
                    let lc = idx.line_count();
                    file.items.iter().enumerate().filter_map(|(i, it)| {
                        let (line, cols) = (lines.get(i).copied().flatten()?, it.finding.columns.as_ref()?);
                        if line == 0 || line > lc { return None; }
                        let (ls, le) = (idx.line_start(line - 1), if line < lc { idx.line_start(line) - 1 } else { idx.text_len() });
                        let from = (ls + cols.start as usize).min(le);
                        Some((i, from, (ls + cols.end as usize).clamp(from, le)))
                    }).collect()
                };
                let offsets: Vec<usize> = placed.iter().flat_map(|&(_, a, b)| [a, b]).collect();
                let iters = iters_at_bytes(doc, buf, &offsets);
                for (i, from, to) in placed {
                    if let (Some(a), Some(b)) = (iters.get(&from), iters.get(&to)) {
                        buf.apply_tag(&tag, a, b);
                        let name = format!("lemma-finding-{nm}"); nm += 1;
                        buf.create_mark(Some(&name), a, false);
                        file.items[i].mark = Some(name);
                    }
                }
            }
            d.next_mark = nm;
        }
        fn finding_at(&self, editor: &Editor, offset: usize) -> Option<(Finding, Range<usize>)> {
            let (doc, buf) = (editor.document(), editor.buffer());
            let (path, mut at) = (doc.path(), None);
            let (id, range) = self.d.borrow().sections.iter().find_map(|sec| {
                let tag = buf.tag_table().lookup(sec.style?.tag)?;
                let iter = *at.get_or_insert(doc.iter_at_byte(offset)?);
                if !iter.has_tag(&tag) { return None; }
                let (mut s, mut e) = (iter, iter);
                if !s.starts_tag(Some(&tag)) { s.backward_to_tag_toggle(Some(&tag)); }
                e.forward_to_tag_toggle(Some(&tag));
                let i = sec.files.get(path)?.items.iter().enumerate().filter_map(|(i, x)| {
                    let off = buf.iter_at_mark(&buf.mark(x.mark.as_deref()?).filter(|m| !m.is_deleted())?).offset();
                    (off >= s.offset() && off <= iter.offset()).then_some((off, i))
                }).max()?.1;
                Some((DiagId::Finding(sec.source, Rc::from(path), i), doc.byte_offset(&s)..doc.byte_offset(&e)))
            })?;
            Some((self.current_finding(&id, None)?, range))
        }
    }
}

// ───────────────────────── Navigation, hooks, hover & log viewer ─────────────────────────

compact! {
    fn spawn_apply_fix(state: &Rc<WindowState>, problem: Problem) {
        let st = state.clone();
        glib::spawn_future_local(async move { if let Err(e) = crate::quickfix::apply(&st, &problem).await { st.toast(&e); } });
    }
    fn scroll_after_frame(ed: &Rc<Editor>) { ed.after_first_frame(|e| e.view().scroll_to_mark(&e.buffer().get_insert(), 0.0, true, 0.0, 0.3)); }
    fn group_by_file<'a>(items: impl Iterator<Item = (&'a Path, Row)>, name_of: impl Fn(&Path) -> String, count_of: impl Fn(&Path) -> usize) -> Vec<Group> {
        let (mut gs, mut last): (Vec<Group>, Option<&Path>) = (Vec::new(), None);
        for (p, r) in items {
            match gs.last_mut() {
                Some(g) if last == Some(p) => g.rows.push(r),
                _ => gs.push(Group { heading: Heading { name: name_of(p), count: count_of(p), section: None }, rows: vec![r] }),
            }
            last = Some(p);
        }
        gs
    }
    fn step_target(problems: &[Problem], from: Option<usize>, cursor: Option<(&Path, u32)>, line: impl Fn(usize) -> Option<u32>, forward: bool) -> Option<usize> {
        let ord: Vec<usize> = (0..problems.len()).filter(|&i| problems[i].line.is_some()).collect();
        let n = ord.len();
        if n == 0 { return None; }
        let step = |k: usize| ord[if forward { (k + 1) % n } else { (k + n - 1) % n }];
        if let Some(k) = from.and_then(|i| ord.iter().position(|&j| j == i)) { return Some(step(k)); }
        let end = || Some(ord[if forward { 0 } else { n - 1 }]);
        let Some((path, cl)) = cursor else { return end(); };
        let here: Vec<usize> = (0..n).filter(|&k| problems[ord[k]].path == path).collect();
        let (Some(&first), Some(&last)) = (here.first(), here.last()) else { return end(); };
        let found = if forward { here.iter().find(|&&k| line(ord[k]).is_some_and(|l| l > cl)) } else { here.iter().rev().find(|&&k| line(ord[k]).is_some_and(|l| l < cl)) };
        Some(found.map_or_else(|| step(if forward { last } else { first }), |&k| ord[k]))
    }
    fn diag_colors(dark: bool) -> (gtk::gdk::RGBA, gtk::gdk::RGBA) {
        if dark { (gtk::gdk::RGBA::new(DARK_ERR.0, DARK_ERR.1, DARK_ERR.2, 1.0), gtk::gdk::RGBA::new(0.973, 0.784, 0.235, 1.0)) }
        else { (gtk::gdk::RGBA::new(0.88, 0.11, 0.14, 1.0), gtk::gdk::RGBA::new(0.90, 0.65, 0.04, 1.0)) }
    }
    fn ensure_tag(buf: &sourceview5::Buffer, name: &str, color: gtk::gdk::RGBA) -> gtk::TextTag {
        let tbl = buf.tag_table();
        let tag = tbl.lookup(name).unwrap_or_else(|| { let t = gtk::TextTag::builder().name(name).underline(pango::Underline::Error).build(); tbl.add(&t); t });
        tag.set_underline_rgba(Some(&color));
        tag
    }
    fn file_name(path: &Path, root: &Path) -> String { path.strip_prefix(root.parent().unwrap_or(Path::new("/"))).unwrap_or(path).display().to_string() }
    pub async fn open_at_line(state: &Rc<WindowState>, path: &Path, line: Option<u32>) -> Result<Rc<Editor>, String> {
        let ed = state.open_file(path).await?;
        if let Some(l) = line { goto_line(&ed, l); scroll_after_frame(&ed); }
        Ok(ed)
    }
    pub fn goto_line(editor: &Editor, line: u32) {
        let buf = editor.buffer();
        let last = buf.line_count().saturating_sub(1);
        let mut it = some_or!(buf.iter_at_line(i32::try_from(line.saturating_sub(1)).map_or(last, |l| l.min(last))));
        while !it.ends_line() && it.char().is_whitespace() { it.forward_char(); }
        buf.place_cursor(&it);
        editor.view().scroll_to_mark(&buf.get_insert(), 0.0, true, 0.0, 0.3);
        editor.view().grab_focus();
    }
    pub fn reveal(state: &WindowState) { state.sidebar.show_page(PAGE_PROBLEMS); }
    pub fn install(state: &Rc<WindowState>) {
        if let Some(b) = state.build.get() { state.sidebar.problems.set_child(Some(&b.diagnostics().0.host)); }
        for (n, fwd) in [("problem-next", true), ("problem-prev", false)] {
            add_action(&state.window, n, weak_cb!(state, |s| if let Some(b) = s.build.get() { b.diagnostics().goto_problem(fwd); }));
        }
        add_action(&state.window, "quick-fix", weak_cb!(state, |s| if let Some(b) = s.build.get() { b.diagnostics().quick_fix_at_cursor(&s); }));
        add_action(&state.window, "show-build-log", weak_cb!(state, |s| show_build_log(&s)));
        for (a, t) in [("win.quick-fix", "Quick Fix"), ("win.show-build-log", "View Build Log")] {
            crate::app::describe_action(a, t, crate::app::ShortcutGroup::BuildPdf, None);
        }
        crate::app::set_default_accels(state, ACCELS);
    }
    pub fn attach_editor(state: &Rc<WindowState>, editor: &Rc<Editor>) {
        if let Some(b) = state.build.get() { b.diagnostics().attach_editor(editor); }
        let (ws, we) = (Rc::downgrade(state), Rc::downgrade(editor));
        glib::idle_add_local_once(move || if let (Some(st), Some(ed)) = (ws.upgrade(), we.upgrade()) {
            let (ws, we) = (Rc::downgrade(&st), Rc::downgrade(&ed));
            hover::register(ed.view(), HOVER_PRIORITY, move |ctx| {
                let (st, ed) = (ws.upgrade()?, we.upgrade()?);
                let panel = st.build.get()?.diagnostics();
                let on = panel.problems_on_line(&ed, ctx.at.line + 1);
                let (idx, prob) = on.first()?.clone();
                let (extra, ls) = (on.len().saturating_sub(1), ctx.at.line_start());
                ctx.set_range((ls + ctx.at.line_text.len() - ctx.at.line_text.trim_start().len()).min(ctx.at.offset)..(ls + ctx.at.line_text.len()).max(ctx.at.offset));
                let exp = crate::quickfix::explanation(&prob);
                let exp_text = exp.as_ref().map(|e| e.text.clone());
                if exp.as_ref().is_some_and(|e| e.fix.is_some()) {
                    if let Some(l) = panel.fix_label(idx) {
                        return Some(hover::HoverContent::Widget(hover_card(&st, ed.view(), idx, &prob, exp_text.as_deref(), Some((l, String::new())), extra)));
                    }
                    let (st, view) = (st.clone(), ed.view().clone());
                    return Some(hover::HoverContent::pending(async move {
                        let prop = crate::quickfix::proposal(&st, &prob).await.map(|p| (p.label, p.description));
                        Some(hover::HoverContent::Widget(hover_card(&st, &view, idx, &prob, exp_text.as_deref(), prop, extra)))
                    }));
                }
                Some(hover::HoverContent::Widget(hover_card(&st, ed.view(), idx, &prob, exp_text.as_deref(), None, extra)))
            });
        });
        crate::lint::attach_editor(state, editor);
    }
    pub fn detach_editor(state: &Rc<WindowState>, editor: &Rc<Editor>) { crate::lint::detach_editor(state, editor); }
    fn hover_card(state: &Rc<WindowState>, view: &crate::editor::TexView, idx: usize, problem: &Problem, exp: Option<&str>, fix: Option<(String, String)>, extra: usize) -> gtk::Widget {
        let (inm, icls) = sev_icon(problem.severity);
        let icon = set!(gtk::Image::from_icon_name(inm); set_css_classes(&[icls]), set_valign(gtk::Align::Start), set_can_focus(false));
        let title = set!(mk_label(Some(display_message(&problem.message)), &["heading"], true); set_max_width_chars(56), set_can_focus(false));
        let head = set!(pack!(Horizontal, 6, [], &icon, &title); set_can_focus(false));
        let root = set!(pack!(Vertical, 6, [], &head); set_can_focus(false));
        if let Some(t) = exp { root.append(&set!(mk_label(Some(t), &["dim-label", "lemma-hover-text"], true); set_max_width_chars(56), set_can_focus(false))); }
        let acts = set!(gtk::Box::new(gtk::Orientation::Horizontal, 6); set_can_focus(false));
        if let Some((l, desc)) = fix {
            let b = fix_button(&l, &desc, 28, false);
            let (ws, wv, p) = (Rc::downgrade(state), view.downgrade(), problem.clone());
            b.connect_clicked(move |_| {
                if let Some(v) = wv.upgrade() { hover::hide(&v); }
                if let Some(s) = ws.upgrade() { spawn_apply_fix(&s, p.clone()); }
            });
            acts.append(&b);
        }
        let ask = ask_agent_button(false);
        let (ws, wv) = (Rc::downgrade(state), view.downgrade());
        ask.connect_clicked(move |_| {
            if let Some(v) = wv.upgrade() { hover::hide(&v); }
            if let Some(s) = ws.upgrade() && let Some(b) = s.build.get() { b.diagnostics().ask_agent(idx); }
        });
        acts.append(&ask);
        if extra > 0 { acts.append(&set!(mk_label(Some(&format!("+{extra} more")), &["caption", "dim-label"], false); set_valign(gtk::Align::Center), set_margin_start(4), set_can_focus(false))); }
        root.append(&acts);
        root.upcast()
    }
    pub(crate) fn find_build_log_paths(root: &Path, outdir: &str, pdf_hint: Option<&Path>) -> (Option<PathBuf>, Option<PathBuf>) {
        let (dir, stem) = (root.parent().unwrap_or(Path::new("/")), root.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
        let out = (!outdir.trim().is_empty()).then(|| crate::fsutil::clean_path(&dir.join(outdir.trim())));
        let mut logs: Vec<PathBuf> = pdf_hint.map(|p| p.with_extension("log")).into_iter().collect();
        if !stem.is_empty() {
            for ext in ["log", "rstex.log", "latexmk.log"] {
                if let Some(o) = &out { logs.push(o.join(format!("{stem}.{ext}"))); }
                logs.push(dir.join(format!("{stem}.{ext}")));
            }
        }
        let log = logs.into_iter().find(|p| p.is_file());
        let mut blgs = Vec::new();
        if !stem.is_empty() {
            for d in [log.as_ref().and_then(|l| l.parent()), out.as_deref(), Some(dir)].into_iter().flatten() { blgs.push(d.join(format!("{stem}.blg"))); }
        }
        (log, blgs.into_iter().find(|p| p.is_file()))
    }
    fn is_log_error(line: &str) -> bool {
        line == "!" || line.starts_with("! ") || line.bytes().enumerate().any(|(i, b)| b == b':' && i > 0 && {
            let r = &line[i + 1..]; let d = r.bytes().take_while(u8::is_ascii_digit).count();
            d > 0 && r.as_bytes().get(d..d + 2) == Some(b": ")
        })
    }
    pub fn show_build_log(state: &Rc<WindowState>) {
        let Some(root) = state.build.get().and_then(|b| b.last_root().or_else(|| b.root())).or_else(|| state.active_editor().map(|e| e.document().path().to_path_buf())) else {
            return state.toast("No build log available yet");
        };
        let (outdir, pdf_hint, state) = (state.config.build.outdir.clone(), state.build.get().and_then(|b| b.last_outcome()).and_then(|o| o.pdf), state.clone());
        glib::spawn_future_local(async move {
            let Ok((lp, lt, bp, bt)) = gio::spawn_blocking(move || {
                let (lp, bp) = find_build_log_paths(&root, &outdir, pdf_hint.as_deref());
                let rd = |p: &Option<PathBuf>| p.as_ref().and_then(|p| crate::fsutil::read_regular_bounded(p, MAX_LOG_BYTES));
                let (l, b) = (rd(&lp), rd(&bp));
                (lp, l, bp, b)
            }).await else { return state.toast("Could not read build log"); };
            let (mut combined, mut subs) = (String::new(), Vec::new());
            if let (Some(p), Some(t)) = (&lp, &lt) { subs.push(crate::review_ui::relative_name(&state, p)); combined.push_str(t); }
            if let (Some(p), Some(t)) = (&bp, &bt) {
                let rel = crate::review_ui::relative_name(&state, p); subs.push(rel.clone());
                if !combined.is_empty() { if !combined.ends_with('\n') { combined.push('\n'); } combined.push_str(&format!("\n── {rel} ──\n")); }
                combined.push_str(t);
            }
            if combined.is_empty() { return state.toast("No build log found yet — build the document first"); }
            let copy = set!(gtk::Button::with_label("Copy Log"); set_tooltip_text(Some("Copy the build log to the clipboard")));
            let hdr = set!(adw::HeaderBar::new(); set_title_widget(Some(&adw::WindowTitle::new("Build Log", &subs.join(" · ")))), pack_end(&copy));
            let buf = gtk::TextBuffer::new(None); buf.set_text(&combined);
            let bg = if adw::StyleManager::default().is_dark() { gtk::gdk::RGBA::new(DARK_ERR.0, DARK_ERR.1, DARK_ERR.2, 0.20) } else { gtk::gdk::RGBA::new(0.878, 0.106, 0.141, 0.12) };
            let tag = gtk::TextTag::builder().name("log-error").paragraph_background_rgba(&bg).build();
            buf.tag_table().add(&tag);
            for (i, l) in combined.lines().enumerate() {
                if is_log_error(l) && let (Ok(a), Ok(b)) = (i32::try_from(i), i32::try_from(i + 1)) && let Some(s) = buf.iter_at_line(a) {
                    buf.apply_tag(&tag, &s, &buf.iter_at_line(b).unwrap_or_else(|| buf.end_iter()));
                }
            }
            let view = set!(gtk::TextView::with_buffer(&buf); set_editable(false), set_cursor_visible(false), set_monospace(true), set_wrap_mode(gtk::WrapMode::WordChar), set_left_margin(12), set_right_margin(12), set_top_margin(8), set_bottom_margin(24));
            view.update_property(&[gtk::accessible::Property::Label("Build log output")]);
            let sc = set!(gtk::ScrolledWindow::new(); set_child(Some(&view)), set_vexpand(true), set_hexpand(true));
            let content = set!(adw::ToolbarView::new(); add_top_bar(&hdr), set_content(Some(&sc)));
            let dialog = set!(adw::Dialog::new(); set_title("Build Log"), set_content_width(820), set_content_height(560), set_child(Some(&content)));
            let txt = combined.clone();
            copy.connect_clicked(weak_cb!(&state, |s, _b| { s.window.clipboard().set_text(&txt); s.toast("Build log copied"); }));
            let first_err = combined.lines().position(|l| l == "!" || l.starts_with("! ")).or_else(|| combined.lines().position(is_log_error));
            dialog.present(Some(&state.window));
            if let Some(l) = first_err.and_then(|l| i32::try_from(l).ok()) {
                let (wv, wb) = (view.downgrade(), buf.downgrade());
                glib::idle_add_local_once(move || if let (Some(v), Some(b)) = (wv.upgrade(), wb.upgrade()) && let Some(mut it) = b.iter_at_line(l) { b.place_cursor(&it); v.scroll_to_iter(&mut it, 0.0, true, 0.0, 0.25); });
            }
        });
    }
    fn iters_at_bytes(doc: &Document, buf: &sourceview5::Buffer, offsets: &[usize]) -> HashMap<usize, gtk::TextIter> {
        if doc.gtk_lines_match() { return offsets.iter().filter_map(|&o| doc.iter_at_byte(o).map(|it| (o, it))).collect(); }
        let mut sorted = offsets.to_vec(); sorted.sort_unstable(); sorted.dedup();
        let (text, mut out, mut byte, mut chars) = (crate::document::buffer_text(buf), HashMap::new(), 0usize, 0i32);
        for t in sorted {
            if t <= text.len() && text.is_char_boundary(t) { chars += i32::try_from(text[byte..t].chars().count()).unwrap_or(i32::MAX); byte = t; out.insert(t, buf.iter_at_offset(chars)); }
        }
        out
    }
    fn remove_marks<'a>(editor: &Editor, marks: impl Iterator<Item = &'a str>) {
        let buf = editor.buffer();
        for n in marks { if let Some(m) = buf.mark(n).filter(|m| !m.is_deleted()) { buf.delete_mark(&m); } }
    }
    fn ask_agent_button(focusable: bool) -> gtk::Button {
        set!(gtk::Button::with_label("Ask Agent"); set_tooltip_text(Some("Ask the agent to fix this")), set_can_focus(focusable), set_focus_on_click(focusable))
    }
    fn fix_button(label: &str, desc: &str, max_chars: i32, focusable: bool) -> gtk::Button {
        let ic = set!(gtk::Image::from_icon_name("error-correct-symbolic"); set_can_focus(focusable));
        let l = set!(gtk::Label::new(Some(label)); set_ellipsize(pango::EllipsizeMode::End), set_max_width_chars(max_chars), set_can_focus(focusable));
        let c = set!(pack!(Horizontal, if focusable { 6 } else { 4 }, [], &ic, &l); set_can_focus(focusable));
        let b = set!(gtk::Button::new(); set_child(Some(&c)), set_css_classes(&["suggested-action"]), set_can_focus(focusable), set_focus_on_click(focusable));
        if !desc.is_empty() { b.set_tooltip_text(Some(desc)); }
        b
    }
    fn details_box(text: Option<&str>) -> (gtk::Widget, adw::WrapBox) {
        let a = set!(adw::WrapBox::new(); set_child_spacing(6), set_line_spacing(6));
        let d = set!(gtk::Box::new(gtk::Orientation::Vertical, 6); add_css_class("lemma-problem-details"));
        if let Some(t) = text { d.append(&mk_label(Some(t), &["dim-label"], true)); }
        d.append(&a);
        (d.upcast(), a)
    }
    fn popup_menu(menu: &gio::Menu, host: &gtk::Widget, row: &gtk::Widget, at: Option<(f64, f64)>) {
        let pop = set!(gtk::PopoverMenu::from_model(Some(menu)); set_has_arrow(false), set_parent(host));
        let rect = at.and_then(|(x, y)| row.compute_point(host, &gtk::graphene::Point::new(x as f32, y as f32)))
            .map(|p| gtk::gdk::Rectangle::new(p.x() as i32, p.y() as i32, 1, 1))
            .unwrap_or_else(|| row.compute_bounds(host).map_or(gtk::gdk::Rectangle::new(0, 0, 1, 1), |b| gtk::gdk::Rectangle::new(b.x() as i32, b.y() as i32, b.width() as i32, b.height() as i32)));
        pop.set_pointing_to(Some(&rect));
        pop.connect_closed(|p| { let p = p.clone(); glib::idle_add_local_once(move || if p.parent().is_some() { p.unparent(); }); });
        pop.popup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    compact! {
        fn d(p: &Path, l: Option<u32>, s: Severity, m: &str) -> Diagnostic { Diagnostic { path: p.to_path_buf(), line: l, severity: s, message: m.into(), context: None, source: DiagSource::Tex } }
        #[test]
        fn problems_and_helpers() {
            let dir = crate::fsutil::private_temp_dir("lemma-diag-").unwrap();
            let (root, aux, chap) = (dir.join("main.tex"), dir.join(".build/main.aux"), dir.join("ch.tex"));
            let ps = problems_from(&[d(&chap, Some(20), Severity::Warning, "w"), d(&root, Some(5), Severity::Error, "e"), d(&aux, Some(9), Severity::Error, "a"), d(&root, Some(5), Severity::Error, "e")], &root, ".build");
            assert_eq!((ps.len(), ps[0].path.as_path(), ps[0].line, ps[0].context.as_deref()), (3, root.as_path(), None, Some("in main.aux")));
            assert_eq!((ps[1].line, ps[2].path.as_path(), counts(&ps)), (Some(5), chap.as_path(), (2, 1, 0)));
            assert_eq!(summary(1, 2, 1), "1 error · 2 warnings · 1 bad box");
            assert_eq!(display_message("Citation `a' undefined on input line 12."), "Citation `a' undefined");
            assert_eq!((moved_line(10, (5, 1, 3)), moved_line(5, (4, 3, 1))), (12, 5));
            assert_eq!((step_target(&ps, None, Some((&root, 1)), |i| ps[i].line, true), step_target(&ps, Some(1), None, |i| ps[i].line, true), step_target(&ps, Some(1), None, |i| ps[i].line, false)), (Some(1), Some(2), Some(2)));
            assert!(is_log_error("! Undefined control sequence.") && is_log_error("./main.tex:12: Missing $ inserted."));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
