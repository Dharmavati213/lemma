//! Build queue, header-bar indicator, status bar, root/engine detection, and PDF/Problems wiring.

use crate::diagnostics_panel::{self, DiagnosticsPanel, EditJournal, Problem};
use crate::fsutil::{display_name, lock};
use crate::saver::SaveError;
use crate::{ui::add_action, weak_cb, window::WindowState};
use adw::prelude::*;
use lemma_build::preamble::{self, Preamble};
use lemma_build::{
    Build, BuildOutcome, BuildQueue, BuildRequest, BuildStatus, Canceller, Compiler, Engine,
    PdfStamp, RootGuess, RootSource, copy_pdf_beside_root, detect_engine, detect_root,
};
use lemma_syntax::{FileIndex, IncludeKind, ProjectIndex, index_file};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reason {
    #[default]
    Manual,
    Save,
    AgentCompile,
    AgentTurnEnd,
}

const ACCELS: &[(&str, &[&str])] = &[("win.stop-build", &["<Shift>F5"])];
pub const LATEXMK_MISSING: &str = "latexmk was not found: install TeX Live, MacTeX or MiKTeX \
                                   (with Perl on Windows), or set [build] latexmk in config.toml";
pub const RSTEX_MISSING: &str = "rstex was not found: put rstex on PATH, set [build] rstex in \
                                 config.toml, or switch [build] compiler to \"auto\" or \"latexmk\"";
const CSS: &str = ".lemma-build-indicator { padding: 2px 6px; }";
const ROOT_SEARCH_LEVELS: usize = 2;
const MAX_INDEXED_FILES: usize = 300;
const MAX_INDEXED_BYTES: u64 = 1 << 20;
const TAB_DETECTION_REUSE: Duration = Duration::from_secs(30);

pub type RootDialogHook = dyn Fn() -> Option<PathBuf>;
type SharedStop = Arc<Mutex<(bool, Option<Canceller>)>>;
type Finished = (BuildOutcome, Vec<Problem>, Option<String>);
type FinishedFn = dyn Fn(&BuildOutcome);
type MadeWith = (Option<PathBuf>, Option<PathBuf>);
type TabCache = (
    Vec<(PathBuf, u64)>,
    HashMap<PathBuf, (MadeWith, Instant, Detection)>,
);

thread_local! {
    static ROOT_DIALOG_HOOK: RefCell<Option<Rc<RootDialogHook>>> = const { RefCell::new(None) };
}

