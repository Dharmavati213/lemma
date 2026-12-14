//! Document and selection word count via `texcount`.

use crate::ui::{Debouncer, icon_button, install_css_once};
use crate::{weak_cb, window::WindowState};
use adw::prelude::*;
use gtk::Orientation::{Horizontal as H, Vertical as V};
use lemma_build::BuildStatus;
use lemma_syntax::ProjectIndex;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

macro_rules! set { ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let __w = $w; $(__w.$m($($a),*);)* __w }}; }
macro_rules! compact { ($($it:tt)*) => { $($it)* }; }

const CSS: &str = ".lemma-wordcount { padding: 0 6px; min-height: 0; }\n\
.lemma-wordcount-popover { min-width: 280px; }\n\
.lemma-wordcount-popover row { padding: 2px 4px; min-height: 0; }\n";
pub const AUTO_MAX_BYTES: u64 = 1 << 20;
const STOP_WAIT: Duration = Duration::from_secs(2);
const TAB_DEBOUNCE: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionCount {
    pub kind: String,
    pub title: String,
    pub words: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WordCount {
    pub total: u64,
    pub text: u64,
    pub headers: u64,
    pub captions: u64,
    pub inline_formulas: u64,
    pub displayed_formulas: u64,
    pub sections: Vec<SectionCount>,
    pub errors: bool,
}

#[derive(Debug)]
pub enum CountError {
    NotFound,
    Cancelled,
    TooLarge,
    Failed(String),
}

impl std::fmt::Display for CountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("texcount is not installed"),
            Self::Cancelled => f.write_str("the count was stopped"),
            Self::TooLarge => f.write_str("the project is large; click to count"),
            Self::Failed(e) => write!(f, "texcount failed: {e}"),
        }
    }
}

compact! {
    pub fn words_label(n: u64) -> String { format!("{} {}", format_count(n), if n == 1 { "word" } else { "words" }) }
    pub fn parse_single(output: &str) -> Option<u64> { output.split_whitespace().next()?.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok() }
    pub fn count_now(state: &WindowState, root: &Path) { if let Some(c) = counter_of(state) { c.count(root.to_path_buf(), false); } }
    pub fn last_count(state: &WindowState) -> Option<(PathBuf, WordCount)> { counter_of(state).and_then(|c| c.st.borrow().last.clone()) }
    pub fn status_text(state: &WindowState) -> Option<String> { let c = counter_of(state)?; state.status.word_count.is_visible().then(|| c.label.text().to_string()) }
    pub fn selection_count(state: &WindowState) -> Option<Result<u64, String>> { counter_of(state).and_then(|c| c.st.borrow().selection.as_ref().map(|(_, r)| r.clone())) }
    pub fn popover(state: &WindowState) -> Option<gtk::Popover> { counter_of(state).map(|c| c.ensure_popover().0) }
    pub fn is_idle(state: &WindowState) -> bool { counter_of(state).is_none_or(|c| { let s = c.st.borrow(); s.running.is_none() && !s.sel_running }) }
    pub fn runs(state: &WindowState) -> u64 { counter_of(state).map_or(0, |c| c.st.borrow().runs) }
    pub fn set_program(state: &WindowState, program: &Path) { if let Some(c) = counter_of(state) { let mut s = c.st.borrow_mut(); (s.program, s.unavailable) = (Some(program.to_path_buf()), false); } }
    fn counter_of(state: &WindowState) -> Option<Rc<Counter>> { COUNTERS.with_borrow(|cs| cs.iter().find(|c| c.win.upgrade().is_some_and(|s| std::ptr::eq(Rc::as_ptr(&s), state))).cloned()) }
    fn selected_text(state: &WindowState) -> Option<String> { let ed = state.active_editor()?; let b = ed.buffer(); let (x, y) = b.selection_bounds()?; let t = b.text(&x, &y, false).to_string(); (!t.trim().is_empty()).then_some(t) }
    fn lbl(text: &str, cls: &[&str], wrap: i32) -> gtk::Label { let l = set! { gtk::Label::new(Some(text)); set_xalign(0.0) }; if !cls.is_empty() { l.set_css_classes(cls); }
        if wrap > 0 { set! { &l; set_wrap(true), set_max_width_chars(wrap) }; } l }
    fn pad(w: &impl WidgetExt, v: i32, h: i32) { set! { w; set_margin_top(v), set_margin_bottom(v), set_margin_start(h), set_margin_end(h) }; }
}

pub fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('\u{202F}');
        }
        out.push(c);
    }
    out
}

