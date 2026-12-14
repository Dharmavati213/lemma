//! Per-project session persistence (`sessions/<hash>.json`), last-session reopen (`last.json`),
//! window geometry remembering, and periodic pruning.

use crate::editor::Editor;
use crate::pdf::pdf_view;
use crate::ui::IdleCoalescer;
use crate::window::WindowState;
use crate::workspace::normalize;
use adw::prelude::*;
use lemma_config::Paths;
use lemma_core::fnv1a64;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

macro_rules! compact { ($($it:tt)*) => { $($it)* }; }

pub const VERSION: u32 = 1;
const UNMAXIMIZED_WATCH: Duration = Duration::from_secs(1);
const UNMAXIMIZED_LOOK: Duration = Duration::from_millis(50);
const PRUNE_AGE: Duration = Duration::from_secs(180 * 86_400);
const STALE_TMP_AGE: Duration = Duration::from_secs(600);

macro_rules! serde_structs {
    ($($(#[$m:meta])* pub struct $name:ident { $(pub $f:ident: $ty:ty),* $(,)? })*) => {$(
        $(#[$m])*
        #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
        #[serde(default)]
        pub struct $name { $(pub $f: $ty),* }
    )*};
}

serde_structs! {
    pub struct SessionFile { pub version: u32, pub root: String, pub tabs: Vec<TabState>, pub active: Option<usize>, pub sidebar: SidebarState, pub agent: PaneState, pub pdf: PdfState }
    #[derive(Eq)] pub struct TabState { pub path: String, pub line: u32, pub column: u32, pub top: u32 }
    pub struct SidebarState { pub visible: Option<bool>, pub page: Option<String>, pub width: Option<f64> }
    pub struct PaneState { pub visible: Option<bool>, pub width: Option<f64> }
    pub struct PdfState { pub visible: Option<bool>, pub split: Option<f64>, pub strip: Option<bool>, pub file: Option<String>, pub place: Option<PdfPlace> }
    #[derive(Copy)] pub struct PdfPlace { pub page: u32, pub frac: f64, pub x: f64, pub zoom: Option<f64>, pub fit: pdf_view::Fit, pub dark: Option<bool> }
    #[derive(Eq)] pub struct LastSession { pub version: u32, pub root: String, pub file: Option<String>, pub window: Option<WindowGeometry> }
    #[derive(Copy, Eq)] pub struct WindowGeometry { pub width: i32, pub height: i32, pub maximized: bool }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reopen {
    pub root: PathBuf,
    pub file: Option<PathBuf>,
}

compact! {
    pub fn parse_last(bytes: &[u8]) -> Result<LastSession, String> { serde_json::from_slice(bytes).map_err(|e| e.to_string()) }
    pub fn parse(bytes: &[u8]) -> Result<SessionFile, String> { serde_json::from_slice(bytes).map_err(|e| e.to_string()) }
    pub fn reopen(paths: &Paths) -> Option<Reopen> { reopen_of(&read_last(paths)?) }
    pub fn file_for_root(dir: &Path, root: &Path) -> PathBuf { dir.join(format!("{}.json", crate::fsutil::path_hash(root))) }
    pub fn state_file(state: &WindowState) -> Option<PathBuf> { Some(file_for_root(&state.paths.as_ref()?.sessions_dir(), state.workspace.root().path())) }
    pub fn is_restoring(state: &WindowState) -> bool { session_of(state).is_some_and(|s| s.phase.get() == Phase::Restoring) }
    pub fn pdf_place_pending(state: &WindowState) -> bool { session_of(state).is_some_and(|s| s.pending_pdf.borrow().is_some()) }
    pub fn keep_window_size(state: &Rc<WindowState>, saved: Option<WindowGeometry>) { session_for(state).window_size.replace(WindowSize::Kept(saved)); }
    pub fn keep_position(state: &Rc<WindowState>, editor: &Editor) { session_for(state).kept_positions.borrow_mut().push(editor.document().path().to_path_buf()); }
    pub fn flush(state: &WindowState) { if let Some(s) = session_of(state) { s.writer.flush("session"); } }
    fn pane_vis(split: &adw::OverlaySplitView, prev: Option<bool>) -> Option<bool> { if split.is_collapsed() { prev } else { Some(split.shows_sidebar()) } }
    fn stored_path(path: &Path, root: &Path) -> Option<String> { path.strip_prefix(root).unwrap_or(path).to_str().map(str::to_owned) }
    fn session_of(state: &WindowState) -> Option<Rc<Session>> { SESSIONS.with_borrow(|l| l.iter().find(|s| std::ptr::eq(s.state.as_ptr(), state)).cloned()) }
    fn fit_monitors(size: (i32, i32), mons: &[(i32, i32)]) -> (i32, i32) { match (mons.iter().map(|m| m.0).max(), mons.iter().map(|m| m.1).max()) { (Some(w), Some(h)) if w > 0 && h > 0 => (size.0.min(w), size.1.min(h)), _ => size } }
}

pub fn read_last(paths: &Paths) -> Option<LastSession> {
    let file = paths.last_session_file();
    let bytes = std::fs::read(&file).ok()?;
    parse_last(&bytes)
        .map_err(|e| tracing::warn!("ignoring {} that does not parse: {e}", file.display()))
        .ok()
}

pub fn reopen_of(last: &LastSession) -> Option<Reopen> {
    compact! {
        let root = PathBuf::from(&last.root);
        if !root.is_absolute() || root.parent().is_none() || !root.is_dir() {
            tracing::info!("session: the last project {} is gone", last.root);
            return None;
        }
        let file = last.file.as_deref().map(PathBuf::from).filter(|f| f.is_absolute() && f.is_file());
        tracing::info!("session: reopening the last project {}", root.display());
        Some(Reopen { root: normalize(&root), file: file.map(|f| normalize(&f)) })
    }
}

fn last_session_of(snap: &SessionFile, root: &Path) -> Option<LastSession> {
    let tab = snap
        .active
        .and_then(|i| snap.tabs.get(i))
        .or_else(|| snap.tabs.first())?;
    let file = normalize(&root.join(&tab.path));
    Some(LastSession {
        version: VERSION,
        root: root.to_str()?.to_owned(),
        file: file.to_str().map(str::to_owned),
        window: None,
    })
}

pub fn remember_window_size(state: &Rc<WindowState>, saved: Option<WindowGeometry>) {
    compact! {
        if let Some(g) = saved.filter(|g| g.width > 0 && g.height > 0) {
            let (w, h) = fit_monitors((g.width, g.height), &monitor_sizes());
            state.window.set_default_size(w, h);
            if g.maximized {
                state.window.maximize();
                restore_size_when_unmaximized(&state.window, (w, h));
            }
        }
        session_for(state).window_size.replace(WindowSize::Recorded);
        for prop in ["default-width", "default-height", "maximized"] {
            state.window.connect_notify_local(Some(prop), crate::weak_cb!(state, |st, _w, _p| st.session_changed()));
        }
    }
}

fn restore_size_when_unmaximized(window: &adw::ApplicationWindow, size: (i32, i32)) {
    compact! {
        if !cfg!(windows) { return; }
        let slot: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::default();
        let h = slot.clone();
        let id = window.connect_maximized_notify(move |win| {
            if win.is_maximized() { return; }
            if let Some(id) = h.take() { win.disconnect(id); }
            let (win, started) = (win.downgrade(), std::time::Instant::now());
            glib::timeout_add_local(UNMAXIMIZED_LOOK, move || {
                let Some(w) = win.upgrade() else { return glib::ControlFlow::Break };
                if w.is_maximized() || started.elapsed() > UNMAXIMIZED_WATCH { return glib::ControlFlow::Break; }
                if w.default_size() == size { return glib::ControlFlow::Continue; }
                w.set_default_size(size.0, size.1);
                glib::ControlFlow::Break
            });
        });
        slot.replace(Some(id));
    }
}

fn monitor_sizes() -> Vec<(i32, i32)> {
    let Some(disp) = gtk::gdk::Display::default() else {
        return Vec::new();
    };
    let mons = disp.monitors();
    (0..mons.n_items())
        .filter_map(|i| mons.item(i).and_downcast::<gtk::gdk::Monitor>())
        .map(|m| (m.geometry().width(), m.geometry().height()))
        .collect()
}

pub fn save(state: &Rc<WindowState>) {
    compact! {
        let Some(paths) = state.paths.as_ref() else { return };
        let s = session_for(state);
        if s.phase.get() != Phase::Ready { return; }
        let root = state.workspace.root().path().to_path_buf();
        let file = file_for_root(&paths.sessions_dir(), &root);
        let snap = s.capture(state, &root);
        if let Some(mut last) = last_session_of(&snap, &root) {
            last.window = s.window_geometry(state);
            if let Ok(b) = serde_json::to_vec_pretty(&last) {
                let lf = paths.last_session_file();
                if !s.last_writer.same(&lf, &b) {
                    s.last_writer.enqueue(lf, b, s.next_seq(), |e| tracing::warn!("last session: {e}"));
                }
            }
        }
        if !s.retry.get() && s.last.borrow().as_ref().is_some_and(|(r, l)| *r == root && *l == snap) { return; }
        let Ok(bytes) = serde_json::to_vec_pretty(&snap) else { return };
        s.retry.set(false);
        s.last.replace(Some((root, snap)));
        let weak = Rc::downgrade(&s);
        s.writer.enqueue(file, bytes, s.next_seq(), move |e| if let Some(s) = weak.upgrade() { s.failed(&e); });
    }
}

pub fn restore_panes_early(state: &Rc<WindowState>) -> bool {
    compact! {
        let Some(file) = state_file(state) else { return false };
        let s = session_for(state);
        if s.phase.get() != Phase::Fresh { return false; }
        let Some(saved) = std::fs::read(&file).ok().and_then(|b| parse(&b).ok()) else { return false };
        let root = state.workspace.root().path().to_path_buf();
        if !saved.root.is_empty() && Path::new(&saved.root) != root { return false; }
        restore_panes(state, &saved, false);
        let has_tabs = !saved.tabs.is_empty();
        s.preloaded.replace(Some((root, saved)));
        has_tabs
    }
}

pub async fn restore(state: &Rc<WindowState>) -> Result<(), String> {
    compact! {
        let Some(paths) = state.paths.clone() else { return Ok(()) };
        let s = session_for(state);
        if s.phase.get() != Phase::Fresh { return Ok(()); }
        s.phase.set(Phase::Restoring);
        let root = state.workspace.root().path().to_path_buf();
        let file = file_for_root(&paths.sessions_dir(), &root);
        let res: Result<(), String> = async {
            let saved = match s.preloaded.take().filter(|(r, _)| r == &root) {
                Some((_, saved)) => saved,
                None => match read_session(&file).await? { Some(saved) => saved, None => return Ok(()) },
            };
            if !saved.root.is_empty() && Path::new(&saved.root) != root { return Ok(()); }
            s.last.replace(Some((root.clone(), saved.clone())));
            restore_panes(state, &saved, true);
            let opened = s.restore_tabs(state, &root, &saved).await;
            if let Some(place) = saved.pdf.place {
                s.want_pdf_place(state, saved.pdf.file.as_deref().map(|f| normalize(&root.join(f))), place);
            }
            tracing::info!("session: restored {opened} of {} tabs from {}", saved.tabs.len(), file.display());
            Ok(())
        }.await;
        if s.phase.get() == Phase::Restoring { s.phase.set(Phase::Ready); }
        state.session_changed();
        res
    }
}

pub fn prune_once(paths: &Paths, roots: &[PathBuf]) {
    compact! {
        static PRUNED: AtomicBool = AtomicBool::new(false);
        if PRUNED.swap(true, Ordering::Relaxed) { return; }
        let dir = paths.sessions_dir();
        let keep: Vec<_> = roots.iter().map(|r| file_for_root(&dir, r)).collect();
        glib::spawn_future_local(async move {
            let now = SystemTime::now();
            if let Ok(n) = gio::spawn_blocking(move || prune_dir(&dir, &keep, now)).await && n > 0 {
                tracing::info!("session: removed {n} old session files");
            }
        });
    }
}

fn prune_dir(dir: &Path, keep: &[PathBuf], now: SystemTime) -> usize {
    compact! {
        let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
        let mut removed = 0;
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !meta.is_file() || keep.contains(&path) { continue; }
            let age = meta.modified().ok().and_then(|t| now.duration_since(t).ok()).unwrap_or_default();
            let is_sess = name.strip_suffix(".json").is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()));
            let gone = || {
                let Some(s) = std::fs::read(&path).ok().and_then(|b| parse(&b).ok()) else { return false };
                let r = Path::new(&s.root);
                r.is_absolute() && r.parent().is_some_and(Path::is_dir) && std::fs::symlink_metadata(r).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            };
            let stale = if name.ends_with(".tmp") { age > STALE_TMP_AGE } else { is_sess && (age > PRUNE_AGE || gone()) };
            if stale && std::fs::remove_file(&path).is_ok() { removed += 1; }
        }
        removed
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Fresh,
    Restoring,
    Ready,
    Closed,
}