pub fn set_root_dialog_hook(hook: Option<Box<RootDialogHook>>) {
    ROOT_DIALOG_HOOK.with_borrow_mut(|h| *h = hook.map(Rc::from));
}

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),+ $(,)?) => {{ $($w.$m($($a),*);)+ }};
}
macro_rules! with {
    ($w:expr; $($m:ident($($a:expr),*)),+ $(,)?) => {{ let w = $w; $(w.$m($($a),*);)+ w }};
}
macro_rules! structs {
    ($($(#[$m:meta])* $v:vis struct $n:ident { $($fv:vis $f:ident : $t:ty),* $(,)? })*) => {
        $($(#[$m])* $v struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($v:vis fn $n:ident($($p:tt)*) $(-> $r:ty)? $b:block)*) => {
        $($v fn $n($($p)*) $(-> $r)? $b)*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

enum BuildMsg {
    Started,
    Finished(Box<Finished>),
}

structs! {
    struct Running { req: BuildRequest, reason: Reason, clean: bool, stop: SharedStop, stop_req: bool, journal: Option<EditJournal> }
    #[derive(Default)]
    struct State {
        queue: BuildQueue, preparing: bool, again: Option<Reason>, stop_gen: u64,
        waiting: (Reason, Option<EditJournal>, bool), running: Option<Running>,
        remembered_root: Option<PathBuf>, chosen_roots: HashMap<PathBuf, PathBuf>,
        tab_detections: TabCache, detections: u64, last: (Option<BuildOutcome>, Option<PathBuf>),
        finished: Vec<Rc<FinishedFn>>, toast: Option<adw::Toast>, clean_next: bool, missing_told: bool,
    }
    pub struct BuildController { inner: Rc<Inner> }
    struct Inner { state: Weak<WindowState>, auto_build: Cell<bool>, diagnostics: DiagnosticsPanel, ind: Indicator, st: RefCell<State> }
}
struct Indicator(
    gtk::Button,
    adw::Spinner,
    gtk::Label,
    gtk::Image,
    gtk::Label,
    gtk::Image,
    gtk::Label,
);
struct DetectInput(
    PathBuf,
    Vec<(PathBuf, String)>,
    Option<PathBuf>,
    Option<PathBuf>,
    Option<PathBuf>,
);
#[derive(Clone, Debug)]
struct Detection(Option<PathBuf>, bool, Engine, Vec<PathBuf>);

impl BuildController {
    one_liners! {
        pub fn request(&self, reason: Reason) { self.inner.request(reason); }
        pub fn stop(&self) { self.inner.stop(); }
        pub fn toast(&self) -> Option<adw::Toast> { self.inner.st.borrow().toast.clone() }
        pub fn is_running(&self) -> bool { self.inner.st.borrow().running.is_some() }
        pub fn is_busy(&self) -> bool { let st = self.inner.st.borrow(); st.preparing || st.queue.is_running() }
        pub fn auto_build_enabled(&self) -> bool { self.inner.auto_build.get() }
        pub fn set_auto_build(&self, on: bool) { self.inner.set_auto_build(on); }
        pub fn last_outcome(&self) -> Option<BuildOutcome> { self.inner.st.borrow().last.0.clone() }
        pub fn last_root(&self) -> Option<PathBuf> { self.inner.st.borrow().last.1.clone() }
        pub fn connect_finished(&self, f: impl Fn(&BuildOutcome) + 'static) { self.inner.st.borrow_mut().finished.push(Rc::new(f)); }
        pub fn diagnostics(&self) -> &DiagnosticsPanel { &self.inner.diagnostics }
        pub fn root(&self) -> Option<PathBuf> { self.inner.st.borrow().remembered_root.clone() }
        pub fn show_existing_pdf(&self) -> impl Future<Output = Result<PathBuf, String>> + use<> {
            let inner = self.inner.clone(); async move { inner.show_existing_pdf(false).await }
        }
        pub fn detections(&self) -> u64 { self.inner.st.borrow().detections }
    }
}

impl Inner {
    one_liners! {
        fn set_auto_build(&self, on: bool) {
            self.auto_build.set(on);
            if let Some(a) = self.state.upgrade().and_then(|s| s.window.lookup_action("toggle-auto-build"))
                .and_then(|a| a.downcast::<gio::SimpleAction>().ok()) { a.set_state(&on.into()); }
        }
        fn chosen_root(&self, file: &Path) -> Option<PathBuf> {
            let map = &self.st.borrow().chosen_roots;
            file.ancestors().skip(1).find_map(|d| map.get(d)).cloned()
        }
        fn enqueue(self: &Rc<Self>, request: BuildRequest, reason: Reason, journal: EditJournal) {
            let mut journal = Some(journal);
            let (clean, start) = {
                let mut st = self.st.borrow_mut();
                let (clean, start) = (std::mem::take(&mut st.clean_next), st.queue.request(request));
                if start.is_none() { st.waiting = (reason, journal.take(), st.waiting.2 | clean); }
                (clean, start)
            };
            match start { Some(req) => self.start(req, reason, journal, clean), None => self.show_running() }
        }
        fn replace_toast(self: &Rc<Self>, state: &WindowState, toast: Option<adw::Toast>) {
            let old = std::mem::replace(&mut self.st.borrow_mut().toast, toast.clone());
            if let Some(old) = old { old.dismiss(); }
            let Some(toast) = toast else { return };
            toast.connect_dismissed(weak_cb!(self, |i, t| {
                let mut st = i.st.borrow_mut();
                if st.toast.as_ref() == Some(t) { st.toast = None; }
            }));
            state.toasts.add_toast(toast);
        }
        fn spawn_existing_pdf(self: &Rc<Self>, tab_switch: bool, msg: &'static str) {
            let inner = self.clone();
            glib::spawn_future_local(async move {
                if let Err(e) = inner.show_existing_pdf(tab_switch).await { tracing::debug!("{msg}: {e}"); }
            });
        }
        fn set_build_btn(btn: &adw::SplitButton, icon: &str, act: &str, label: &str) {
            set!(btn; set_icon_name(icon), set_action_name(Some(act)));
            btn.upcast_ref::<gtk::Widget>().update_property(&[gtk::accessible::Property::Label(label)]);
        }
    }

    fn request(self: &Rc<Self>, reason: Reason) {
        let mut generation = body! {
            let mut st = self.st.borrow_mut();
            if st.preparing { st.again = Some(reason); return; }
            st.preparing = true; st.stop_gen
        };
        let inner = self.clone();
        glib::spawn_future_local(async move {
            let mut reason = reason;
            loop {
                let prepared = inner.prepare(reason).await;
                let stopped = inner.st.borrow().stop_gen != generation;
                match prepared {
                    Ok(_) if stopped => tracing::info!("build request dropped: Stop while saving"),
                    Ok((req, journal)) => inner.enqueue(req, reason, journal),
                    Err(msg) => body! {
                        if !stopped { inner.st.borrow_mut().clean_next = false; }
                        if let Some(m) = msg && let Some(s) = inner.state.upgrade() {
                            inner.replace_toast(&s, Some(with!(adw::Toast::new(&m); set_use_markup(false))));
                            s.status.build.set_text(&m);
                        }
                    },
                }
                let mut st = inner.st.borrow_mut();
                match st.again.take() {
                    Some(n) => (generation, reason) = (st.stop_gen, n),
                    None => {
                        st.preparing = false;
                        break;
                    }
                }
            }
        });
    }

    async fn prepare(
        self: &Rc<Self>,
        reason: Reason,
    ) -> Result<(BuildRequest, EditJournal), Option<String>> {
        body! {
            let state = self.state.upgrade().ok_or(None)?;
            if let Err(failures) = state.workspace.save_all_dirty().await {
                let names: Vec<_> = failures.iter().map(|(p, e)| format!("{}: {e}", display_name(p))).collect();
                let msg = format!("Not building: could not save {}", names.join(", "));
                let mut others = false;
                for (path, e) in &failures {
                    match state.workspace.get(path) {
                        Some(doc) if *e == SaveError::ExternallyModified => state.offer_overwrite_and_build(&doc, reason),
                        _ => others = true,
                    }
                }
                if others { return Err(Some(msg)); }
                state.status.build.set_text(&msg);
                return Err(None);
            }
            let journal = EditJournal::start(&state.workspace.documents());
            let mut det = self.detect_for_active(&state, None).await?;
            if det.0.is_none() {
                if reason != Reason::Manual {
                    state.status.build.set_text("Not built: no main document (F5 to choose one)");
                    return Err(None);
                }
                let chosen = self.ask_root(&state).await?;
                let dir = state.active_editor().and_then(|e| e.document().path().parent().map(Path::to_path_buf));
                if let Some(dir) = dir { self.st.borrow_mut().chosen_roots.insert(dir, chosen.clone()); }
                det = self.detect_for_active(&state, Some(chosen)).await?;
            }
            let root = det.0.ok_or(None)?;
            if !det.1 { return Err(Some(format!("The main document {} does not exist", root.display()))); }
            self.st.borrow_mut().remembered_root = Some(root.clone());
            let cfg = &state.config.build;
            let compiler = match cfg.compiler {
                lemma_config::BuildCompiler::Auto => Compiler::Auto,
                lemma_config::BuildCompiler::Rstex => Compiler::Rstex,
                lemma_config::BuildCompiler::Latexmk => Compiler::Latexmk,
            };
            Ok((BuildRequest {
                root, engine: det.2, outdir: cfg.outdir.clone(), mirror_dirs: det.3,
                timeout: Duration::from_secs(cfg.timeout_s), compiler,
                rstex: cfg.rstex.clone(), latexmk: cfg.latexmk.clone(),
            }, journal))
        }
    }

    async fn detect_for_active(
        &self,
        state: &Rc<WindowState>,
        forced: Option<PathBuf>,
    ) -> Result<Detection, Option<String>> {
        body! {
            let remembered = self.st.borrow().remembered_root.clone();
            let file = match state.active_editor() {
                Some(e) => e.document().path().to_path_buf(),
                None => forced.clone().or_else(|| remembered.clone()).ok_or_else(|| Some("Open a document to build".into()))?,
            };
            let open = state.workspace.documents().iter().map(|d| (d.path().to_path_buf(), d.text())).collect();
            let chosen = self.chosen_root(&file);
            self.st.borrow_mut().detections += 1;
            let input = DetectInput(file, open, remembered, chosen, forced);
            gio::spawn_blocking(move || detect(input)).await.map_err(|_| Some("Root detection failed unexpectedly".into()))
        }
    }

    async fn detect_for_tab(&self, state: &Rc<WindowState>) -> Result<Detection, Option<String>> {
        body! {
            let Some(ed) = state.active_editor() else { return self.detect_for_active(state, None).await };
            let active = ed.document().path().to_path_buf();
            let mut docs: Vec<_> = state.workspace.documents().iter().map(|d| (d.path().to_path_buf(), d.version())).collect();
            docs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let inputs = (self.st.borrow().remembered_root.clone(), self.chosen_root(&active));
            let cached = {
                let st = self.st.borrow();
                let (cdocs, by_doc) = &st.tab_detections;
                (*cdocs == docs).then(|| by_doc.get(&active)).flatten()
                    .filter(|(m, at, _)| *m == inputs && at.elapsed() < TAB_DETECTION_REUSE)
                    .map(|(_, _, d)| d.clone())
            };
            if let Some(det) = cached { return Ok(det); }
            let det = self.detect_for_active(state, None).await?;
            if det.0.is_some() {
                let mut st = self.st.borrow_mut();
                let (cdocs, by_doc) = &mut st.tab_detections;
                if *cdocs != docs { *cdocs = docs; by_doc.clear(); }
                by_doc.insert(active, (inputs, Instant::now(), det.clone()));
            }
            Ok(det)
        }
    }

    async fn ask_root(&self, state: &Rc<WindowState>) -> Result<PathBuf, Option<String>> {
        body! {
            let missing = || Some("Could not find the main document to build".to_owned());
            if let Some(hook) = ROOT_DIALOG_HOOK.with_borrow(Clone::clone) { return hook().ok_or(None); }
            if state.scripted { return Err(missing()); }
            let filter = with!(gtk::FileFilter::new(); set_name(Some("LaTeX Documents")), add_pattern("*.tex"));
            let filters = with!(gio::ListStore::new::<gtk::FileFilter>(); append(&filter));
            let folder = state.active_editor()
                .and_then(|e| e.document().path().parent().map(Path::to_path_buf))
                .unwrap_or_else(|| state.workspace.root().path().to_path_buf());
            let dialog = gtk::FileDialog::builder().title("Choose the Main Document").modal(true)
                .filters(&filters).default_filter(&filter).initial_folder(&gio::File::for_path(folder)).build();
            match dialog.open_future(Some(&state.window)).await {
                Ok(f) => f.path().ok_or_else(missing),
                Err(e) if e.matches(gtk::DialogError::Dismissed) || e.matches(gtk::DialogError::Cancelled) => Err(None),
                Err(e) => Err(Some(format!("Could not choose the main document: {}", e.message()))),
            }
        }
    }

    fn start(
        self: &Rc<Self>,
        req: BuildRequest,
        reason: Reason,
        journal: Option<EditJournal>,
        clean: bool,
    ) {
        body! {
            let (tool, sfx) = (if req.uses_rstex() { "rstex" } else { "latexmk" }, if clean { ", cleaned first" } else { "" });
            tracing::info!("building {} ({:?}, {tool}, {reason:?}{sfx})", req.root.display(), req.engine);
            let stop = SharedStop::default();
            self.st.borrow_mut().running = Some(Running {
                req: req.clone(), reason, clean, stop: stop.clone(), stop_req: false, journal,
            });
            self.show_running();
            let (tx, rx) = async_channel::unbounded();
            let opts = self.state.upgrade().map_or((false, false), |s| (s.config.build.copy_pdf, s.config.build.fast_preamble));
            let spawned = std::thread::Builder::new().name("build".into()).spawn(move || run_build(&req, clean, opts, &stop, &tx));
            if let Err(e) = spawned { return self.finish((BuildOutcome::spawn_failed(&e), Vec::new(), None)); }
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                while let Ok(msg) = rx.recv().await {
                    let Some(inner) = weak.upgrade() else { return };
                    match msg {
                        BuildMsg::Started => inner.st.borrow_mut().missing_told = false,
                        BuildMsg::Finished(f) => return inner.finish(*f),
                    }
                }
            });
        }
    }

    fn stop(&self) {
        body! {
            let (running, preparing) = {
                let mut st = self.st.borrow_mut();
                (st.stop_gen, st.again, st.clean_next) = (st.stop_gen.wrapping_add(1), None, false);
                st.queue.clear_waiting();
                (st.waiting.1, st.waiting.2) = (None, false);
                if let Some(r) = st.running.as_mut() {
                    r.stop_req = true;
                    let mut slot = lock(&r.stop);
                    slot.0 = true;
                    if let Some(c) = &slot.1 { c.cancel(); }
                }
                (st.running.is_some(), st.preparing)
            };
            if !running && preparing && let Some(s) = self.state.upgrade() { s.status.build.set_text("Build stopped"); }
            self.show_running();
        }
    }

    fn finish(self: &Rc<Self>, (outcome, problems, copy_error): Finished) {
        body! {
            let running = self.st.borrow_mut().running.take();
            let Some(state) = self.state.upgrade() else { return };
            let (root, timeout, reason, journal) = match running {
                Some(r) => { self.st.borrow_mut().last.1 = Some(r.req.root.clone()); (r.req.root, r.req.timeout, r.reason, r.journal) }
                None => (PathBuf::new(), Duration::ZERO, Reason::Manual, None),
            };
            tracing::info!("build of {} finished: {:?} in {:.1?}", root.display(), outcome.status, outcome.elapsed);
            if outcome.has_output() && let (Some(pdf), Some(c)) = (&outcome.pdf, state.pdf.get()) {
                c.open_if_changed(pdf, outcome.pdf_stamp);
            }
            if matches!(outcome.status, BuildStatus::Success | BuildStatus::Errors) {
                match journal {
                    Some(j) => self.diagnostics.set_from_build(problems, &root, j),
                    None => self.diagnostics.set(problems, &root),
                }
            }
            let (next, observers) = {
                let mut st = self.st.borrow_mut();
                st.last.0 = Some(outcome.clone());
                (st.queue.finished(), st.finished.clone())
            };
            self.show_result(&state, &outcome, &root, timeout, reason, copy_error);
            observers.iter().for_each(|obs| obs(&outcome));
            if let Some(next) = next {
                let (reason, journal, clean) = {
                    let w = &mut self.st.borrow_mut().waiting;
                    (w.0, w.1.take(), std::mem::take(&mut w.2))
                };
                self.start(next, reason, journal, clean);
            } else if let Some(pdf) = state.pdf.get() {
                pdf.set_building(false);
            }
        }
    }

    async fn show_existing_pdf(self: &Rc<Self>, tab_switch: bool) -> Result<PathBuf, String> {
        body! {
            let state = self.state.upgrade().ok_or("the window is gone")?;
            let asked = state.pdf.get().and_then(|c| c.requested_generation());
            let det = if tab_switch { self.detect_for_tab(&state).await } else { self.detect_for_active(&state, None).await }
                .map_err(|e| e.unwrap_or_else(|| "the window is gone".into()))?;
            let root = det.0.ok_or("could not find the main document")?;
            if self.st.borrow().remembered_root.is_none() {
                self.st.borrow_mut().remembered_root = Some(root.clone());
                self.update_idle_build_tooltip(&state);
            }
            let outdir = state.config.build.outdir.clone();
            let (pdf, modified, stamp) = gio::spawn_blocking(move || {
                let pdf = existing_pdf(&root, &outdir)?;
                let m = std::fs::metadata(&pdf).and_then(|m| m.modified()).ok();
                Some((pdf.clone(), m, PdfStamp::of(&pdf)))
            }).await.ok().flatten().ok_or("no PDF from an earlier build")?;
            let c = state.pdf.get().ok_or("no PDF preview")?;
            if c.requested_generation() == asked && c.requested_pdf().as_deref() != Some(pdf.as_path()) {
                c.open_if_changed(&pdf, stamp);
            }
            let idle = { let st = self.st.borrow(); st.last.0.is_none() && st.running.is_none() && !st.preparing };
            if idle { state.status.build.set_text(&earlier_pdf_text(modified)); }
            Ok(pdf)
        }
    }

    fn update_idle_build_tooltip(&self, state: &WindowState) {
        body! {
            let target = {
                let st = self.st.borrow();
                if st.running.is_some() { return; }
                st.remembered_root.as_deref().map(display_name)
                    .or_else(|| state.active_editor().map(|e| e.document().display_name()))
            };
            let tip = target.map_or_else(|| "Build Document (F5)".into(), |n| format!("Build {n} (F5)"));
            state.header.build_button.set_tooltip_text(Some(&tip));
        }
    }

    fn show_running(&self) {
        body! {
            let Some(state) = self.state.upgrade() else { return };
            let (text, caption) = {
                let st = self.st.borrow();
                let Some(r) = st.running.as_ref() else { return };
                let name = display_name(&r.req.root);
                let bld = if r.clean { format!("Cleaning and building {name}…") } else { format!("Building {name}…") };
                let text = match (r.stop_req, st.queue.waiting().is_some()) {
                    (true, _) => "Stopping build…".into(),
                    (false, true) => format!("{bld} (another build waits)"),
                    (false, false) => bld,
                };
                let cap = match (r.stop_req, r.clean) { (true, _) => "Stopping…", (false, true) => "Cleaning…", _ => "Building…" };
                (text, cap)
            };
            state.status.build.set_text(&text);
            if let Some(pdf) = state.pdf.get() { pdf.set_building(true); }
            let i = &self.ind;
            set!(i.0; set_visible(true), set_tooltip_text(Some(&text)));
            i.1.set_visible(true);
            set!(i.2; set_text(caption), set_visible(true));
            for w in [i.3.upcast_ref::<gtk::Widget>(), i.4.upcast_ref(), i.5.upcast_ref(), i.6.upcast_ref()] { w.set_visible(false); }
            let btn = &state.header.build_button;
            Self::set_build_btn(btn, "media-playback-stop-symbolic", "win.stop-build", "Stop Build");
            btn.set_tooltip_text(Some("Stop Build (Shift+F5)"));
        }
    }

    fn show_result(
        self: &Rc<Self>,
        state: &Rc<WindowState>,
        outcome: &BuildOutcome,
        root: &Path,
        timeout: Duration,
        reason: Reason,
        copy_error: Option<String>,
    ) {
        body! {
            let idle = self.st.borrow().running.is_none();
            if idle {
                Self::set_build_btn(&state.header.build_button, "media-playback-start-symbolic", "win.build", "Build Document");
                self.update_idle_build_tooltip(state);
            }
            let (errors, warnings, bad_boxes) = self.diagnostics.counts();
            let text = status_text(outcome, errors, warnings);
            state.status.build.set_text(&text);
            let detail = diagnostics_panel::summary(errors, warnings, bad_boxes);
            let missing = compiler_missing_message(outcome);
            let tip = match missing {
                Some(m) => m.to_owned(),
                None if detail.is_empty() || !text.starts_with("Built") => text.clone(),
                None => format!("{text}\n{detail}"),
            };
            let i = &self.ind;
            set!(i.0; set_visible(true), set_tooltip_text(Some(&tip)));
            i.1.set_visible(false);
            i.2.set_visible(false);
            for c in ["success", "error", "dim-label"] { i.3.remove_css_class(c); }
            let (icon, cls) = match outcome.status {
                BuildStatus::Success => ("object-select-symbolic", "success"),
                BuildStatus::Cancelled => ("media-playback-stop-symbolic", "dim-label"),
                _ => ("dialog-error-symbolic", "error"),
            };
            set!(i.3; set_icon_name(Some(icon)), add_css_class(cls), set_visible(true));
            set!(i.4; set_text(&errors.to_string()), set_visible(outcome.status == BuildStatus::Errors && errors > 0));
            let show_w = warnings > 0 && matches!(outcome.status, BuildStatus::Success | BuildStatus::Errors);
            i.5.set_visible(show_w);
            set!(i.6; set_text(&warnings.to_string()), set_visible(show_w));
            if let Some(msg) = missing {
                let told = std::mem::replace(&mut self.st.borrow_mut().missing_told, true);
                if told && reason != Reason::Manual {
                    let stale = self.st.borrow().toast.as_ref().is_some_and(|t| t.title().as_deref() != Some(msg));
                    if stale { self.replace_toast(state, None); }
                    return;
                }
            }
            let msg = match &outcome.status {
                BuildStatus::Errors => Some((match errors {
                    0 => format!("Build of {} failed", display_name(root)),
                    1 => "Build failed: 1 error".into(),
                    n => format!("Build failed: {n} errors"),
                }, true)),
                BuildStatus::TimedOut => Some((format!("Build timed out after {} s and was stopped", timeout.as_secs()), false)),
                BuildStatus::SpawnFailed(e) if missing.is_some() => Some((e.clone(), false)),
                BuildStatus::SpawnFailed(e) => Some((format!("Could not build: {e}"), false)),
                BuildStatus::Success | BuildStatus::Cancelled => None,
            };
            let toast = msg.or_else(|| copy_error.map(|e| (e, false))).map(|(title, show)| {
                let t = with!(adw::Toast::new(&title); set_use_markup(false));
                if show {
                    t.set_button_label(Some("_Show"));
                    t.connect_button_clicked(weak_cb!(state, |s, _t| diagnostics_panel::reveal(&s)));
                }
                t
            });
            self.replace_toast(state, toast);
        }
    }
}

one_liners! {
    fn compiler_missing_message(outcome: &BuildOutcome) -> Option<&'static str> {
        match &outcome.status {
            BuildStatus::SpawnFailed(e) if e == LATEXMK_MISSING => Some(LATEXMK_MISSING),
            BuildStatus::SpawnFailed(e) if e == RSTEX_MISSING => Some(RSTEX_MISSING),
            _ => None,
        }
    }
    pub fn status_text(outcome: &BuildOutcome, errors: usize, warnings: usize) -> String {
        let s = outcome.elapsed.as_secs_f64();
        match &outcome.status {
            BuildStatus::Success if warnings > 0 => format!("Built in {s:.1} s · {warnings} {}", if warnings == 1 { "warning" } else { "warnings" }),
            BuildStatus::Success => format!("Built in {s:.1} s"),
            BuildStatus::Errors => match diagnostics_panel::summary(errors, warnings, 0) {
                sum if sum.is_empty() => "Build failed".into(),
                sum => format!("Build failed: {sum}"),
            },
            BuildStatus::Cancelled => "Build stopped".into(),
            BuildStatus::TimedOut => "Build timed out".into(),
            BuildStatus::SpawnFailed(e) if e == LATEXMK_MISSING => "Not built: latexmk not found".into(),
            BuildStatus::SpawnFailed(e) if e == RSTEX_MISSING => "Not built: rstex not found".into(),
            BuildStatus::SpawnFailed(_) => "Build could not start".into(),
        }
    }
    fn earlier_pdf_text(modified: Option<SystemTime>) -> String {
        let when = modified.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok()).and_then(|s| glib::DateTime::from_unix_local(s).ok());
        let Some(when) = when else { return "PDF from an earlier build".into() };
        let fmt = match glib::DateTime::now_local().ok() {
            Some(n) if n.year() == when.year() && n.day_of_year() == when.day_of_year() => "%H:%M",
            Some(n) if n.year() == when.year() => "%-d %b %H:%M",
            _ => "%-d %b %Y",
        };
        when.format(fmt).map_or_else(|_| "PDF from an earlier build".into(), |t| format!("PDF from {t}"))
    }
    fn spawn_failed(rstex: bool, err: &io::Error) -> BuildOutcome {
        if err.kind() != io::ErrorKind::NotFound { return BuildOutcome::spawn_failed(err); }
        BuildOutcome::spawn_failed(&io::Error::new(err.kind(), if rstex { RSTEX_MISSING } else { LATEXMK_MISSING }))
    }
    fn read_index(path: &Path) -> FileIndex {
        crate::fsutil::read_regular_bounded(path, MAX_INDEXED_BYTES).map(|t| index_file(&t)).unwrap_or_default()
    }
    fn existing_pdf(root: &Path, outdir: &str) -> Option<PathBuf> {
        let (dir, pdf) = (root.parent()?, root.with_extension("pdf"));
        let name = pdf.file_name()?;
        [dir.join(outdir).join(name), dir.join(name)].into_iter().find(|p| p.is_file())
    }
    pub(crate) fn install_css_once(id: &'static str, css: &'static str) { crate::ui::install_css_once(id, css); }
}

fn run_build(
    req: &BuildRequest,
    clean: bool,
    (copy_pdf, fast_preamble): (bool, bool),
    stop: &SharedStop,
    tx: &async_channel::Sender<BuildMsg>,
) {
    body! {
        let record_cancel = |c: Canceller| {
            let mut slot = lock(stop);
            if slot.0 { c.cancel(); }
            slot.1 = Some(c);
        };
        let started = |c: Canceller| { record_cancel(c); let _ = tx.send_blocking(BuildMsg::Started); };
        let rstex = req.uses_rstex();
        let run = |b: io::Result<Build>| match b {
            Ok(b) => { started(b.canceller()); b.wait() }
            Err(e) => spawn_failed(rstex, &e),
        };
        let mut dump = false;
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            if clean {
                match Build::clean(req, started) {
                    Ok(()) => preamble::clear_preamble(req),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => return BuildOutcome::cancelled(),
                    Err(e) => return spawn_failed(rstex, &e),
                }
            }
            let pre = if fast_preamble && !rstex { preamble::preamble_for(req) } else { Preamble::Unsupported };
            let Preamble::Current(fmt) = pre else { dump = matches!(pre, Preamble::Stale); return run(Build::start(req)); };
            let out = run(Build::start_with(req, &fmt));
            if !preamble::format_failed(req) { return out; }
            tracing::warn!("precompiled preamble of {} failed to load; building without it", req.root.display());
            preamble::give_up(req);
            run(Build::start_forced(req))
        })).unwrap_or_else(|_| BuildOutcome::spawn_failed(&io::Error::other("the build thread panicked")));
        let built = matches!(outcome.status, BuildStatus::Success | BuildStatus::Errors);
        let problems = diagnostics_panel::problems_from(&outcome.report.diagnostics, &req.root, &req.outdir);
        let copy_error = outcome.pdf.as_ref().filter(|_| copy_pdf && outcome.has_output()).and_then(|pdf| {
            let e = copy_pdf_beside_root(pdf, &req.root).err()?;
            tracing::warn!("cannot copy {} next to root: {e}", pdf.display());
            Some(format!("Could not update {} next to {}: {e}", display_name(pdf), display_name(&req.root)))
        });
        let _ = tx.send_blocking(BuildMsg::Finished(Box::new((outcome, problems, copy_error))));
        if dump && built && !lock(stop).0 {
            let t0 = Instant::now();
            match preamble::dump_preamble_with(req, record_cancel) {
                Ok(true) => tracing::info!("precompiled preamble of {} in {:.1?}", req.root.display(), t0.elapsed()),
                Ok(false) => {}
                Err(e) => tracing::warn!("cannot precompile the preamble: {e}"),
            }
        }
    }
}