pub fn parse(output: &str) -> Option<WordCount> {
    compact! {
        let (mut c, mut total, mut in_sub) = (WordCount::default(), None, false);
        for line in output.lines() {
            if let Some((k, v)) = line.split_once(':') && let Ok(n) = v.trim().parse::<u64>() {
                match k {
                    "Sum count" => total = Some(n),
                    "Words in text" => c.text = n,
                    "Words in headers" => c.headers = n,
                    "Words outside text (captions, etc.)" => c.captions = n,
                    "Number of math inlines" => c.inline_formulas = n,
                    "Number of math displayed" => c.displayed_formulas = n,
                    _ => {}
                }
            } else if line.starts_with("Subcounts:") {
                in_sub = true;
            } else if line.contains("(errors:") || line.starts_with("!!!") {
                c.errors = true;
            } else if in_sub && let Some(s) = parse_subcount(line) {
                c.sections.push(s);
            }
        }
        c.total = total?;
        Some(c)
    }
}

fn parse_subcount(line: &str) -> Option<SectionCount> {
    compact! {
        let (sums, rest) = line.trim().split_once(' ')?;
        let sum: u64 = sums.split('+').map(|x| x.parse::<u64>().ok()).sum::<Option<_>>()?;
        let (cnt, raw) = rest.trim_start().strip_prefix('(')?.split_once(')')?;
        let n: Vec<u64> = cnt.split('/').map(|x| x.parse().ok()).collect::<Option<_>>()?;
        let words = sum + n.get(2).copied().unwrap_or(0) + n.get(3).copied().unwrap_or(0);
        let raw = raw.trim();
        let clean = |t: &str| {
            let mut d = 0i32;
            for (i, ch) in t.char_indices() {
                match ch { '{' => d += 1, '}' if d == 0 => return t[..i].trim().to_owned(), '}' => d -= 1, _ => {} }
            }
            t.trim().to_owned()
        };
        let (kind, title) = match raw.split_once(": ") {
            _ if raw == "_top_" => (String::new(), String::new()),
            Some((k, t)) => (k.to_owned(), clean(t)),
            None => (String::new(), clean(raw)),
        };
        Some(SectionCount { kind, title, words })
    }
}

#[derive(Debug, Default)]
pub struct Stop {
    stopped: AtomicBool,
    active: Mutex<usize>,
    done: Condvar,
}

struct Guard<'a>(&'a Stop);
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let mut a = crate::fsutil::lock(&self.0.active);
        *a = a.saturating_sub(1);
        if *a == 0 {
            self.0.done.notify_all();
        }
    }
}

impl Stop {
    pub fn stop(&self) {
        let _g = crate::fsutil::lock(&self.active);
        self.stopped.store(true, Ordering::SeqCst);
    }
    fn wait(&self, timeout: Duration) {
        compact! {
            let end = Instant::now() + timeout;
            let mut a = crate::fsutil::lock(&self.active);
            while *a > 0 {
                let rem = end.saturating_duration_since(Instant::now());
                if rem.is_zero() { break; }
                a = self.done.wait_timeout(a, rem).unwrap_or_else(PoisonError::into_inner).0;
            }
        }
    }
}

fn run_tc(
    prog: &Path,
    args: &[&std::ffi::OsStr],
    dir: Option<&Path>,
    stdin: Option<&[u8]>,
    stop: &Stop,
) -> Result<lemma_core::process::RunOutput, CountError> {
    compact! {
        let _g = {
            let mut a = crate::fsutil::lock(&stop.active);
            if stop.stopped.load(Ordering::SeqCst) { return Err(CountError::Cancelled); }
            *a += 1;
            Guard(stop)
        };
        let mut cmd = lemma_core::process::command(prog);
        cmd.args(args);
        if let Some(d) = dir { cmd.current_dir(d); }
        let out = lemma_core::process::run_with_timeout(&mut cmd, stdin, Duration::MAX, Some(&stop.stopped))
            .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { CountError::NotFound } else { CountError::Failed(e.to_string()) })?;
        if out.cancelled { Err(CountError::Cancelled) } else { Ok(out) }
    }
}

pub fn count_document(program: &Path, root: &Path, stop: &Stop) -> Result<WordCount, CountError> {
    compact! {
        let name = root.file_name().ok_or_else(|| CountError::Failed("no file name".into()))?;
        let mut file = std::ffi::OsString::from("./");
        file.push(name);
        let args = ["-merge".as_ref(), "-sum".as_ref(), "-sub=section".as_ref(), file.as_os_str()];
        let out = run_tc(program, &args, Some(root.parent().unwrap_or(Path::new("."))), None, stop)?;
        let st = out.status.ok_or_else(|| CountError::Failed("texcount did not exit".into()))?;
        parse(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| CountError::Failed(format!("unexpected output ({st})")))
    }
}