#[derive(Clone, Copy, Debug)]
enum WindowSize {
    Recorded,
    Kept(Option<WindowGeometry>),
}
impl Default for WindowSize {
    fn default() -> Self {
        Self::Kept(None)
    }
}

#[derive(Default)]
struct Session {
    state: Weak<WindowState>,
    phase: Cell<Phase>,
    last: RefCell<Option<(PathBuf, SessionFile)>>,
    pending_scroll: RefCell<HashMap<PathBuf, u32>>,
    pending_pdf: RefCell<Option<(Option<PathBuf>, PdfPlace)>>,
    pdf_attempt: IdleCoalescer,
    pdf_map: RefCell<Option<glib::SignalHandlerId>>,
    pdf_ch: Cell<Option<crate::pdf::pdf_view::ChangedId>>,
    seq: Cell<u64>,
    writer: WriteSlot,
    last_writer: WriteSlot,
    retry: Cell<bool>,
    reported: Cell<bool>,
    window_size: Cell<WindowSize>,
    kept_positions: RefCell<Vec<PathBuf>>,
    preloaded: RefCell<Option<(PathBuf, SessionFile)>>,
}

thread_local! {
    static SESSIONS: RefCell<Vec<Rc<Session>>> = const { RefCell::new(Vec::new()) };
}