fn detect(inp: DetectInput) -> Detection {
    body! {
        let mut index = ProjectIndex::default();
        for (p, t) in &inp.1 { index.update_file(p.clone(), Arc::new(index_file(t))); }
        let text = inp.1.iter().find(|(p, _)| *p == inp.0).map_or("", |(_, t)| t.as_str());
        let guess = match &inp.4 {
            Some(r) => RootGuess { root: Some(r.clone()), source: RootSource::Remembered },
            None => {
                let own = index.files.get(&inp.0).cloned().unwrap_or_else(|| Arc::new(index_file(text)));
                if own.magic.root.is_none() && own.magic.subfiles_parent.is_none() && !(own.has_documentclass && own.has_begin_document) {
                    index_nearby(&inp.0, &mut index);
                }
                let g = detect_root(&inp.0, text, &index, inp.3.as_deref().or(inp.2.as_deref()));
                match (&g.root, &inp.3) {
                    (None, Some(c)) => RootGuess { root: Some(c.clone()), source: RootSource::Remembered },
                    _ => g,
                }
            }
        };
        let Some(root) = guess.root else { return Detection(None, false, Engine::PdfLatex, Vec::new()) };
        index_project(&root, &mut index);
        let root_text = inp.1.iter().find(|(p, _)| *p == root).map(|(_, t)| t.clone())
            .or_else(|| read_text(&root, MAX_INDEXED_BYTES).map(|(t, _)| t));
        let engine = detect_engine(root_text.as_deref().unwrap_or(""), root.parent().unwrap_or(Path::new("/")));
        Detection(Some(root.clone()), root_text.is_some(), engine, mirror_dirs(&index, &root))
    }
}

