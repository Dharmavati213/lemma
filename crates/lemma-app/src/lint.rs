//! chktex integration in the Problems page (`lemma_build::chktex`).

use crate::diagnostics_panel::{
    DiagnosticsPanel, EditJournal, Finding, FindingAction, FindingStyle, Problem,
};
use crate::editor::{Editor, hover};
use crate::ui::{Debouncer, SignalGroup};
use crate::{weak_cb, window::WindowState, workspace::normalize};
use gtk::prelude::*;
use lemma_build::chktex::{self, LintWarning, RunError};
use lemma_config::{ConfigValue, LintCfg};
use lemma_core::{DiagSource, Origin};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const DEBOUNCE: Duration = Duration::from_millis(400);
pub const HOVER_PRIORITY: i32 = 300;
pub const MAX_WARNINGS_PER_FILE: usize = 200;
pub const STYLE: FindingStyle = FindingStyle {
    tag: "lemma-lint",
    color: (0.21, 0.52, 0.89, 0.85),
};
const DARK: (f32, f32, f32, f32) = (0.38, 0.63, 0.92, 0.92);

macro_rules! structs {
    ($($(#[$m:meta])* struct $n:ident { $($f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* struct $n { $($f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($vis:vis fn $n:ident($($a:tt)*) $(-> $r:ty)? { $($b:tt)* })*) => {
        $($vis fn $n($($a)*) $(-> $r)? { $($b)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

structs! {
    #[derive(Default)]
    struct Inner { program: PathBuf, available: bool, debounce: Duration, timers: HashMap<PathBuf, Debouncer>, queue: Vec<PathBuf>, running: bool, config: LintCfg, saved_hook: Option<crate::hooks::HookId>, signals: SignalGroup, runs: u64 }
    struct Lint { state: Weak<WindowState>, inner: RefCell<Inner> }
}

impl Inner {
    fn clear_work(&mut self) {
        self.timers.drain().for_each(|(_, d)| d.cancel());
        self.queue.clear();
    }
}

thread_local! {
    static LINTS: RefCell<Vec<Rc<Lint>>> = const { RefCell::new(Vec::new()) };
}

one_liners! {
    fn lint_of(st: &WindowState) -> Option<Rc<Lint>> { LINTS.with_borrow(|ls| ls.iter().find(|l| std::ptr::eq(l.state.as_ptr(), st)).cloned()) }
    fn style_for(dark: bool) -> FindingStyle { FindingStyle { tag: STYLE.tag, color: if dark { DARK } else { STYLE.color } } }
    fn diag(st: &WindowState) -> Option<&DiagnosticsPanel> { st.build.get().map(|b| b.diagnostics()) }
    fn is_open(st: &WindowState, p: &Path) -> bool { st.editors().iter().any(|e| normalize(e.document().path()) == p) }
    fn is_lintable(p: &Path) -> bool { p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("tex") || e.eq_ignore_ascii_case("ltx")) }
    pub fn request(state: &Rc<WindowState>, path: &Path) { if let Some(l) = lint_of(state) { l.enqueue(normalize(path)); } }
    pub fn is_idle(state: &WindowState) -> bool { lint_of(state).is_none_or(|l| { let g = l.inner.borrow(); !g.running && g.queue.is_empty() && !g.timers.values().any(Debouncer::is_pending) }) }
    pub fn runs(state: &WindowState) -> u64 { lint_of(state).map_or(0, |l| l.inner.borrow().runs) }
    pub fn is_available(state: &WindowState) -> bool { lint_of(state).is_some_and(|l| l.inner.borrow().available) }
    pub fn set_program(state: &WindowState, program: &Path) { if let Some(l) = lint_of(state) { let mut g = l.inner.borrow_mut(); (g.program, g.available) = (program.into(), true); } }
    pub fn set_debounce(state: &WindowState, delay: Duration) { if let Some(l) = lint_of(state) { l.inner.borrow_mut().debounce = delay; } }
}

pub fn install(state: &Rc<WindowState>) {
    body! {
        let lint = Rc::new(Lint {
            state: Rc::downgrade(state),
            inner: RefCell::new(Inner {
                program: "chktex".into(), available: true, debounce: DEBOUNCE,
                config: state.config.lint.clone(), ..Inner::default()
            }),
        });
        LINTS.with_borrow_mut(|ls| { ls.retain(|l| l.state.strong_count() > 0); ls.push(lint.clone()); });
        let mgr = adw::StyleManager::default();
        if let Some(p) = diag(state) {
            p.set_finding_style(DiagSource::Lint, style_for(mgr.is_dark()));
            p.set_finding_actions(DiagSource::Lint, actions);
        }
        let id = mgr.connect_dark_notify(weak_cb!(state, |st, m| {
            let style = style_for(m.is_dark());
            if let Some(p) = diag(&st) { p.set_finding_style(DiagSource::Lint, style); }
            let (r, g, b, a) = style.color;
            let rgba = gtk::gdk::RGBA::new(r, g, b, a);
            for ed in st.editors() {
                if let Some(t) = ed.buffer().tag_table().lookup(STYLE.tag) { t.set_underline_rgba(Some(&rgba)); }
            }
        }));
        let hook = crate::saver::connect_saved(weak_cb!(&lint, |l, p, _| l.schedule(p)));
        { let mut g = lint.inner.borrow_mut(); g.saved_hook = Some(hook); g.signals.push(&mgr, id); }
        state.connect_config_changed(|st, f| {
            if f == crate::settings::ConfigFile::Config && let Some(l) = lint_of(st) { l.config_changed(st); }
        });
        state.window.connect_destroy(weak_cb!(&lint, |l, _| l.close()));
    }
}

pub fn attach_editor(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    body! {
        let Some(l) = lint_of(state) else { return };
        l.schedule(editor.document().path());
        let (ws, we) = (Rc::downgrade(state), Rc::downgrade(editor));
        glib::idle_add_local_once(move || {
            let Some(ed) = we.upgrade() else { return };
            hover::register(ed.view(), HOVER_PRIORITY, move |ctx| {
                let (st, ed) = (ws.upgrade()?, we.upgrade()?);
                let (f, rng) = diag(&st)?.finding_at(&ed, ctx.offset)?;
                (f.problem.source == DiagSource::Lint).then(|| {
                    ctx.set_range(rng);
                    let msg = glib::markup_escape_text(&f.problem.message);
                    hover::HoverContent::Markup(match f.code {
                        Some(c) => format!("{msg}\n<span size=\"small\" alpha=\"65%\">chktex warning {c}</span>"),
                        None => msg.into(),
                    })
                })
            });
        });
    }
}

pub fn detach_editor(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    body! {
        let Some(l) = lint_of(state) else { return };
        let path = normalize(editor.document().path());
        if state.editors().iter().any(|e| !Rc::ptr_eq(e, editor) && normalize(e.document().path()) == path) { return; }
        {
            let mut g = l.inner.borrow_mut();
            if let Some(d) = g.timers.remove(&path) { d.cancel(); }
            g.queue.retain(|p| *p != path);
        }
        if let Some(p) = diag(state) { p.set_findings(DiagSource::Lint, &path, vec![], None); }
    }
}

fn actions(f: &Finding) -> Vec<FindingAction> {
    body! {
        let Some(code) = f.code else { return vec![] };
        let mk = |label: &str, tip: String, run| FindingAction { label: label.into(), tooltip: Some(tip), run };
        let mut out = vec![];
        if f.columns.is_some() {
            out.push(mk("Disable on This Line", format!("Adds “% chktex {code}” at the end of the line"), Rc::new(disable_on_line)));
        }
        out.push(mk(
            "Disable Everywhere",
            format!("Never shows chktex warning {code} (adds it to [lint] disabled in config.toml)"),
            Rc::new(move |st, _| if let Err(e) = disable_everywhere(st, code) { st.toast(&e); }),
        ));
        out
    }
}

pub fn disable_on_line(state: &Rc<WindowState>, finding: &Finding) {
    body! {
        let (Some(code), Some(line)) = (finding.code, finding.problem.line) else { return };
        let (st, path) = (state.clone(), finding.problem.path.clone());
        glib::spawn_future_local(async move {
            let doc = match st.workspace.get_or_load(&path).await { Ok(d) => d, Err(e) => return st.toast(&e) };
            let Some(text) = line.checked_sub(1).and_then(|l| doc.line_text(l)) else { return };
            let Some(edit) = chktex::suppress_on_line(&text, doc.line_index().line_start(line - 1), code) else { return };
            let clean = !doc.is_dirty();
            if let Err(e) = doc.apply_edits(&[edit], Origin::User) { return st.toast(&format!("Could not silence the warning: {e}")); }
            if !clean { request(&st, &path); } else if let Err(e) = doc.save().await { st.toast(&format!("Could not save {}: {e}", doc.display_name())); }
        });
    }
}

pub fn disable_everywhere(state: &Rc<WindowState>, code: u32) -> Result<(), String> {
    body! {
        let mut dis: Vec<i64> = state.config.lint.disabled.iter().map(|&n| n.into()).collect();
        let c = i64::from(code);
        if !dis.contains(&c) { dis.push(c); }
        dis.sort_unstable();
        state.edit_config_file(|t| lemma_config::set_value(t, "lint", "disabled", ConfigValue::Ints(&dis)))
    }
}

impl Lint {
    fn enabled(&self, st: &WindowState) -> bool {
        self.inner.borrow().available && st.config.lint.chktex
    }

    fn schedule(self: &Rc<Self>, path: &Path) {
        body! {
            let Some(st) = self.state.upgrade() else { return };
            let path = normalize(path);
            if !self.enabled(&st) || !is_lintable(&path) || !is_open(&st, &path) { return; }
            let (deb, delay) = {
                let mut g = self.inner.borrow_mut();
                (g.timers.entry(path.clone()).or_default().clone(), g.debounce)
            };
            let weak = Rc::downgrade(self);
            deb.trigger(delay, move || {
                if let Some(l) = weak.upgrade() {
                    l.inner.borrow_mut().timers.remove(&path);
                    l.enqueue(path.clone());
                }
            });
        }
    }

    fn enqueue(self: &Rc<Self>, path: PathBuf) {
        body! { { let mut g = self.inner.borrow_mut(); if !g.queue.contains(&path) { g.queue.push(path); } } self.run_next(); }
    }

    fn run_next(self: &Rc<Self>) {
        body! {
            let Some(st) = self.state.upgrade() else { return };
            let (path, prog) = {
                let mut g = self.inner.borrow_mut();
                if g.running || g.queue.is_empty() { return; }
                if !g.available || !st.config.lint.chktex { return g.queue.clear(); }
                (g.queue.remove(0), g.program.clone())
            };
            let Some(doc) = st.workspace.get(&path) else { return self.run_next(); };
            let (text, journal) = (doc.text(), EditJournal::start(std::slice::from_ref(&doc)));
            let root = st.workspace.root().path().to_path_buf();
            let (cwd, name) = match path.strip_prefix(&root) {
                Ok(rel) => (root, rel.to_string_lossy().into_owned()),
                Err(_) => (path.parent().map_or(root, Path::to_path_buf), doc.display_name()),
            };
            self.inner.borrow_mut().running = true;
            let lint = self.clone();
            glib::spawn_future_local(async move {
                let t = text.clone();
                let res = gio::spawn_blocking(move || chktex::run(&prog, &t, &cwd, &name))
                    .await
                    .unwrap_or_else(|_| Err(RunError::Failed("chktex panicked".into())));
                { let mut g = lint.inner.borrow_mut(); (g.running, g.runs) = (false, g.runs + 1); }
                lint.finished(&path, &text, res, journal);
                lint.run_next();
            });
        }
    }

    fn finished(
        &self,
        path: &Path,
        text: &str,
        res: Result<Vec<LintWarning>, RunError>,
        j: EditJournal,
    ) {
        body! {
            let Some(st) = self.state.upgrade() else { return };
            let Some(panel) = diag(&st) else { return };
            match res {
                Ok(ws) if self.enabled(&st) && is_open(&st, path) => {
                    panel.set_findings(DiagSource::Lint, path, findings(path, text, &ws, &st.config.lint), Some(j));
                }
                Ok(_) => {}
                Err(RunError::NotFound) => {
                    tracing::info!("chktex is not installed: lint is off");
                    { let mut g = self.inner.borrow_mut(); (g.available, g.queue) = (false, vec![]); }
                    panel.clear_findings(DiagSource::Lint);
                }
                Err(e) => tracing::warn!("lint of {}: {e}", path.display()),
            }
        }
    }

    fn config_changed(self: &Rc<Self>, st: &Rc<WindowState>) {
        body! {
            let on = {
                let mut g = self.inner.borrow_mut();
                if g.config == st.config.lint { return; }
                g.config = st.config.lint.clone();
                let on = g.available && st.config.lint.chktex;
                if !on { g.clear_work(); }
                on
            };
            let Some(panel) = diag(st) else { return };
            if !on { return panel.clear_findings(DiagSource::Lint); }
            let mut paths = panel.finding_files(DiagSource::Lint);
            for ed in st.editors() {
                let p = normalize(ed.document().path());
                if !paths.contains(&p) { paths.push(p); }
            }
            paths.into_iter().filter(|p| is_lintable(p)).for_each(|p| self.enqueue(p));
        }
    }

    fn close(&self) {
        body! {
            {
                let mut g = self.inner.borrow_mut();
                if let Some(h) = g.saved_hook.take() { crate::saver::disconnect_saved(h); }
                g.signals.clear();
                g.clear_work();
            }
            LINTS.with_borrow_mut(|ls| ls.retain(|l| !std::ptr::eq(Rc::as_ptr(l), self)));
        }
    }
}

pub fn findings(path: &Path, text: &str, warnings: &[LintWarning], cfg: &LintCfg) -> Vec<Finding> {
    body! {
        let lines: Vec<&str> = text.split('\n').collect();
        warnings.iter().filter(|w| chktex::is_shown(w.number, &cfg.disabled, &cfg.enabled)).take(MAX_WARNINGS_PER_FILE).map(|w| {
            let lt = lines.get(w.line.saturating_sub(1) as usize).copied().unwrap_or("");
            let columns = w.byte_range(lt).map(|r| {
                let s = if r.is_empty() && r.start > 0 { lt[..r.start].char_indices().last().map_or(r.start, |(i, _)| i) } else { r.start };
                s as u32..r.end as u32
            });
            let d = chktex::to_diagnostic(w, path);
            Finding {
                problem: Problem { path: d.path, line: d.line, severity: d.severity, message: d.message, context: d.context, source: d.source },
                columns,
                code: Some(w.number),
            }
        }).collect()
    }
}