fn session_for(state: &Rc<WindowState>) -> Rc<Session> {
    compact! {
        if let Some(s) = session_of(state) { return s; }
        let s = Rc::new(Session { state: Rc::downgrade(state), ..Session::default() });
        SESSIONS.with_borrow_mut(|l| l.push(s.clone()));
        let w = Rc::downgrade(&s);
        state.window.connect_close_request(move |_| {
            if let Some(s) = w.upgrade() { s.writer.flush("session"); }
            glib::Propagation::Proceed
        });
        state.window.connect_destroy(crate::weak_cb!(&s, |s, _w| s.close()));
        s
    }
}

fn tab_editors(state: &WindowState) -> Vec<(adw::TabPage, Rc<Editor>)> {
    let eds = state.editors();
    (0..state.tab_view.n_pages())
        .filter_map(|i| {
            let pg = state.tab_view.nth_page(i);
            let ch = pg.child();
            let ed = eds
                .iter()
                .find(|e| e.widget().upcast_ref::<gtk::Widget>() == &ch)?;
            Some((pg, ed.clone()))
        })
        .collect()
}

impl Session {
    fn next_seq(&self) -> u64 {
        let s = self.seq.get() + 1;
        self.seq.set(s);
        s
    }

    fn capture(&self, state: &WindowState, root: &Path) -> SessionFile {
        compact! {
            let last = self.last.borrow().as_ref().filter(|(r, _)| r == root).map(|(_, f)| f.clone());
            let (mut tabs, mut active, sel) = (Vec::new(), None, state.tab_view.selected_page());
            for (page, ed) in tab_editors(state) {
                if let Some(tab) = self.tab_state(&ed, root, last.as_ref()) {
                    if sel.as_ref() == Some(&page) { active = Some(tabs.len()); }
                    tabs.push(tab);
                }
            }
            let l = last.unwrap_or_default();
            let (sb, ag) = (&state.sidebar.split, &state.agent.split);
            let det = crate::pdf::detach::is_detached(state);
            let pdf_vis = det || state.pdf_pane.is_visible();
            let pw = state.paned.width();
            let split = if !det && pdf_vis && pw > 0 { Some(f64::from(state.paned.position()) / f64::from(pw)) } else { l.pdf.split };
            let (file, place) = self.pdf_place(state, root, &l.pdf);
            SessionFile {
                version: VERSION,
                root: root.to_string_lossy().into_owned(),
                tabs,
                active,
                sidebar: SidebarState {
                    visible: pane_vis(sb, l.sidebar.visible),
                    page: state.sidebar.stack.visible_child_name().map(|n| n.to_string()),
                    width: Some(sb.sidebar_width_fraction()),
                },
                agent: PaneState { visible: pane_vis(ag, l.agent.visible), width: Some(ag.sidebar_width_fraction()) },
                pdf: PdfState { visible: Some(pdf_vis), split, strip: Some(state.pdf_sidebar.split.shows_sidebar()), file, place },
            }
        }
    }