fn index_nearby(file: &Path, index: &mut ProjectIndex) {
    body! {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let Some(dir) = file.parent() else { return };
        let mut budget = MAX_INDEXED_FILES;
        for dir in dir.ancestors().take(ROOT_SEARCH_LEVELS + 1) {
            if dir.parent().is_none() || home.as_deref().is_some_and(|h| h.starts_with(dir) && h != dir) { break; }
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            for entry in entries.flatten() {
                if budget == 0 { return; }
                let p = entry.path();
                if p.extension().is_some_and(|e| e == "tex") && !index.files.contains_key(&p) {
                    budget -= 1;
                    index.update_file(p.clone(), Arc::new(read_index(&p)));
                }
            }
            if home.as_deref() == Some(dir) { break; }
        }
    }
}

fn index_project(root: &Path, index: &mut ProjectIndex) {
    body! {
        let mut budget = MAX_INDEXED_FILES;
        while budget > 0 {
            let missing: Vec<_> = index.project_files(root).into_iter().filter(|p| !index.files.contains_key(p)).take(budget).collect();
            if missing.is_empty() { return; }
            for p in missing { budget -= 1; index.update_file(p.clone(), Arc::new(read_index(&p))); }
        }
    }
}

fn read_text(path: &Path, cap: u64) -> Option<(String, bool)> {
    body! {
        let file = crate::fsutil::open_nonblocking(path).ok()?;
        if !file.metadata().is_ok_and(|m| m.is_file()) { return None; }
        let mut bytes = Vec::new();
        file.take(cap.saturating_add(1)).read_to_end(&mut bytes).ok()?;
        let complete = bytes.len() as u64 <= cap;
        bytes.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
        Some((String::from_utf8_lossy(&bytes).into_owned(), complete))
    }
}