pub fn count_text(program: &Path, text: &str, stop: &Stop) -> Result<u64, CountError> {
    compact! {
        let args = ["-1".as_ref(), "-sum".as_ref(), "-utf8".as_ref(), "-".as_ref()];
        let out = run_tc(program, &args, None, Some(text.as_bytes()), stop)?;
        let s = String::from_utf8(out.stdout).map_err(|e| CountError::Failed(e.to_string()))?;
        parse_single(&s).ok_or_else(|| CountError::Failed(format!("unexpected output {s:?}")))
    }
}

pub fn project_size(root: &Path, limit: u64) -> u64 {
    compact! {
        let (mut idx, mut sizes) = (ProjectIndex::default(), HashMap::<PathBuf, u64>::new());
        loop {
            let (mut total, mut unread) = (0, Vec::new());
            for f in idx.project_files(root) {
                let sz = *sizes.entry(f.clone()).or_insert_with(|| std::fs::metadata(&f).ok().filter(|m| m.is_file()).map_or(0, |m| m.len()));
                total += sz;
                if total > limit { return total; }
                if !idx.files.contains_key(&f) { unread.push(f); }
            }
            if unread.is_empty() { return total; }
            for f in unread {
                let t = crate::fsutil::read_regular_prefix(&f, limit).unwrap_or_default();
                idx.update_file(f, Arc::new(lemma_syntax::index_file(&t)));
            }
        }
    }
}

type Cand = (PathBuf, u32, u8, String);

fn index_files(idx: &ProjectIndex, root: &Path) -> Vec<PathBuf> {
    let key = [
        Some(root.to_path_buf()),
        Some(crate::fsutil::clean_path(root)),
        lemma_core::canonicalize(root).ok(),
    ]
    .into_iter()
    .flatten()
    .find(|p| idx.files.contains_key(p));
    idx.project_files(key.as_deref().unwrap_or(root))
}

fn project_stats(
    idx: &ProjectIndex,
    root: &Path,
    sections: &[&SectionCount],
) -> (u64, Vec<Option<(PathBuf, u32)>>) {
    compact! {
        const KINDS: [&str; 7] = ["part", "chapter", "section", "subsection", "subsubsection", "paragraph", "subparagraph"];
        let norm = |s: &str| s.chars().filter(|&x| x != '{' && x != '}').collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
        let (mut theorems, mut cands): (u64, Vec<Cand>) = (0, Vec::new());
        for p in index_files(idx, root) {
            if let Some(f) = idx.files.get(&p) {
                for i in &f.outline {
                    if i.level == 7 { theorems += 1; } else if i.level <= 6 { cands.push((p.clone(), i.line, i.level, norm(&i.title))); }
                }
            }
        }
        let mut used = vec![false; cands.len()];
        let targets = sections.iter().map(|s| {
            if s.kind.is_empty() { return Some((root.to_path_buf(), 0)); }
            let lvl = KINDS.iter().position(|k| s.kind.eq_ignore_ascii_case(k)).map(|i| i as u8);
            let t = norm(&s.title);
            let find = |f: &dyn Fn(&Cand) -> bool| cands.iter().enumerate().position(|(i, c)| !used[i] && f(c));
            let i = lvl.and_then(|l| find(&|c| c.2 == l && c.3 == t)).or_else(|| find(&|c| c.3 == t)).or_else(|| find(&|c| c.3.eq_ignore_ascii_case(&t)))?;
            used[i] = true;
            Some((cands[i].0.clone(), cands[i].1))
        }).collect();
        (theorems, targets)
    }
}

fn format_subtitle(root: &Path, total: u64, pages: Option<u32>) -> String {
    compact! {
        let mut parts = Vec::with_capacity(3);
        if let Some(n) = root.file_name().map(|n| n.to_string_lossy()).filter(|n| !n.is_empty()) { parts.push(n.into_owned()); }
        if let Some(p) = pages.filter(|&n| n > 0) { parts.push(format!("{} {}", format_count(u64::from(p)), if p == 1 { "page" } else { "pages" })); }
        parts.push(if total == 0 { "0 min read".into() } else { format!("~{} min read", format_count(((total + 100) / 200).max(1))) });
        parts.join(" · ")
    }
}