    fn tab_state(&self, ed: &Editor, root: &Path, last: Option<&SessionFile>) -> Option<TabState> {
        compact! {
            let doc = ed.document();
            let path = stored_path(doc.path(), root)?;
            let iter = ed.buffer().iter_at_mark(&ed.buffer().get_insert());
            let (line, column) = doc.line_index().position(doc.byte_offset(&iter));
            let top = self.pending_scroll.borrow().get(doc.path()).copied().unwrap_or_else(|| {
                top_line(ed).unwrap_or_else(|| {
                    let kept = self.kept_positions.borrow().iter().any(|p| p == doc.path());
                    last.and_then(|l| l.tabs.iter().find(|t| t.path == path)).filter(|t| t.line == line && !kept).map_or(line, |t| t.top)
                })
            });
            Some(TabState { path, line, column, top })
        }
    }

    fn window_geometry(&self, state: &WindowState) -> Option<WindowGeometry> {
        match self.window_size.get() {
            WindowSize::Kept(saved) => saved,
            WindowSize::Recorded => {
                let (width, height) = state.window.default_size();
                (width > 0 && height > 0).then_some(WindowGeometry {
                    width,
                    height,
                    maximized: state.window.is_maximized(),
                })
            }
        }
    }

    fn pdf_place(
        &self,
        state: &WindowState,
        root: &Path,
        last: &PdfState,
    ) -> (Option<String>, Option<PdfPlace>) {
        compact! {
            let fallback = || (last.file.clone(), last.place);
            if self.pending_pdf.borrow().is_some() { return fallback(); }
            let Some(pdf) = state.pdf.get() else { return fallback() };
            let view = pdf.view();
            let (Some(shown), Some(a)) = (pdf.pdf(), view.anchor()) else { return fallback() };
            let Some(file) = (view.width() > 0 && view.height() > 0).then(|| stored_path(&shown, root)).flatten() else { return fallback() };
            let follows = state.config.pdf.dark_invert && adw::StyleManager::default().is_dark();
            let (dark, fit) = (view.is_dark(), view.fit());
            (Some(file), Some(PdfPlace {
                page: a.page, frac: a.frac, x: a.x,
                zoom: (fit == pdf_view::Fit::None).then(|| view.zoom()),
                fit, dark: (dark != follows).then_some(dark),
            }))
        }
    }

    fn failed(&self, error: &str) {
        compact! {
            tracing::warn!("cannot save the session: {error}");
            self.retry.set(true);
            if !self.reported.replace(true) && self.phase.get() != Phase::Closed && let Some(st) = self.state.upgrade() {
                st.toast(&format!("Could not save the session: {error}"));
            }
        }
    }

    fn close(&self) {
        compact! {
            if self.phase.get() == Phase::Closed { return; }
            self.writer.flush("session");
            if self.state.upgrade().is_none_or(|s| s.session_saves_enabled()) {
                self.last_writer.rewrite_now(self.next_seq(), "last session");
            }
            self.phase.set(Phase::Closed);
            self.pending_pdf.replace(None);
            self.pdf_attempt.cancel();
            self.disconnect_pdf_handlers();
            SESSIONS.with_borrow_mut(|l| l.retain(|s| !std::ptr::eq(Rc::as_ptr(s), self)));
        }
    }