fn mirror_dirs(index: &ProjectIndex, root: &Path) -> Vec<PathBuf> {
    body! {
        let mut dirs = Vec::new();
        for file in index.project_files(root) {
            let Some(fi) = index.files.get(&file) else { continue };
            for inc in fi.includes.iter().filter(|i| i.kind == IncludeKind::Include) {
                if let Some(d) = include_dir(inc.target.trim()) && !dirs.contains(&d) { dirs.push(d); }
            }
        }
        dirs
    }
}

fn include_dir(target: &str) -> Option<PathBuf> {
    body! {
        let mut dir = PathBuf::new();
        for c in Path::new(target).parent()?.components() {
            match c { Component::CurDir => {} Component::Normal(n) => dir.push(n), _ => return None }
        }
        (!dir.as_os_str().is_empty()).then_some(dir)
    }
}

fn build_indicator() -> Indicator {
    body! {
        let lbl = |cls: &[&str]| { let l = gtk::Label::new(None); cls.iter().for_each(|c| l.add_css_class(c)); l };
        let (sp, st, ic, er) = (adw::Spinner::new(), with!(lbl(&["caption", "dim-label"]); set_visible(false)), gtk::Image::new(), lbl(&["error", "numeric"]));
        let (wi, wa) = (with!(gtk::Image::from_icon_name("dialog-warning-symbolic"); add_css_class("warning")), lbl(&["warning", "numeric"]));
        let c = with!(gtk::Box::new(gtk::Orientation::Horizontal, 4); append(&sp), append(&st), append(&ic), append(&er), append(&wi), append(&wa));
        let btn = with!(gtk::Button::new(); set_child(Some(&c)), set_visible(false), add_css_class("flat"), add_css_class("lemma-build-indicator"));
        btn.update_property(&[gtk::accessible::Property::Label("Build Status")]);
        Indicator(btn, sp, st, ic, er, wi, wa)
    }
}