#[derive(Default)]
struct State {
    program: Option<PathBuf>,
    unavailable: bool,
    ended: bool,
    sel_running: bool,
    runs: u64,
    popover: Option<(gtk::Popover, gtk::Box)>,
    last: Option<(PathBuf, WordCount)>,
    failed: Option<String>,
    running: Option<Arc<Stop>>,
    again: Option<(PathBuf, bool)>,
    asked: Vec<Arc<Stop>>,
    offer: Option<PathBuf>,
    selection: Option<(String, Result<u64, String>)>,
}

struct Counter {
    win: Weak<WindowState>,
    button: gtk::MenuButton,
    label: gtk::Label,
    st: RefCell<State>,
    tab_debounce: Debouncer,
}

thread_local! {
    static COUNTERS: RefCell<Vec<Rc<Counter>>> = const { RefCell::new(Vec::new()) };
}

pub fn install(state: &Rc<WindowState>) {
    compact! {
        install_css_once("wordcount", CSS);
        let label = lbl("", &["numeric"], 0);
        let button = set! { gtk::MenuButton::new(); set_child(Some(&label)), set_direction(gtk::ArrowType::Up), set_tooltip_text(Some("Word Count")), set_css_classes(&["flat", "lemma-wordcount"]) };
        state.status.word_count.set_child(Some(&button));
        let c = Rc::new(Counter { win: Rc::downgrade(state), button: button.clone(), label, st: RefCell::default(), tab_debounce: Debouncer::new() });
        COUNTERS.with_borrow_mut(|cs| { cs.retain(|x| x.win.strong_count() > 0); cs.push(c.clone()); });
        button.set_create_popup_func(weak_cb!(&c, |c, _b| { c.ensure_popover(); }));
        let quit = Cell::new(Some(state.app.connect_shutdown(weak_cb!(&c, |c, _a| c.end()))));
        let (weak, app) = (Rc::downgrade(&c), state.app.clone());
        state.window.connect_destroy(move |_| {
            if let Some(id) = quit.take() { app.disconnect(id); }
            if let Some(c) = weak.upgrade() { c.end(); COUNTERS.with_borrow_mut(|cs| cs.retain(|x| !Rc::ptr_eq(x, &c))); }
        });
        if let Some(build) = state.build.get() {
            build.connect_finished(weak_cb!(state, |s, out| {
                if out.status == BuildStatus::Success && let (Some(c), Some(r)) = (counter_of(&s), s.build.get().and_then(|b| b.root())) { c.count(r, true); }
            }));
        }
        state.tab_view.connect_selected_page_notify(weak_cb!(state, |s, _tv| {
            let Some(c) = counter_of(&s) else { return };
            let has = { let st = c.st.borrow(); st.last.is_some() || st.offer.is_some() };
            if !s.config.status.word_count || has { return; }
            let weak = Rc::downgrade(&s);
            c.tab_debounce.trigger(TAB_DEBOUNCE, move || {
                if let Some(s) = weak.upgrade() && let Some(c) = counter_of(&s) { c.count_shown_root(&s); }
            });
        }));
        state.connect_config_changed(|s, f| {
            if f == crate::settings::ConfigFile::Config && let Some(c) = counter_of(s) { c.refresh_visibility(s); }
        });
        c.refresh_visibility(state);
    }
}

pub fn show(state: &Rc<WindowState>) {
    compact! {
        let Some(c) = counter_of(state) else { return };
        if c.st.borrow().unavailable { state.toast("Counting words needs texcount, which is not installed"); return; }
        if c.button.is_visible() && c.button.is_mapped() { c.ensure_popover().0.popup(); return; }
        let (weak, sel) = (Rc::downgrade(state), selected_text(state));
        let root = c.st.borrow().last.as_ref().map(|(p, _)| p.clone())
            .or_else(|| state.build.get().and_then(|b| b.root()))
            .or_else(|| state.active_editor().map(|e| e.document().path().to_path_buf()));
        glib::spawn_future_local(async move {
            let msg = match (sel, root) {
                (Some(t), _) => c.run_asked(move |p, s| count_text(&p, &t, &s)).await.map(|n| format!("Selection: {}", words_label(n))),
                (None, Some(r)) => c.run_asked(move |p, s| count_document(&p, &r, &s)).await.map(|w| format!("Document: {}", words_label(w.total))),
                (None, None) => Err(CountError::Failed("there is no document".into())),
            };
            if let Some(s) = weak.upgrade() { s.toast(&msg.unwrap_or_else(|e| format!("Could not count words: {e}"))); }
        });
    }
}