    async fn restore_tabs(
        self: &Rc<Self>,
        state: &Rc<WindowState>,
        root: &Path,
        saved: &SessionFile,
    ) -> usize {
        compact! {
            let wanted: Vec<_> = saved.tabs.iter().map(|t| (normalize(&root.join(&t.path)), t)).collect();
            let paths: Vec<_> = wanted.iter().map(|(p, _)| p.clone()).collect();
            let rec_dir = crate::recovery::directory(state);
            let present = gio::spawn_blocking(move || {
                paths.iter().map(|p| {
                    std::fs::metadata(p).is_ok_and(|m| m.is_file())
                        || rec_dir.as_deref().is_some_and(|d| crate::recovery::is_left(d, &normalize(p)))
                }).collect::<Vec<_>>()
            }).await.unwrap_or_default();
            let first_active = state.active_editor();
            let active = saved.active.filter(|&i| i < wanted.len());
            let order_it = active.into_iter().chain((0..wanted.len()).filter(|&i| Some(i) != active));
            let (mut restored, mut saved_active): (Vec<(usize, Rc<Editor>, &TabState)>, _) = (Vec::new(), None);
            for i in order_it {
                let (path, tab) = &wanted[i];
                let ed = match state.workspace.get(path).and_then(|d| state.editor_for(&d)) {
                    Some(e) => e,
                    None if present.get(i).copied().unwrap_or(false) => {
                        if state.workspace.is_empty() { state.pin_root(); }
                        match state.open_file_in_background(path).await { Ok(e) => e, Err(_) => continue }
                    }
                    None => continue,
                };
                if restored.iter().any(|(_, e, _)| Rc::ptr_eq(e, &ed)) { continue; }
                if active == Some(i) { saved_active = Some(ed.clone()); }
                restored.push((i, ed, *tab));
            }
            restored.sort_by_key(|(i, _, _)| *i);
            let mut order: Vec<_> = tab_editors(state).into_iter().map(|(_, e)| e)
                .filter(|e| !restored.iter().any(|(_, r, _)| Rc::ptr_eq(r, e))).collect();
            order.extend(restored.iter().map(|(_, e, _)| e.clone()));
            for (pos, ed) in order.iter().enumerate() {
                if let Some(pg) = state.page_of(ed) && let Ok(p) = i32::try_from(pos) && state.tab_view.page_position(&pg) != p {
                    state.tab_view.reorder_page(&pg, p);
                }
            }
            for (_, ed, tab) in &restored {
                let kept = self.kept_positions.borrow().iter().any(|p| p == ed.document().path());
                if !kept { self.restore_position(ed, tab); }
            }
            let sel = first_active.filter(|e| state.page_of(e).is_some()).or(saved_active).or_else(|| restored.first().map(|(_, e, _)| e.clone()));
            if let Some(ed) = sel { state.select_editor(&ed); }
            state.refresh_status();
            restored.len()
        }
    }

    fn restore_position(self: &Rc<Self>, editor: &Rc<Editor>, tab: &TabState) {
        compact! {
            let doc = editor.document();
            let (cursor, top) = {
                let idx = doc.line_index();
                let last = idx.line_count().saturating_sub(1);
                let line = tab.line.min(last);
                let len = doc.line_text(line).map_or(0, |t| t.len());
                (idx.line_range(line).start + (tab.column as usize).min(len), tab.top.min(last))
            };
            editor.place_cursor_at(cursor);
            let path = doc.path().to_path_buf();
            self.pending_scroll.borrow_mut().insert(path.clone(), top);
            let weak = Rc::downgrade(self);
            editor.after_first_frame(move |ed| {
                let Some(s) = weak.upgrade() else { return };
                let top = s.pending_scroll.borrow().get(&path).copied();
                if let Some(top) = top {
                    scroll_to_line(ed, top);
                    let (w, p) = (Rc::downgrade(&s), path.clone());
                    ed.after_first_frame(move |ed| {
                        if let Some(s) = w.upgrade() {
                            scroll_to_line(ed, top);
                            s.pending_scroll.borrow_mut().remove(&p);
                        }
                    });
                }
            });
        }
    }

    fn want_pdf_place(
        self: &Rc<Self>,
        state: &Rc<WindowState>,
        pdf: Option<PathBuf>,
        place: PdfPlace,
    ) {
        compact! {
            let Some(c) = state.pdf.get() else { return };
            self.pending_pdf.replace(Some((pdf, place)));
            let view = c.view();
            let c1 = view.connect_changed(crate::weak_cb!(self, |s, _v| s.schedule_pdf()));
            if let Some(old) = self.pdf_ch.replace(Some(c1)) { view.disconnect_changed(old); }
            let c2 = view.connect_map(crate::weak_cb!(self, |s, _v| s.schedule_pdf()));
            if let Some(old) = self.pdf_map.replace(Some(c2)) { view.disconnect(old); }
            self.schedule_pdf();
        }
    }

    fn schedule_pdf(self: &Rc<Self>) {
        if self.pending_pdf.borrow().is_some() {
            self.pdf_attempt.schedule(
                glib::Priority::DEFAULT_IDLE,
                crate::weak_cb!(self, |s| s.try_pdf_place()),
            );
        }
    }