pub fn install(state: &Rc<WindowState>) -> BuildController {
    body! {
        install_css_once("build", CSS);
        install_css_once("problems", diagnostics_panel::CSS);
        let ind = build_indicator();
        state.header.build_indicator.set_child(Some(&ind.0));
        let inner = Rc::new(Inner {
            state: Rc::downgrade(state), auto_build: Cell::new(state.config.build.on_save),
            diagnostics: DiagnosticsPanel::new(state), ind, st: RefCell::default(),
        });
        inner.ind.0.connect_clicked(weak_cb!(state, |s, _b| diagnostics_panel::reveal(&s)));
        add_action(&state.window, "stop-build", weak_cb!(&inner, |i| i.stop()));
        add_action(&state.window, "clean-build", weak_cb!(&inner, |i| { i.stop(); i.st.borrow_mut().clean_next = true; i.request(Reason::Manual); }));
        add_action(&state.window, "show-problems", weak_cb!(state, |s| diagnostics_panel::reveal(&s)));
        let toggle_auto = gio::SimpleAction::new_stateful("toggle-auto-build", None, &state.config.build.on_save.into());
        toggle_auto.connect_activate(weak_cb!(&inner, |i, _a, _p| {
            let next = !i.auto_build.get();
            i.set_auto_build(next);
            if let Some(s) = i.state.upgrade() { s.toast(if next { "Build on save resumed" } else { "Build on save paused" }); }
        }));
        state.window.add_action(&toggle_auto);
        for (act, label) in [("win.toggle-auto-build", "Build on Save"), ("win.show-problems", "Show Problems")] {
            crate::app::describe_action(act, label, crate::app::ShortcutGroup::BuildPdf, None);
        }
        crate::app::set_default_accels(state, ACCELS);
        state.connect_root_changed(weak_cb!(&inner, |i, state| {
            let root = state.workspace.root().path().to_path_buf();
            let reset = {
                let mut st = i.st.borrow_mut();
                st.tab_detections.1.clear();
                if st.remembered_root.as_ref().is_some_and(|r| !r.starts_with(&root)) { st.remembered_root = None; }
                let idle = st.running.is_none() && !st.preparing;
                if idle { st.last = (None, None); }
                idle
            };
            if reset { i.ind.0.set_visible(false); state.status.build.set_text("Not built"); }
            i.update_idle_build_tooltip(state);
            let stale = state.pdf.get().and_then(|p| p.requested_pdf()).is_some_and(|p| !p.starts_with(&root));
            if stale && state.active_editor().is_some() { i.spawn_existing_pdf(false, "no earlier PDF in new project root"); }
        }));
        state.tab_view.connect_selected_page_notify(weak_cb!(&inner, |i, _p| {
            let Some(s) = i.state.upgrade() else { return };
            i.update_idle_build_tooltip(&s);
            let has_pdf = {
                let root = s.workspace.root();
                s.pdf.get().is_none_or(|p| p.requested_pdf().is_some_and(|pdf| pdf.starts_with(root.path())))
            };
            if !has_pdf { i.spawn_existing_pdf(true, "no earlier PDF to show"); }
        }));
        state.window.connect_destroy(weak_cb!(&inner, |i, _w| i.stop()));
        BuildController { inner }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_build::LogReport;

    fn outcome(status: BuildStatus, ms: u64) -> BuildOutcome {
        BuildOutcome {
            status,
            exit_code: None,
            elapsed: Duration::from_millis(ms),
            report: LogReport::default(),
            pdf: None,
            pdf_stamp: None,
            synctex: None,
        }
    }

    #[test]
    fn status_missing_compiler_and_pdf_texts() {
        body! {
            for (st, ms, e, w, exp) in [
                (BuildStatus::Success, 1234, 0, 0, "Built in 1.2 s"),
                (BuildStatus::Success, 800, 0, 2, "Built in 0.8 s · 2 warnings"),
                (BuildStatus::Errors, 800, 2, 1, "Build failed: 2 errors · 1 warning"),
                (BuildStatus::Errors, 800, 0, 0, "Build failed"),
                (BuildStatus::Cancelled, 800, 0, 0, "Build stopped"),
                (BuildStatus::SpawnFailed("permission denied".into()), 0, 0, 0, "Build could not start"),
            ] { assert_eq!(status_text(&outcome(st, ms), e, w), exp); }
            let nf = io::ErrorKind::NotFound;
            for (rs, msg, exp) in [
                (false, LATEXMK_MISSING, "Not built: latexmk not found"),
                (true, RSTEX_MISSING, "Not built: rstex not found"),
            ] {
                let m = spawn_failed(rs, &io::Error::new(nf, "missing"));
                assert_eq!(m.status, BuildStatus::SpawnFailed(msg.into()));
                assert_eq!((compiler_missing_message(&m), status_text(&m, 0, 0).as_str()), (Some(msg), exp));
            }
            for k in ["TeX Live", "MacTeX", "MiKTeX", "Perl", "[build] latexmk"] { assert!(LATEXMK_MISSING.contains(k)); }
            let den = spawn_failed(false, &io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
            assert_eq!((compiler_missing_message(&den), den.status), (None, BuildStatus::SpawnFailed("denied".into())));
            let today = earlier_pdf_text(Some(SystemTime::now()));
            let shape: String = today.strip_prefix("PDF from ").unwrap_or("")
                .chars().map(|c| if c.is_ascii_digit() { '9' } else { c }).collect();
            assert_eq!(shape, "99:99");
            let old = earlier_pdf_text(Some(SystemTime::UNIX_EPOCH + Duration::from_secs(86_400 * 400)));
            assert!(old.starts_with("PDF from ") && old.ends_with("1971"));
            assert_eq!(earlier_pdf_text(None), "PDF from an earlier build");
        }
    }

    #[test]
    fn detection_include_dirs_chosen_root_and_bounded_reads() {
        body! {
            for (inp, exp) in [
                ("chapters/intro", Some("chapters")), ("./chapters/intro", Some("chapters")),
                ("./parts/./one/x", Some("parts/one")), ("intro", None), ("./intro", None),
                ("../shared/x", None), ("/abs/x", None),
            ] { assert_eq!(include_dir(inp), exp.map(PathBuf::from)); }
            let dir = crate::fsutil::private_temp_dir("lemma-det-").unwrap();
            for sub in ["chapters", "a/notes", "b"] { std::fs::create_dir_all(dir.join(sub)).unwrap(); }
            let dir = lemma_core::canonicalize(&dir).unwrap();
            let main = dir.join("main.tex");
            std::fs::write(&main, "\\documentclass{book}\n\\usepackage{fontspec}\n\\begin{document}\n\\include{chapters/one}\n\\input{sec}\n\\end{document}\n").unwrap();
            std::fs::write(dir.join("sec.tex"), "\\include{appendix/two}\n").unwrap();
            let ch = dir.join("chapters/one.tex");
            std::fs::write(&ch, "Some text.\n").unwrap();
            let det = detect(DetectInput(ch.clone(), vec![(ch, "Some text.\n".into())], None, None, None));
            assert_eq!((det.0.as_deref(), det.1, det.2), (Some(main.as_path()), true, Engine::LuaLatex));
            assert_eq!(det.3, [PathBuf::from("chapters"), PathBuf::from("appendix")]);
            let lone = dir.join("chapters/lone.tex");
            assert_eq!(detect(DetectInput(lone.clone(), vec![], None, None, None)).0, None);
            assert_eq!(detect(DetectInput(lone, vec![], None, None, Some(main.clone()))).0, Some(main.clone()));
            assert_eq!(existing_pdf(&main, ".build"), None);
            std::fs::write(dir.join("main.pdf"), "%PDF").unwrap();
            assert_eq!(existing_pdf(&main, ".build"), Some(dir.join("main.pdf")));
            std::fs::create_dir_all(dir.join(".build")).unwrap();
            std::fs::write(dir.join(".build/main.pdf"), "%PDF").unwrap();
            assert_eq!(existing_pdf(&main, ".build"), Some(dir.join(".build/main.pdf")));
            let (thesis, notes) = (dir.join("b/thesis.tex"), dir.join("a/notes/x.tex"));
            std::fs::write(&thesis, "\\documentclass{book}\n\\begin{document}\n\\end{document}\n").unwrap();
            std::fs::write(&notes, "Notes.\n").unwrap();
            assert_eq!(detect(DetectInput(notes.clone(), vec![], Some(thesis.clone()), None, None)).0, None);
            let d2 = detect(DetectInput(notes, vec![], None, Some(thesis.clone()), None));
            assert_eq!((d2.0.as_deref(), d2.1), (Some(thesis.as_path()), true));
            let (latin1, big) = (dir.join("latin1.tex"), dir.join("big.tex"));
            std::fs::write(&latin1, b"\\input{caf\xe9}\n").unwrap();
            let (t, ok) = read_text(&latin1, 1024).unwrap();
            assert!(ok && t.starts_with("\\input{caf") && index_file(&t).includes.len() == 1);
            std::fs::write(&big, vec![b'x'; 100]).unwrap();
            assert_eq!(read_text(&big, 100).map(|(t, c)| (t.len(), c)), Some((100, true)));
            assert_eq!(read_text(&big, 99).map(|(t, c)| (t.len(), c)), Some((99, false)));
            #[cfg(unix)]
            {
                let (fifo, zero) = (dir.join("fifo.tex"), dir.join("zero.tex"));
                assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
                std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
                assert_eq!((read_text(&fifo, 1024), read_text(&zero, 1024)), (None, None));
                assert_eq!(read_index(&zero), FileIndex::default());
            }
            assert_eq!(read_text(&dir, 1024), None);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