impl Counter {
    fn ensure_popover(self: &Rc<Self>) -> (gtk::Popover, gtk::Box) {
        compact! {
            let existing = self.st.borrow().popover.clone();
            if let Some(p) = existing { return p; }
            let content = gtk::Box::new(V, 8);
            pad(&content, 10, 12);
            let popover = set! { gtk::Popover::new(); set_child(Some(&content)), add_css_class("lemma-wordcount-popover") };
            popover.connect_show(weak_cb!(self, |c, _p| {
                let offered = c.st.borrow().offer.clone();
                if let Some(r) = offered { c.count(r, false); }
                c.count_selection();
                c.fill_popover();
            }));
            self.st.borrow_mut().popover = Some((popover.clone(), content.clone()));
            self.button.set_popover(Some(&popover));
            (popover, content)
        }
    }

    async fn run_asked<T: Send + 'static>(
        &self,
        f: impl FnOnce(PathBuf, Arc<Stop>) -> Result<T, CountError> + Send + 'static,
    ) -> Result<T, CountError> {
        compact! {
            let (prog, stop) = {
                let mut s = self.st.borrow_mut();
                let stop = Arc::new(Stop::default());
                s.asked.push(stop.clone());
                (s.program.clone().unwrap_or_else(|| PathBuf::from("texcount")), stop)
            };
            let s2 = stop.clone();
            let res = gio::spawn_blocking(move || f(prog, s2)).await;
            self.st.borrow_mut().asked.retain(|s| !Arc::ptr_eq(s, &stop));
            res.map_err(|_| CountError::Failed("texcount panicked".into())).and_then(|r| r)
        }
    }

    fn end(&self) {
        self.tab_debounce.cancel();
        let stops: Vec<Arc<Stop>> = {
            let mut s = self.st.borrow_mut();
            (s.ended, s.again) = (true, None);
            s.running.iter().chain(&s.asked).cloned().collect()
        };
        stops.iter().for_each(|s| s.stop());
        stops.iter().for_each(|s| s.wait(STOP_WAIT));
    }

    fn refresh_visibility(&self, state: &WindowState) {
        let (shown, pop) = {
            let s = self.st.borrow();
            let shown = !s.unavailable
                && state.config.status.word_count
                && (s.last.is_some() || s.offer.is_some());
            (
                shown,
                (!shown)
                    .then(|| s.popover.as_ref().map(|(p, _)| p.clone()))
                    .flatten(),
            )
        };
        state.status.word_count.set_visible(shown);
        if let Some(p) = pop {
            p.popdown();
        }
    }

    fn count_shown_root(self: &Rc<Self>, state: &WindowState) {
        compact! {
            {
                let s = self.st.borrow();
                if !state.config.status.word_count || s.unavailable || s.last.is_some() || s.offer.is_some() || s.running.is_some() { return; }
            }
            let Some(ed) = state.active_editor() else { return };
            let doc = ed.document();
            if !doc.path().is_absolute() { return; }
            let mut cls = false;
            for i in 0..doc.line_index().line_count().min(2000) {
                let Some(line) = doc.line_text(i) else { break };
                let code = line.split('%').next().unwrap_or("");
                cls |= code.contains("\\documentclass");
                if cls && code.contains("\\begin{document}") { self.count(doc.path().to_path_buf(), true); return; }
            }
        }
    }

    fn count(self: &Rc<Self>, root: PathBuf, automatic: bool) {
        compact! {
            let (prog, stop) = {
                let mut s = self.st.borrow_mut();
                if s.unavailable || s.ended { return; }
                if let Some(cur) = &s.running { cur.stop(); s.again = Some((root, automatic)); return; }
                let stop = Arc::new(Stop::default());
                s.running = Some(stop.clone());
                (s.program.clone().unwrap_or_else(|| PathBuf::from("texcount")), stop)
            };
            let c = self.clone();
            glib::spawn_future_local(async move {
                let target = root.clone();
                let res = gio::spawn_blocking(move || {
                    if automatic && project_size(&target, AUTO_MAX_BYTES) > AUTO_MAX_BYTES { return Err(CountError::TooLarge); }
                    count_document(&prog, &target, &stop)
                }).await.unwrap_or_else(|_| Err(CountError::Failed("texcount panicked".into())));
                let next = {
                    let mut s = c.st.borrow_mut();
                    s.running = None;
                    s.runs += 1;
                    match res {
                        Ok(w) => {
                            let txt = words_label(w.total);
                            c.label.set_text(&txt);
                            c.button.set_tooltip_text(Some(&format!("{txt} — Show Breakdown")));
                            (s.offer, s.failed, s.last) = (None, None, Some((root, w)));
                        }
                        Err(CountError::TooLarge) => {
                            if s.last.as_ref().is_none_or(|(r, _)| *r != root) {
                                c.label.set_text("Count Words");
                                c.button.set_tooltip_text(Some("A large project: click to count its words"));
                                s.last = None;
                            }
                            s.offer = Some(root);
                        }
                        Err(CountError::NotFound) => s.unavailable = true,
                        Err(CountError::Cancelled) => {}
                        Err(e) => { tracing::warn!("word count of {}: {e}", root.display()); s.failed = Some(e.to_string()); }
                    }
                    s.again.take()
                };
                if let Some(win) = c.win.upgrade() { c.refresh_visibility(&win); }
                if let Some((r, a)) = next { c.count(r, a); }
                let vis = c.st.borrow().popover.as_ref().is_some_and(|(p, _)| p.is_visible());
                if vis { c.fill_popover(); }
            });
        }
    }

    fn count_selection(self: &Rc<Self>) {
        compact! {
            let Some(state) = self.win.upgrade() else { return };
            let Some(text) = selected_text(&state) else { self.st.borrow_mut().selection = None; return; };
            {
                let mut s = self.st.borrow_mut();
                if s.ended || s.sel_running || s.selection.as_ref().is_some_and(|(t, _)| *t == text) { return; }
                s.sel_running = true;
            }
            let c = self.clone();
            glib::spawn_future_local(async move {
                let input = text.clone();
                let res = c.run_asked(move |p, s| count_text(&p, &input, &s)).await.map_err(|e| e.to_string());
                let vis = { let mut s = c.st.borrow_mut(); (s.sel_running, s.selection) = (false, Some((text, res))); s.popover.as_ref().is_some_and(|(p, _)| p.is_visible()) };
                if vis { c.fill_popover(); }
            });
        }
    }

    fn fill_popover(self: &Rc<Self>) {
        compact! {
            let pop = self.st.borrow().popover.clone();
            let Some((popover, content)) = pop else { return };
            while let Some(child) = content.first_child() { content.remove(&child); }
            let (last, running, failed, sel_msg) = {
                let s = self.st.borrow();
                let sel = match &s.selection {
                    Some((_, Ok(n))) => Some(format!("Selection: {}", words_label(*n))),
                    Some((_, Err(e))) => Some(format!("Selection: {e}")),
                    None if s.sel_running => Some("Counting the selection…".into()),
                    None => None,
                };
                (s.last.clone(), s.running.is_some(), s.failed.clone(), sel)
            };
            let Some((root, count)) = last else {
                let msg = if running { "Counting words…".into() } else if let Some(e) = &failed { format!("Could not count the words: {e}") } else { "Not counted yet".into() };
                content.append(&lbl(&msg, &["dim-label"], 40));
                return;
            };
            let win = self.win.upgrade();
            let pages = win.as_ref().and_then(|w| w.pdf.get()).filter(|p| p.pdf().is_some()).map(|p| p.view().page_count()).filter(|&n| n > 0);
            let col = set! { gtk::Box::new(V, 2); set_hexpand(true), append(&lbl(&words_label(count.total), &["title-2", "numeric"], 0)), append(&lbl(&format_subtitle(&root, count.total, pages), &["caption", "dim-label"], 36)) };
            let recount = set! { icon_button("view-refresh-symbolic", "Recount Words", &["flat"]); set_valign(gtk::Align::Start), set_sensitive(!running) };
            let r_root = root.clone();
            recount.connect_clicked(weak_cb!(self, |c, b| { b.set_sensitive(false); c.count(r_root.clone(), false); }));
            content.append(&set! { gtk::Box::new(H, 8); append(&col), append(&recount) });
            if count.errors { content.append(&lbl("texcount could not read every included file", &["caption", "warning"], 0)); }
            let secs: Vec<&SectionCount> = count.sections.iter().filter(|x| x.words > 0 || !x.title.is_empty()).collect();
            let (theorems, targets) = win.as_ref().map_or_else(|| (0, vec![None; secs.len()]), |w| project_stats(&w.workspace.index.borrow(), &root, &secs));
            let grid = set! { gtk::Grid::new(); set_row_spacing(8), set_column_spacing(16), set_column_homogeneous(true) };
            pad(&grid, 8, 10);
            let tip = format!("{} text · {} headings · {} captions", format_count(count.text), format_count(count.headers), format_count(count.captions));
            for (i, (k, v, t)) in [("Prose", count.text + count.headers + count.captions, Some(tip.as_str())), ("Inline Math", count.inline_formulas, None), ("Displayed Eqs", count.displayed_formulas, None), ("Theorems / Results", theorems, None)].into_iter().enumerate() {
                let cell = set! { gtk::Box::new(V, 1); set_tooltip_text(t), append(&lbl(k, &["caption", "dim-label"], 0)), append(&lbl(&format_count(v), &["heading", "numeric"], 0)) };
                grid.attach(&cell, (i % 2) as i32, (i / 2) as i32, 1, 1);
            }
            content.append(&set! { gtk::Box::new(V, 0); add_css_class("card"), append(&grid) });
            if !secs.is_empty() {
                let list = set! { gtk::ListBox::new(); set_selection_mode(gtk::SelectionMode::None), set_activate_on_single_click(true), add_css_class("boxed-list") };
                for (sec, tgt) in secs.iter().zip(&targets) {
                    let title = if sec.kind.is_empty() { "Before the first heading" } else { &sec.title };
                    let tip = match (sec.kind.is_empty(), tgt) {
                        (true, Some(_)) => "Jump to start of document".into(),
                        (true, None) => title.into(),
                        (false, Some((_, l))) => format!("{}: {} (line {})", sec.kind, sec.title, l + 1),
                        (false, None) => format!("{}: {}", sec.kind, sec.title),
                    };
                    let cls: &[&str] = match sec.kind.as_str() { "Part" | "Chapter" => &["heading"], "" => &["dim-label"], _ => &[] };
                    let name = set! { lbl(title, cls, 0); set_hexpand(true), set_ellipsize(pango::EllipsizeMode::End), set_max_width_chars(36), set_tooltip_text(Some(&tip)) };
                    let row = set! { gtk::Box::new(H, 12); append(&name), append(&lbl(&format_count(sec.words), &["numeric", "dim-label"], 0)) };
                    pad(&row, 4, 8);
                    list.append(&set! { gtk::ListBoxRow::new(); set_activatable(tgt.is_some()), set_selectable(false), set_child(Some(&row)) });
                }
                let weak = self.win.clone();
                list.connect_row_activated(move |_, row| {
                    let Ok(i) = usize::try_from(row.index()) else { return };
                    let (Some(Some((path, line))), Some(w)) = (targets.get(i).cloned(), weak.upgrade()) else { return };
                    popover.popdown();
                    let tgt = crate::editor::goto::GotoTarget::Line { path, line, find: None };
                    glib::spawn_future_local(async move { if let Err(e) = crate::editor::goto::navigate(&w, tgt).await { w.toast(&e); } });
                });
                content.append(&set! { gtk::ScrolledWindow::new(); set_hscrollbar_policy(gtk::PolicyType::Never), set_propagate_natural_height(true), set_max_content_height(360), set_child(Some(&list)) });
            }
            if let Some(t) = sel_msg { content.append(&lbl(&t, &["numeric"], 0)); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sec(k: &str, t: &str, w: u64) -> SectionCount {
        SectionCount {
            kind: k.into(),
            title: t.into(),
            words: w,
        }
    }

    #[test]
    fn counts_subtitles_and_parse() {
        compact! {
            assert_eq!((format_count(7), format_count(1234), format_count(1_234_567)), ("7".into(), "1\u{202F}234".into(), "1\u{202F}234\u{202F}567".into()));
            assert_eq!((words_label(1), words_label(1112)), ("1 word".into(), "1\u{202F}112 words".into()));
            let r = Path::new("/proj/main.tex");
            for (n, p, exp) in [(0, None, "main.tex · 0 min read"), (1200, None, "main.tex · ~6 min read"), (1200, Some(1), "main.tex · 1 page · ~6 min read"), (1200, Some(12), "main.tex · 12 pages · ~6 min read"), (1200, Some(0), "main.tex · ~6 min read")] {
                assert_eq!(format_subtitle(r, n, p), exp);
            }
            let out = "File: main.tex\nSum count: 1112\nWords in text: 1014\nWords in headers: 34\n\
                       Words outside text (captions, etc.): 0\nNumber of math inlines: 48\n\
                       Number of math displayed: 16\nSubcounts:\n  24+6+0 (2/0/0/0) _top_\n  \
                       39+1+0 (1/0/2/0) Section: Introduction}\\label{sec:intro\n  \
                       46+3+0 (1/0/14/2) Section: The {Yoneda} lemma}\\label{sec:yoneda\n";
            let c = parse(out).unwrap();
            assert_eq!((c.total, c.text, c.headers, c.inline_formulas, c.displayed_formulas), (1112, 1014, 34, 48, 16));
            assert_eq!(c.sections, vec![sec("", "", 30), sec("Section", "Introduction", 42), sec("Section", "The {Yoneda} lemma", 65)]);
            assert!(!c.errors && parse("nothing").is_none());
            assert_eq!((parse_single("1047\n (errors:1)\n"), parse_single("7\n")), (Some(1047), Some(7)));
        }
    }

    #[test]
    fn project_size_and_targets() {
        compact! {
            let dir = tempfile::tempdir().unwrap();
            let w = |n: &str, t: &str| { let p = dir.path().join(n); std::fs::create_dir_all(p.parent().unwrap()).unwrap(); std::fs::write(&p, t).unwrap(); t.len() as u64 };
            let root = w("main.tex", "\\documentclass{book}\n\\begin{document}\n\\include{ch/one}\n\\input{ch/two.tex}\n\\input{ch/one}\n\\input{missing}\n\\end{document}\n");
            let one = w("ch/one.tex", "One.\n\\input{ch/deep}\n");
            let two = w("ch/two.tex", &"Two words. ".repeat(100));
            let deep = w("ch/deep.tex", "Deep.\n");
            w("unrelated.tex", &"x".repeat(5000));
            let (main, all) = (dir.path().join("main.tex"), root + one + two + deep);
            assert_eq!((project_size(&main, u64::MAX), project_size(&main, all)), (all, all));
            assert_eq!((project_size(&main, root + one), project_size(&main, 10), project_size(&dir.path().join("none.tex"), 10)), (root + one + two, root, 0));
            #[cfg(unix)] {
                let (fifo, zero) = (dir.path().join("fifo.tex"), dir.path().join("zero.tex"));
                assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
                std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
                assert_eq!(crate::fsutil::read_regular_prefix(&fifo, 1024).unwrap_or_default(), "");
                assert_eq!(crate::fsutil::read_regular_prefix(&zero, 1024).unwrap_or_default(), "");
                let sz = w("odd.tex", "\\input{fifo}\n\\input{zero}\n");
                assert_eq!(project_size(&dir.path().join("odd.tex"), 1 << 20), sz);
            }
            let mut idx = ProjectIndex::default();
            let (m, ch) = (PathBuf::from("/proj/main.tex"), PathBuf::from("/proj/chapters/yoneda.tex"));
            idx.update_file(m.clone(), Arc::new(lemma_syntax::index_file("\\documentclass{article}\n\\newtheorem{theorem}{Theorem}\n\\newtheorem{lemma}{Lemma}\n\\begin{document}\n\\section{Introduction}\n\\begin{theorem}A\\end{theorem}\n\\input{chapters/yoneda}\n\\section{Introduction}\n\\end{document}\n")));
            idx.update_file(ch.clone(), Arc::new(lemma_syntax::index_file("\\section{The {Yoneda} lemma}\\label{sec:yoneda}\n\\begin{lemma}B\\end{lemma}\n\\begin{theorem}C\\end{theorem}\n")));
            let rows = [sec("", "", 10), sec("Section", "Introduction", 20), sec("Section", "The {Yoneda} lemma", 30), sec("Section", "Introduction", 15), sec("Section", "Missing", 5)];
            let refs: Vec<&SectionCount> = rows.iter().collect();
            assert_eq!(project_stats(&idx, &m, &refs), (3, vec![Some((m.clone(), 0)), Some((m.clone(), 4)), Some((ch, 0)), Some((m, 7)), None]));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_selection_count_is_stopped() {
        compact! {
            use std::os::unix::fs::PermissionsExt;
            let dir = crate::fsutil::private_temp_dir("lemma-count-text-").unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            let prog = dir.join("texcount");
            std::fs::write(&prog, "#!/bin/sh\ncat > /dev/null\nexec sleep 60\n").unwrap();
            std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
            let (stop, started) = (Arc::new(Stop::default()), Instant::now());
            let s2 = stop.clone();
            let t = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(200)); s2.stop(); });
            assert!(matches!(count_text(&prog, &"word ".repeat(100_000), &stop), Err(CountError::Cancelled)));
            t.join().unwrap();
            assert!(started.elapsed() < Duration::from_secs(10) && *crate::fsutil::lock(&stop.active) == 0);
            assert!(matches!(count_text(&prog, "word", &stop), Err(CountError::Cancelled)));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