    fn try_pdf_place(self: &Rc<Self>) {
        compact! {
            let pending = self.pending_pdf.borrow().clone();
            let (Some(st), Some((wanted, p))) = (self.state.upgrade(), pending) else { return };
            let Some(c) = st.pdf.get() else { return };
            let (view, Some(shown)) = (c.view(), c.pdf()) else { return };
            if wanted.as_ref().is_some_and(|w| normalize(w) != normalize(&shown)) {
                self.pending_pdf.replace(None);
                return self.disconnect_pdf_handlers();
            }
            if view.layout().is_none() || !view.is_mapped() { return; }
            if view.width() <= 0 || view.height() <= 0 {
                let w = Rc::downgrade(self);
                view.add_tick_callback(move |_, _| { if let Some(s) = w.upgrade() { s.schedule_pdf(); } glib::ControlFlow::Break });
                return;
            }
            self.pending_pdf.replace(None);
            self.disconnect_pdf_handlers();
            let fit = if p.fit == pdf_view::Fit::Page { pdf_view::Fit::Page } else { pdf_view::Fit::Width };
            match p.zoom {
                Some(z) => view.set_zoom(z, None),
                None if view.fit() == fit => {}
                None if fit == pdf_view::Fit::Page => view.set_fit_page(),
                None => view.set_fit_width(),
            }
            view.set_anchor(lemma_pdf::Anchor { page: p.page, frac: p.frac.clamp(0.0, 1.0), x: p.x.max(0.0) });
            if let Some(dark) = p.dark && view.is_dark() != dark {
                let _ = WidgetExt::activate_action(&st.window, "win.pdf-invert", None);
            }
            tracing::info!("session: the PDF is back at page {} ({:.0}%)", p.page + 1, view.zoom() * 100.0);
        }
    }

    fn disconnect_pdf_handlers(&self) {
        let (map, ch) = (self.pdf_map.take(), self.pdf_ch.take());
        let Some(st) = self.state.upgrade() else {
            return;
        };
        let Some(pdf) = st.pdf.get() else { return };
        if let Some(h) = map {
            pdf.view().disconnect(h);
        }
        if let Some(h) = ch {
            pdf.view().disconnect_changed(h);
        }
    }
}

fn restore_panes(state: &Rc<WindowState>, saved: &SessionFile, with_agent: bool) {
    compact! {
        let frac = |w: Option<f64>| w.filter(|w| (0.05..=0.95).contains(w));
        let sb = &state.sidebar;
        if let Some(w) = frac(saved.sidebar.width) { sb.split.set_sidebar_width_fraction(w); }
        if let Some(p) = saved.sidebar.page.as_deref() && sb.stack.child_by_name(p).is_some() { sb.stack.set_visible_child_name(p); }
        if let Some(v) = saved.sidebar.visible && !sb.split.is_collapsed() { sb.split.set_show_sidebar(v); }
        if let Some(v) = saved.pdf.visible { state.pdf_pane.set_visible(v); }
        if let Some(s) = saved.pdf.strip { state.pdf_sidebar.split.set_show_sidebar(s); }
        if let Some(sp) = frac(saved.pdf.split) { set_split(state, sp); }
        if with_agent {
            let ag = &state.agent.split;
            if let Some(w) = frac(saved.agent.width) { ag.set_sidebar_width_fraction(w); }
            if let Some(v) = saved.agent.visible && !ag.is_collapsed() {
                let real = state.agent_controller().is_none_or(|c| c.scenario().is_none());
                if !v || !(state.scripted && real) { ag.set_show_sidebar(v); }
            }
        }
    }
}

async fn read_session(file: &Path) -> Result<Option<SessionFile>, String> {
    match gio::File::for_path(file).load_contents_future().await {
        Ok((b, _)) if b.trim_ascii().is_empty() => Ok(None),
        Ok((b, _)) => Ok(parse(&b)
            .map_err(|e| tracing::warn!("ignoring {}: {e}", file.display()))
            .ok()),
        Err(e) if e.matches(gio::IOErrorEnum::NotFound) => Ok(None),
        Err(e) => Err(format!(
            "Could not read the saved session {}: {}",
            file.display(),
            e.message()
        )),
    }
}

fn top_line(editor: &Editor) -> Option<u32> {
    let v = editor.view();
    let adj = v.vadjustment()?;
    if adj.upper() <= 0.0 || adj.page_size() <= 0.0 {
        return None;
    }
    let (it, _) = v.line_at_y(v.visible_rect().y() + v.top_margin());
    let doc = editor.document();
    Some(doc.line_index().line_of(doc.byte_offset(&it)))
}

fn scroll_to_line(editor: &Editor, line: u32) {
    let off = {
        let idx = editor.document().line_index();
        idx.line_start(line.min(idx.line_count().saturating_sub(1)))
    };
    let Some(it) = editor.iter_near(off) else {
        return;
    };
    let buf = editor.buffer();
    let mark = buf.create_mark(None, &it, true);
    editor.view().scroll_to_mark(&mark, 0.0, true, 0.0, 0.0);
    buf.delete_mark(&mark);
}

fn set_split(state: &Rc<WindowState>, share: f64) {
    compact! {
        let apply = move |p: &gtk::Paned| {
            let w = p.width();
            if w <= 0 { return false; }
            p.set_position((f64::from(w) * share).round() as i32);
            true
        };
        if apply(&state.paned) { return; }
        let slot: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::default();
        let h = slot.clone();
        let id = state.paned.connect_max_position_notify(move |p| {
            if apply(p) && let Some(id) = h.borrow_mut().take() { p.disconnect(id); }
        });
        slot.replace(Some(id));
    }
}

type Queued = (u64, PathBuf, Arc<Vec<u8>>);

#[derive(Default)]
struct WriteSlot {
    writer: Arc<Writer>,
    queued: RefCell<Option<Queued>>,
}

impl WriteSlot {
    fn same(&self, file: &Path, bytes: &[u8]) -> bool {
        self.queued
            .borrow()
            .as_ref()
            .is_some_and(|(_, f, b)| f == file && **b == bytes)
    }

    fn enqueue(
        &self,
        file: PathBuf,
        bytes: Vec<u8>,
        seq: u64,
        on_err: impl FnOnce(String) + 'static,
    ) {
        compact! {
            let bytes = Arc::new(bytes);
            self.queued.replace(Some((seq, file.clone(), bytes.clone())));
            let w = self.writer.clone();
            glib::spawn_future_local(async move {
                let err = match gio::spawn_blocking(move || w.write(&file, &bytes, seq)).await {
                    Ok(Ok(())) => return,
                    Ok(Err(e)) => e,
                    Err(_) => "the writer panicked".into(),
                };
                on_err(err);
            });
        }
    }

    fn flush(&self, label: &str) {
        let q = self.queued.borrow().clone();
        if let Some((seq, file, bytes)) = q
            && let Err(e) = self.writer.write(&file, &bytes, seq)
        {
            tracing::warn!("cannot save the {label}: {e}");
        }
    }

    fn rewrite_now(&self, seq: u64, label: &str) {
        let q = self.queued.borrow().clone();
        if let Some((_, file, bytes)) = q
            && let Err(e) = self.writer.rewrite(&file, &bytes, seq)
        {
            tracing::warn!("cannot save the {label}: {e}");
        }
    }
}

#[derive(Default)]
struct Writer(Mutex<(u64, Option<(PathBuf, u64)>)>);

impl Writer {
    fn write(&self, file: &Path, bytes: &[u8], seq: u64) -> Result<(), String> {
        self.write_with(file, bytes, seq, true)
    }
    fn rewrite(&self, file: &Path, bytes: &[u8], seq: u64) -> Result<(), String> {
        self.write_with(file, bytes, seq, false)
    }

    fn write_with(&self, file: &Path, bytes: &[u8], seq: u64, skip: bool) -> Result<(), String> {
        compact! {
            let mut st = crate::fsutil::lock(&self.0);
            if seq <= st.0 { return Ok(()); }
            let hash = fnv1a64(&[bytes]);
            if skip && st.1.as_ref().is_some_and(|(f, h)| f == file && *h == hash) { st.0 = seq; return Ok(()); }
            crate::fsutil::write_atomic_private(file, bytes).map_err(|e| format!("{}: {e}", file.display()))?;
            *st = (seq, Some((file.to_path_buf(), hash)));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_serde_writer_reopen_and_prune() {
        compact! {
            let dir = Path::new("/state/sessions");
            let a = file_for_root(dir, Path::new("/home/u/thesis"));
            assert!(a.parent() == Some(dir) && a.file_stem().unwrap().len() == 16 && a != file_for_root(dir, Path::new("/home/u/paper")));
            let session = SessionFile {
                version: VERSION, root: "/p".into(),
                tabs: vec![TabState { path: "ch/a.tex".into(), line: 3, column: 7, top: 1 }],
                active: Some(0),
                sidebar: SidebarState { visible: Some(true), page: Some("search".into()), width: Some(0.2) },
                agent: PaneState { visible: Some(false), width: None },
                pdf: PdfState { visible: Some(true), split: Some(0.55), strip: Some(false), file: Some(".build/m.pdf".into()),
                    place: Some(PdfPlace { page: 4, frac: 0.25, x: 0.0, zoom: None, fit: pdf_view::Fit::Page, dark: Some(true) }) },
            };
            assert_eq!(parse(&serde_json::to_vec(&session).unwrap()).unwrap(), session);
            let p = parse(br#"{"tabs":[{"path":"m.tex","line":2}],"extra":1}"#).unwrap();
            assert_eq!((p.tabs[0].path.as_str(), p.tabs[0].line, p.sidebar.visible), ("m.tex", 2, None));
            for (j, f) in [(r#"{"pdf":{"place":{"page":2,"frac":0.5,"x":0,"zoom":null}}}"#, pdf_view::Fit::Width), (r#"{"pdf":{"place":{"fit":"sideways"}}}"#, pdf_view::Fit::None), (r#"{"pdf":{"place":{"fit":"page"}}}"#, pdf_view::Fit::Page)] {
                assert_eq!(parse(j.as_bytes()).unwrap().pdf.place.unwrap().fit, f);
            }
            assert!(parse(b"{oops").is_err() && parse_last(b"[").is_err());
            let wg = WindowGeometry { width: 1200, height: 800, maximized: true };
            let last = LastSession { version: VERSION, root: "/p".into(), file: Some("/p/m.tex".into()), window: Some(wg) };
            assert_eq!(parse_last(&serde_json::to_vec(&last).unwrap()).unwrap(), last);
            assert_eq!(parse_last(br#"{"root":"/p"}"#).unwrap().window, None);
            let ms = [(1920, 1080), (1280, 1440)];
            for (r, m, e) in [((1360, 860), &ms[..], (1360, 860)), ((3840, 2160), &ms[..], (1920, 1440)), ((3840, 2160), &[][..], (3840, 2160)), ((3840, 2160), &[(0, 0)][..], (3840, 2160))] {
                assert_eq!(fit_monitors(r, m), e);
            }
            #[cfg(unix)] {
                let r = Path::new("/home/u/thesis");
                assert_eq!((stored_path(Path::new("/home/u/thesis/ch/a.tex"), r).as_deref(), stored_path(Path::new("/etc/m.tex"), r).as_deref()), (Some("ch/a.tex"), Some("/etc/m.tex")));
                let t = |p: &str| TabState { path: p.into(), ..TabState::default() };
                let mut s = SessionFile { tabs: vec![t("m.tex"), t("ch/a.tex"), t("/etc/m.tex")], active: Some(1), ..SessionFile::default() };
                assert_eq!(last_session_of(&s, r).unwrap().file.as_deref(), Some("/home/u/thesis/ch/a.tex"));
                s.active = Some(7);
                assert_eq!(last_session_of(&s, r).unwrap().file.as_deref(), Some("/home/u/thesis/m.tex"));
                s.tabs.clear();
                assert_eq!(last_session_of(&s, r), None);
            }
            let base = crate::fsutil::private_temp_dir("lemma-sess-").unwrap();
            let file = base.join("w/x.json");
            let w = Writer::default();
            w.write(&file, b"two", 2).unwrap();
            w.write(&file, b"one", 1).unwrap();
            assert_eq!(std::fs::read(&file).unwrap(), b"two");
            std::fs::write(&file, b"other").unwrap();
            w.write(&file, b"two", 3).unwrap();
            assert_eq!(std::fs::read(&file).unwrap(), b"other");
            w.rewrite(&file, b"two", 4).unwrap();
            w.rewrite(&file, b"stale", 4).unwrap();
            assert_eq!(std::fs::read(&file).unwrap(), b"two");
            let held = std::fs::File::open(&file).unwrap();
            let j = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(50)); drop(held); });
            w.write(&file, b"four", 5).unwrap();
            j.join().unwrap();
            assert_eq!(std::fs::read(&file).unwrap(), b"four");
            let paths = Paths::from_vars(|n| match n { "HOME" => Some(base.join("home").into()), "XDG_STATE_HOME" => Some(base.join("state").into()), _ => None }).unwrap();
            let proj = base.join("proj");
            std::fs::create_dir_all(&proj).unwrap();
            std::fs::write(proj.join("m.tex"), "x\n").unwrap();
            let lf = paths.last_session_file();
            assert_eq!(reopen(&paths), None);
            std::fs::create_dir_all(lf.parent().unwrap()).unwrap();
            let put = |r: &Path, f: &Path| {
                let l = LastSession { version: VERSION, root: r.to_str().unwrap().into(), file: Some(f.to_str().unwrap().into()), window: None };
                std::fs::write(&lf, serde_json::to_vec(&l).unwrap()).unwrap();
            };
            put(&proj, &proj.join("m.tex"));
            assert_eq!(reopen(&paths), Some(Reopen { root: proj.clone(), file: Some(proj.join("m.tex")) }));
            put(&proj, &proj.join("gone.tex"));
            assert_eq!(reopen(&paths), Some(Reopen { root: proj.clone(), file: None }));
            for (r, f) in [(base.join("gone"), base.join("gone/m.tex")), (PathBuf::from("rel"), PathBuf::from("rel/m.tex")), (PathBuf::from("/"), proj.join("m.tex"))] {
                put(&r, &f);
                assert_eq!(reopen(&paths), None);
            }
            let sdir = base.join("sessions");
            std::fs::create_dir_all(&sdir).unwrap();
            let mk = |n: &str| { let p = base.join(n); std::fs::create_dir_all(&p).unwrap(); p };
            let (here, open, old, gone, unm) = (mk("here"), mk("open"), mk("old"), base.join("gone"), base.join("unm/t"));
            let (now, day) = (SystemTime::now(), Duration::from_secs(86_400));
            let set_age = |p: &Path, age: Duration| std::fs::File::options().write(true).open(p).unwrap().set_modified(now - age).unwrap();
            let ps = |r: &Path, age: Duration| {
                let p = file_for_root(&sdir, r);
                let s = SessionFile { version: VERSION, root: r.to_string_lossy().into_owned(), ..SessionFile::default() };
                std::fs::write(&p, serde_json::to_vec(&s).unwrap()).unwrap();
                set_age(&p, age);
                p
            };
            let pf = |n: &str, age: Duration| { let p = sdir.join(n); std::fs::write(&p, b"{}").unwrap(); set_age(&p, age); p };
            let kept = [ps(&here, day), ps(&open, 400 * day), ps(&unm, day), pf("last.json", 400 * day), pf("notes.txt", 400 * day), pf("0123456789abcdef.json.42.0.tmp", Duration::from_secs(60)), pf("abc.json", 400 * day)];
            let rem = [ps(&old, 181 * day), ps(&gone, day), pf("0123456789abcdef.json.42.1.tmp", Duration::from_secs(660)), pf("last.json.42.2.tmp", 2 * day)];
            std::fs::remove_dir_all(&open).unwrap();
            assert_eq!(prune_dir(&sdir, &[file_for_root(&sdir, &open)], now), rem.len());
            assert!(kept.iter().all(|f| f.exists()) && rem.iter().all(|f| !f.exists()));
            let _ = std::fs::remove_dir_all(&base);
        }
    }
}
