//! Project file watcher (`gio::FileMonitor`), external-change reload/merge/review, and lazy conflict bar.

use super::bridge;
use crate::document::{DocRef, Document};
use crate::editor::completion;
use crate::hooks::HookId;
use crate::saver::{self, DiskState, encoded_hash};
use crate::ui::{Debouncer, SignalGroup, install_css_once};
use crate::window::WindowState;
use crate::workspace::{self, normalize};
use crate::{review_ui, weak_cb};
use adw::prelude::*;
use lemma_core::{Origin, TextEdit, fnv1a64};
use lemma_review::minimal_edits;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

macro_rules! def_types { ($($it:item)*) => { $($it)* }; }
macro_rules! one_liners { ($($it:item)*) => { $($it)* }; }
macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

pub const DEBOUNCE: Duration = Duration::from_millis(150);
const MAX_DELAY: Duration = Duration::from_secs(1);
pub const MAX_WATCHED_DIRS: usize = 512;
pub const MAX_OUTSIDE_DIRS: usize = 32;
const RATE_LIMIT_MS: i32 = 100;
const CSS: &str = ".lemma-disk-conflict { padding: 6px 12px; background-color: var(--warning-bg-color); color: var(--warning-fg-color); }\n.lemma-disk-conflict label { font-weight: bold; }";

def_types! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Resolution { Reload, KeepMine }
    type Disk = Option<(glib::Slice<u8>, Option<glib::GString>)>;
    #[derive(Default)]
    struct Queues {
        monitors: BTreeMap<PathBuf, gio::FileMonitor>, outside: BTreeMap<PathBuf, gio::FileMonitor>,
        outside_pending: BTreeSet<PathBuf>, pending: BTreeSet<PathBuf>, moved: BTreeMap<PathBuf, bool>,
        conflicts: Vec<(Weak<Document>, SignalGroup)>, deleted: HashSet<PathBuf>,
        bases: HashMap<PathBuf, String>, too_large: HashSet<PathBuf>, bar: Option<(gtk::Revealer, gtk::Label)>,
    }
    #[derive(Default)]
    pub struct Watcher {
        state: Weak<WindowState>, q: RefCell<Queues>, debouncer: Debouncer,
        first_pending: Cell<Option<Instant>>, busy: Cell<bool>, generation: Cell<u64>,
        saved_hook: Cell<Option<HookId>>,
    }
}

thread_local! {
    static WATCHERS: RefCell<Vec<Weak<Watcher>>> = const { RefCell::new(Vec::new()) };
}

one_liners! {
    fn disk_hash(d: &Disk) -> Option<u64> { d.as_ref().map(|(b, _)| fnv1a64(&[b])) }
    fn disk_state(d: &Disk) -> DiskState { d.as_ref().map_or(DiskState::Absent, |(b, e)| DiskState::of(b, e.clone())) }
    fn of(st: &WindowState) -> Option<Rc<Watcher>> { WATCHERS.with(|w| w.borrow().iter().filter_map(Weak::upgrade).find(|w| std::ptr::eq(w.state.as_ptr(), st))) }
    fn root_of(st: &WindowState) -> PathBuf { st.workspace.root().path().into() }
    pub fn turn_over(st: &WindowState) { if let Some(w) = of(st) { let mut q = w.q.borrow_mut(); q.bases.clear(); q.too_large.clear(); } }
    pub fn watch_outside(st: &WindowState, dirs: &BTreeSet<PathBuf>) { if let Some(w) = of(st) { w.watch_outside(dirs); } }
    pub fn watched_outside(st: &WindowState) -> Vec<PathBuf> { of(st).map_or_else(Vec::new, |w| w.q.borrow().outside.keys().cloned().collect()) }
    pub fn watched_dirs(st: &WindowState) -> Vec<PathBuf> { of(st).map_or_else(Vec::new, |w| w.q.borrow().monitors.keys().cloned().collect()) }
    pub fn is_idle(st: &WindowState) -> bool { of(st).is_none_or(|w| { let q = w.q.borrow(); !w.busy.get() && !w.debouncer.is_pending() && q.pending.is_empty() && q.outside_pending.is_empty() && q.moved.is_empty() }) }
    pub fn conflicts(st: &WindowState) -> Vec<PathBuf> { of(st).map_or_else(Vec::new, |w| w.live_conflicts().iter().map(|d| d.path().into()).collect()) }
    pub fn conflict_bar_shown(st: &WindowState) -> bool { of(st).is_some_and(|w| w.q.borrow().bar.as_ref().is_some_and(|(r, _)| r.reveals_child())) }
    pub fn resolve_conflict(st: &Rc<WindowState>, path: &Path, res: Resolution) -> impl Future<Output = Result<(), String>> + use<> { let (w, path) = (of(st), normalize(path)); async move { w.ok_or("the window has no file monitor")?.resolve(&path, res).await } }
    fn make_monitor(dir: &Path, cb: impl Fn(&gio::File, Option<&gio::File>, gio::FileMonitorEvent) + 'static) -> Option<gio::FileMonitor> { let m = gio::File::for_path(dir).monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE).inspect_err(|e| tracing::warn!("cannot watch {}: {e}", dir.display())).ok()?; m.set_rate_limit(RATE_LIMIT_MS); m.connect_changed(move |_, f, o, e| cb(f, o, e)); Some(m) }
    fn event_entries(f: &gio::File, o: Option<&gio::File>, ev: gio::FileMonitorEvent) -> Vec<(PathBuf, Option<bool>)> { use gio::FileMonitorEvent as E; let one = |mv| f.path().map(|p| (p, mv)).into_iter().collect(); match ev { E::Changed | E::ChangesDoneHint => one(None), E::Created | E::MovedIn => one(Some(true)), E::Deleted | E::MovedOut => one(Some(false)), E::Renamed | E::Moved => f.path().map(|p| (p, Some(false))).into_iter().chain(o.and_then(|x| x.path()).map(|p| (p, Some(true)))).collect(), _ => Vec::new() } }
    fn in_agent_window(st: &WindowState) -> bool { st.agent_controller().is_some_and(|c| bridge::in_agent_window(c)) }
    fn interesting(st: &WindowState, path: &Path, ev: gio::FileMonitorEvent) -> bool { use gio::FileMonitorEvent as E; if st.workspace.get(path).is_some() { return true; } let idx = || st.workspace.index.try_borrow().is_ok_and(|i| i.bibs.contains_key(path) || i.files.contains_key(path)); let dir_ev = matches!(ev, E::Created | E::MovedIn | E::Renamed | E::Deleted | E::MovedOut); in_project(st, path) && (workspace::is_source_file(path) || idx() || (dir_ev && path.extension().is_none())) }
    async fn read_disk(path: &Path) -> Option<Disk> { match workspace::load_file(path).await { Ok((b, e)) => Some(Some((b, e))), Err(e) if e.matches(gio::IOErrorEnum::NotFound) => Some(None), Err(e) => { tracing::debug!("cannot read {}: {e}", path.display()); None } } }
    fn is_hidden(root: &Path, path: &Path) -> bool { path.strip_prefix(root).is_ok_and(|r| r.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.'))) }
    fn in_project(st: &WindowState, path: &Path) -> bool { let root = root_of(st); path.starts_with(&root) && !is_hidden(&root, path) && !super::tools::output_dirs(st).iter().any(|d| path.starts_with(d)) }
    fn finish_sync(doc: &DocRef, cs: Option<String>, disk: DiskState) { doc.saver.set_loaded(cs, disk); doc.mark_saved(doc.version()); }
    fn replace_text(doc: &DocRef, text: &str, origin: Origin) -> Result<(), String> { let edits = doc.with_text(|cur| minimal_edits(cur, text)); doc.apply_edits(&edits, origin).map_err(|e| e.to_string()) }
    fn merge_edits(base: &str, ours: &str, theirs: &str) -> Option<Vec<TextEdit>> { let (mine, other) = (minimal_edits(base, ours), minimal_edits(base, theirs)); let mut out = Vec::with_capacity(other.len()); for e in &other { let (s, end) = (e.range.start, e.range.end); if mine.iter().any(|m| s <= m.range.end && m.range.start <= end) { return None; } let sh: isize = mine.iter().filter(|m| m.range.end < s).map(TextEdit::delta).sum(); out.push(TextEdit { range: s.checked_add_signed(sh)?..end.checked_add_signed(sh)?, text: e.text.clone() }); } Some(out) }
    pub fn watch_documents(st: &Rc<WindowState>) { let Some(w) = of(st) else { return }; w.q.borrow_mut().too_large.clear(); let root = root_of(st); w.watch_dir(&root); for d in st.workspace.documents() { if let Some(dir) = d.path().parent() && dir.starts_with(&root) && !is_hidden(&root, dir) { w.watch_dir(dir); } } }
}

pub fn install(state: &Rc<WindowState>) {
    let w = Rc::new(Watcher {
        state: Rc::downgrade(state),
        q: RefCell::default(),
        debouncer: Debouncer::default(),
        first_pending: Cell::default(),
        busy: Cell::default(),
        generation: Cell::default(),
        saved_hook: Cell::default(),
    });
    WATCHERS.with(|l| {
        let mut l = l.borrow_mut();
        l.retain(|x| x.strong_count() > 0);
        l.push(Rc::downgrade(&w));
    });
    w.saved_hook.set(Some(saver::connect_saved(
        weak_cb!(&w, |w, p, t| w.saved(p, t))
    )));
    state
        .window
        .connect_destroy(weak_cb!(&w, |w, _win| w.shut_down()));
    w.watch_dir(&root_of(state));
    glib::idle_add_local_once(weak_cb!(&w, |w| if w.generation.get() == 0
        && let Some(st) = w.state.upgrade()
    {
        w.generation.set(1);
        w.spawn_walk(1, root_of(&st), super::tools::output_dirs(&st), false);
    }));
    state.connect_root_changed(move |_| _ = w.start());
}

impl Watcher {
    one_liners! {
        fn saved(self: &Rc<Self>, path: &Path, text: &str) { if let Some(st) = self.state.upgrade() && st.workspace.get(path).is_some() { let mut q = self.q.borrow_mut(); if in_agent_window(&st) { q.bases.insert(path.into(), text.to_owned()); } else { q.bases.clear(); } } self.update_bar(); }
        fn start(self: &Rc<Self>) -> Option<()> { let st = self.state.upgrade()?; let gen_id = self.generation.get() + 1; self.generation.set(gen_id); for m in std::mem::take(&mut self.q.borrow_mut().monitors).into_values() { m.cancel(); } let (root, skip) = (root_of(&st), super::tools::output_dirs(&st)); self.watch_dir(&root); self.spawn_walk(gen_id, root, skip, false); Some(()) }
        fn watch_dir(self: &Rc<Self>, dir: &Path) { { let q = self.q.borrow(); if q.monitors.contains_key(dir) || q.monitors.len() >= MAX_WATCHED_DIRS { return; } } if let Some(m) = make_monitor(dir, weak_cb!(self, |w, f, o, e| _ = w.on_event(f, o, e))) { self.q.borrow_mut().monitors.insert(dir.into(), m); } }
        fn shut_down(&self) { self.generation.set(self.generation.get() + 1); self.debouncer.cancel(); let (m1, m2) = { let mut q = self.q.borrow_mut(); q.pending.clear(); q.outside_pending.clear(); q.moved.clear(); (std::mem::take(&mut q.monitors), std::mem::take(&mut q.outside)) }; for m in m1.into_values().chain(m2.into_values()) { m.cancel(); } if let Some(id) = self.saved_hook.take() { saver::disconnect_saved(id); } }
        fn schedule(self: &Rc<Self>, immediate: bool) { let first = self.first_pending.get().unwrap_or_else(Instant::now); self.first_pending.set(Some(first)); let delay = if immediate || first.elapsed() >= MAX_DELAY { self.debouncer.cancel(); Duration::ZERO } else { DEBOUNCE }; self.debouncer.trigger(delay, weak_cb!(self, |w| w.flush())); }
        fn apply_agent(&self, st: &WindowState, doc: &DocRef, txt: &str, cs: Option<String>, disk: DiskState) { review_ui::start_review(doc, false); match replace_text(doc, txt, Origin::Agent { call: 0 }) { Ok(()) => { review_ui::recompute(doc); finish_sync(doc, cs, disk); if let Some(c) = st.agent_controller() { bridge::note_file_changed(c); } } Err(e) => tracing::warn!("cannot apply the change of {}: {e}", doc.path().display()) } self.q.borrow_mut().bases.insert(doc.path().into(), txt.to_owned()); }
        fn live_conflicts(self: &Rc<Self>) -> Vec<DocRef> { let mut settled = Vec::new(); let live: Vec<_> = { let mut q = self.q.borrow_mut(); q.conflicts.retain(|c| match c.0.upgrade() { Some(d) if d.is_dirty() => true, Some(d) => { settled.push(d.path().into()); false } None => false }); q.conflicts.iter().filter_map(|c| c.0.upgrade()).collect() }; if !settled.is_empty() { self.q.borrow_mut().pending.extend(settled); self.schedule(true); } live }
        fn add_conflict(self: &Rc<Self>, doc: &DocRef) { let mut q = self.q.borrow_mut(); if q.conflicts.iter().any(|c| std::ptr::eq(c.0.as_ptr(), Rc::as_ptr(doc))) { return; } let mut sigs = SignalGroup::new(); if let Some(buf) = doc.buffer() { let weak = Rc::downgrade(self); let id = buf.connect_modified_changed(move |b| if !b.is_modified() { let w = weak.clone(); glib::idle_add_local_once(move || if let Some(w) = w.upgrade() { w.update_bar(); }); }); sigs.push(&buf, id); } q.conflicts.push((Rc::downgrade(doc), sigs)); }
        fn merge_into_unsaved(&self, doc: &DocRef, theirs: &str, cs: &Option<String>, disk: &Disk) -> bool { let Some(rec) = doc.saver.disk_hash() else { return false }; let dcs = doc.charset(); let ok = |t: &str| encoded_hash(t, dcs.as_deref()) == Some(rec); let base = self.q.borrow().bases.get(doc.path()).filter(|b| ok(b)).cloned().or_else(|| bridge::turn_start_text(self.state.upgrade()?.agent_controller()?, doc.path()).filter(|t| ok(t))); let Some(edits) = base.and_then(|b| doc.with_text(|o| merge_edits(&b, o, theirs))) else { return false }; review_ui::start_review(doc, false); if let Err(e) = doc.apply_edits(&edits, Origin::Agent { call: 0 }) { tracing::warn!("cannot merge {}: {e}", doc.path().display()); return false; } review_ui::recompute(doc); doc.saver.set_loaded(cs.clone(), disk_state(disk)); self.q.borrow_mut().bases.insert(doc.path().into(), theirs.to_owned()); true }
        fn update_bar(self: &Rc<Self>) { let Some(st) = self.state.upgrade() else { return }; let docs = self.live_conflicts(); let Some(first) = docs.first() else { if let Some((rev, _)) = self.q.borrow().bar.as_ref() { rev.set_reveal_child(false); } return; }; let (rev, label) = self.ensure_bar(&st); let name = review_ui::relative_name(&st, first.path()); let more = match docs.len() - 1 { 0 => String::new(), 1 => " (and 1 more file)".into(), n => format!(" (and {n} more files)") }; label.set_text(&format!("“{name}” was changed by another program while you have unsaved changes{more}.")); rev.set_reveal_child(true); }
    }

    fn ensure_bar(self: &Rc<Self>, st: &WindowState) -> (gtk::Revealer, gtk::Label) {
        if let Some(bar) = self.q.borrow().bar.clone() {
            return bar;
        }
        install_css_once("lemma-watcher", CSS);
        let label = set!(gtk::Label::new(None); set_xalign(0.0), set_hexpand(true), set_wrap(true));
        let row = set!(gtk::Box::new(gtk::Orientation::Horizontal, 6); add_css_class("lemma-disk-conflict"), append(&label));
        for (title, res) in [
            ("_Reload", Resolution::Reload),
            ("_Keep Mine", Resolution::KeepMine),
        ] {
            let btn = gtk::Button::with_mnemonic(title);
            btn.connect_clicked(weak_cb!(self, |w, _b| {
                if let Some(doc) = w.live_conflicts().into_iter().next() {
                    let path = doc.path().to_path_buf();
                    glib::spawn_future_local(async move {
                        if let Err(e) = w.resolve(&path, res).await
                            && let Some(s) = w.state.upgrade()
                        {
                            s.toast(&e);
                        }
                    });
                }
            }));
            row.append(&btn);
        }
        let rev = set!(gtk::Revealer::new(); set_child(Some(&row)), set_transition_type(gtk::RevealerTransitionType::SlideDown));
        if let Some(tv) = st
            .toasts
            .child()
            .and_then(|c| c.downcast::<adw::ToolbarView>().ok())
        {
            tv.add_top_bar(&rev);
        }
        let bar = (rev, label);
        self.q.borrow_mut().bar = Some(bar.clone());
        bar
    }

    fn spawn_walk(
        self: &Rc<Self>,
        gen_id: u64,
        dir: PathBuf,
        skip: Vec<PathBuf>,
        queue_files: bool,
    ) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let res = gio::spawn_blocking(move || {
                if queue_files {
                    let w = workspace::walk_project(&dir, &skip, 256, 64);
                    (w.dirs, w.files, false)
                } else {
                    let w = workspace::walk_project_dirs(&dir, &skip, MAX_WATCHED_DIRS);
                    (w.dirs, Vec::new(), w.truncated)
                }
            })
            .await;
            let (Some(w), Ok((dirs, files, trunc))) = (weak.upgrade(), res) else {
                return;
            };
            if w.generation.get() != gen_id {
                return;
            }
            for d in &dirs {
                w.watch_dir(d);
            }
            if trunc {
                tracing::info!(
                    "watching the first {MAX_WATCHED_DIRS} directories of the project only"
                );
            }
            if !files.is_empty() {
                let mut q = w.q.borrow_mut();
                for f in files {
                    if workspace::is_source_file(&f) {
                        q.pending.insert(f.clone());
                    }
                    q.moved.insert(f, true);
                }
                drop(q);
                w.schedule(false);
            }
        });
    }

    fn watch_outside(self: &Rc<Self>, dirs: &BTreeSet<PathBuf>) {
        let wanted: Vec<_> = dirs.iter().take(MAX_OUTSIDE_DIRS).cloned().collect();
        let gone: Vec<_> = {
            let mut q = self.q.borrow_mut();
            let rm: Vec<_> = q
                .outside
                .keys()
                .filter(|d| !wanted.contains(d))
                .cloned()
                .collect();
            rm.into_iter()
                .filter_map(|d| q.outside.remove(&d))
                .collect()
        };
        for m in gone {
            m.cancel();
        }
        let mut added = false;
        for dir in wanted {
            if self.q.borrow().outside.contains_key(&dir) {
                continue;
            }
            added = true;
            let (watched, weak) = (dir.clone(), Rc::downgrade(self));
            let cb = move |f: &gio::File, o: Option<&gio::File>, e: gio::FileMonitorEvent| {
                let Some(w) = weak.upgrade() else { return };
                let mut hit = false;
                for (p, _) in event_entries(f, o, e) {
                    if workspace::is_source_file(&p) || p == watched {
                        hit |= w.q.borrow_mut().outside_pending.insert(p);
                    }
                }
                if hit {
                    w.schedule(false);
                }
            };
            if let Some(m) = make_monitor(&dir, cb) {
                self.q.borrow_mut().outside.insert(dir, m);
            }
        }
        if added && dirs.len() > MAX_OUTSIDE_DIRS {
            tracing::info!(
                "{} outside dirs hold index files: watching first {MAX_OUTSIDE_DIRS}",
                dirs.len()
            );
        }
    }

    fn on_event(
        self: &Rc<Self>,
        f: &gio::File,
        o: Option<&gio::File>,
        ev: gio::FileMonitorEvent,
    ) -> Option<()> {
        use gio::FileMonitorEvent as E;
        let entries = event_entries(f, o, ev);
        (!entries.is_empty()).then_some(())?;
        let st = self.state.upgrade()?;
        if matches!(ev, E::Deleted | E::MovedOut | E::Renamed | E::Moved)
            && let Some(m) = f
                .path()
                .and_then(|old| self.q.borrow_mut().monitors.remove(&old))
        {
            m.cancel();
        }
        let mut added = false;
        let mut q = self.q.borrow_mut();
        for (p, mv) in entries {
            if let Some(ex) = mv
                && in_project(&st, &p)
            {
                q.moved.insert(p.clone(), ex);
                added = true;
            }
            if interesting(&st, &p, ev) {
                added |= q.pending.insert(p);
            }
        }
        drop(q);
        if added {
            self.schedule(false);
        }
        Some(())
    }

    fn flush(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let (paths, out, moved) = {
            let mut q = self.q.borrow_mut();
            (
                std::mem::take(&mut q.pending)
                    .into_iter()
                    .collect::<Vec<_>>(),
                std::mem::take(&mut q.outside_pending),
                std::mem::take(&mut q.moved).into_iter().collect::<Vec<_>>(),
            )
        };
        self.first_pending.set(None);
        if let Some(st) = self.state.upgrade() {
            for p in &out {
                completion::disk_changed(&st, p, false);
            }
        }
        if paths.is_empty() && moved.is_empty() {
            return;
        }
        self.busy.set(true);
        let w = self.clone();
        glib::spawn_future_local(async move {
            for p in paths {
                _ = w.process(&p).await;
            }
            if !moved.is_empty()
                && let Some(st) = w.state.upgrade()
            {
                completion::files_moved(&st, &moved);
            }
            w.busy.set(false);
            let more = {
                let q = w.q.borrow();
                !q.pending.is_empty() || !q.outside_pending.is_empty() || !q.moved.is_empty()
            };
            if more && !w.debouncer.is_pending() {
                w.schedule(false);
            }
        });
    }

    async fn process(self: &Rc<Self>, path: &Path) -> Option<()> {
        let st = self.state.upgrade()?;
        let (path, root) = (normalize(path), root_of(&st));
        path.starts_with(&root).then_some(())?;
        if !in_agent_window(&st) {
            let mut q = self.q.borrow_mut();
            q.bases.clear();
            q.too_large.clear();
        }
        if st.workspace.get(&path).is_none() {
            completion::disk_changed(&st, &path, false);
            let info = gio::File::for_path(&path)
                .query_info_future(
                    "standard::type,standard::size",
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    glib::Priority::DEFAULT,
                )
                .await;
            if info.as_ref().map(gio::FileInfo::file_type) == Ok(gio::FileType::Directory) {
                let skip = super::tools::output_dirs(&st);
                if !is_hidden(&root, &path) && !skip.iter().any(|s| path.starts_with(s)) {
                    self.watch_dir(&path);
                    self.spawn_walk(self.generation.get(), path, skip, true);
                }
                return Some(());
            }
            (workspace::is_source_file(&path) && !is_hidden(&root, &path)).then_some(())?;
            (in_agent_window(&st) || st.workspace.get(&path).is_some()).then_some(())?;
            let cap = (u64::from(st.config.agent.snapshot_cap_mib) << 20)
                .max(workspace::DEFAULT_SNAPSHOT_CAP as u64);
            if let Ok(i) = &info
                && u64::try_from(i.size()).unwrap_or(0) > cap
                && st.workspace.get(&path).is_none()
            {
                if self.q.borrow_mut().too_large.insert(path.clone()) {
                    let (rel, mb) = (review_ui::relative_name(&st, &path), cap >> 20);
                    st.toast(&format!(
                        "{rel} changed outside review: it is too large to review (over {mb} MiB)"
                    ));
                }
                return Some(());
            }
        }
        let mut disk = read_disk(&path).await?;
        for _ in 0..3 {
            let Some(doc) = st.workspace.get(&path) else {
                break;
            };
            let h = disk_hash(&disk);
            if h.is_some_and(|h| doc.is_own_write(h)) {
                break;
            }
            let again = read_disk(&path).await?;
            let stable = disk_hash(&again) == h;
            disk = again;
            if stable {
                break;
            }
        }
        if disk.is_some() {
            self.q.borrow_mut().deleted.remove(&path);
        }
        let in_turn = in_agent_window(&st);
        match st.workspace.get(&path) {
            Some(doc) => {
                completion::disk_changed(
                    &st,
                    &path,
                    disk_hash(&disk).is_some_and(|h| doc.is_own_write(h)),
                );
                self.document_changed(&st, &doc, disk, in_turn);
            }
            None if in_turn => _ = self.unloaded_changed(&st, &path, disk).await,
            None => {}
        }
        Some(())
    }

    fn document_changed(
        self: &Rc<Self>,
        st: &WindowState,
        doc: &DocRef,
        disk: Disk,
        in_turn: bool,
    ) {
        let decoded = match &disk {
            Some((b, _)) if doc.is_own_write(fnv1a64(&[b])) => return,
            Some((b, _)) => match saver::decode(b, doc.charset().as_deref()) {
                Ok(d) => Some(d),
                Err(e) => {
                    tracing::info!("{} changed on disk: {e}", doc.path().display());
                    return;
                }
            },
            None => None,
        };
        let cs = decoded
            .as_ref()
            .map_or_else(|| doc.charset(), |d| d.charset.clone());
        let txt = decoded.as_ref().map_or("", |d| d.text.as_str());
        if decoded.is_some() && doc.with_text(|t| t == txt) {
            finish_sync(doc, cs, disk_state(&disk));
            if in_turn {
                self.q
                    .borrow_mut()
                    .bases
                    .insert(doc.path().into(), txt.to_owned());
            }
            return self.update_bar();
        }
        let rel = review_ui::relative_name(st, doc.path());
        if in_turn && !doc.is_dirty() {
            self.apply_agent(st, doc, txt, cs, disk_state(&disk));
            return self.update_bar();
        }
        if in_turn && decoded.is_some() && self.merge_into_unsaved(doc, txt, &cs, &disk) {
            if let Some(c) = st.agent_controller() {
                bridge::note_file_changed(c);
            }
            return self.update_bar();
        }
        if decoded.is_none() {
            doc.saver.set_loaded(doc.charset(), DiskState::Absent);
            if let Some(buf) = doc.buffer() {
                buf.set_modified(true);
            }
            if self.q.borrow_mut().deleted.insert(doc.path().into()) {
                st.toast(&format!(
                    "{rel} was deleted by another program; saving it writes it again"
                ));
            }
            return;
        }
        if !doc.is_dirty() {
            let dec = doc
                .review
                .borrow()
                .as_ref()
                .is_some_and(|r| r.hunks().is_empty());
            if !doc.is_open() && (dec || doc.review.borrow().is_none()) {
                if dec {
                    review_ui::drop_review(doc);
                }
                st.workspace.release(doc);
                return;
            }
            let origin = if dec { Origin::User } else { Origin::Reload };
            match replace_text(doc, txt, origin) {
                Ok(()) => finish_sync(doc, cs, disk_state(&disk)),
                Err(e) => st.toast(&format!("Cannot reload {rel}: {e}")),
            }
            return;
        }
        self.add_conflict(doc);
        self.update_bar();
    }

    async fn unloaded_changed(
        self: &Rc<Self>,
        st: &Rc<WindowState>,
        path: &Path,
        disk: Disk,
    ) -> Option<()> {
        let ctrl = st.agent_controller()?.clone();
        let rel = review_ui::relative_name(st, path);
        let decoded = match &disk {
            Some((b, _)) => match saver::decode(b, None) {
                Ok(d) => Some(d),
                Err(e) => {
                    tracing::info!("{rel} changed during the turn: {e}");
                    return Some(());
                }
            },
            None => None,
        };
        let snap = bridge::turn_snapshot(&ctrl);
        let (base, new_file) = match bridge::turn_start_text(&ctrl, path) {
            Some(t) => (Some(t), false),
            None if snap
                .as_ref()
                .is_some_and(|s| s.complete && !s.existed.contains(path)) =>
            {
                (Some(String::new()), true)
            }
            None => {
                let (root, r) = (root_of(st), rel.clone());
                let git = gio::spawn_blocking(move || {
                    saver::decode(&crate::git_gutter::head_bytes(&root, &r)?, None)
                        .ok()
                        .map(|d| d.text)
                })
                .await
                .ok()
                .flatten();
                (git, false)
            }
        };
        let Some(base) = base else {
            if decoded.is_some() {
                st.toast(&format!("{rel} changed outside review"));
            }
            return Some(());
        };
        let txt = decoded.as_ref().map_or("", |d| d.text.as_str());
        if (decoded.is_none() && new_file) || base == txt {
            return Some(());
        }
        if let Some(doc) = st.workspace.get(path) {
            self.document_changed(st, &doc, disk, true);
            return Some(());
        }
        let cs = decoded.as_ref().and_then(|d| d.charset.clone());
        let doc = st.workspace.insert_closed(path, base);
        doc.saver.set_loaded(cs.clone(), DiskState::Unknown);
        review_ui::start_review(&doc, new_file);
        self.apply_agent(st, &doc, txt, cs, disk_state(&disk));
        Some(())
    }

    async fn resolve(self: &Rc<Self>, path: &Path, res: Resolution) -> Result<(), String> {
        let doc = self
            .live_conflicts()
            .into_iter()
            .find(|d| d.path() == path)
            .ok_or_else(|| format!("{} has no conflict", path.display()))?;
        self.q
            .borrow_mut()
            .conflicts
            .retain(|c| !std::ptr::eq(c.0.as_ptr(), Rc::as_ptr(&doc)));
        let name = doc.display_name();
        let disk = match workspace::load_file(doc.path()).await {
            Ok((b, e)) => Ok(Some((b, e))),
            Err(e) if e.matches(gio::IOErrorEnum::NotFound) => Ok(None),
            Err(e) => Err(format!("cannot read {name}: {}", e.message())),
        };
        let out = match (res, disk) {
            (_, Err(e)) => Err(e),
            (Resolution::KeepMine, Ok(d)) => {
                doc.saver.set_loaded(doc.charset(), disk_state(&d));
                Ok(())
            }
            (Resolution::Reload, Ok(None)) => Err(format!("{name} no longer exists")),
            (Resolution::Reload, Ok(Some((b, e)))) => {
                let d = saver::decode(&b, doc.charset().as_deref())
                    .map_err(|x| format!("cannot read {name}: {x}"))?;
                replace_text(&doc, &d.text, Origin::Reload)
                    .map_err(|x| format!("cannot reload {name}: {x}"))?;
                finish_sync(&doc, d.charset, DiskState::of(&b, e));
                Ok(())
            }
        };
        self.update_bar();
        out
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.shut_down();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[rustfmt::skip]
    fn three_way_merges_and_hashes() {
        let merged = |base, ours: &str, theirs| { let edits = merge_edits(base, ours, theirs)?; let mut t = ours.to_owned(); lemma_core::apply_all(&mut t, &edits); Some(t) };
        let b = "alpha\nbeta\ngamma\n";
        assert_eq!(merged(b, "USER alpha\nbeta\ngamma\n", "alpha\nbeta\nGAMMA\ndelta\n").as_deref(), Some("USER alpha\nbeta\nGAMMA\ndelta\n"));
        assert_eq!(merged(b, "alpha\nbeta\ngamma!\n", "ALPHA\nbeta\ngamma\n").as_deref(), Some("ALPHA\nbeta\ngamma!\n"));
        assert_eq!(merged(b, "x\n", b).as_deref(), Some("x\n"));
        assert_eq!((merged(b, "alpha\nBETA\ngamma\n", "alpha\nbeta!\ngamma\n"), merged(b, "alpha\nbeta typed\ngamma\n", "")), (None, None));
        assert_eq!(encoded_hash("café", None), Some(fnv1a64(&["café".as_bytes()])));
        assert_eq!(encoded_hash("café", Some("ISO-8859-15")), Some(fnv1a64(&[b"caf\xe9".as_slice()])));
    }
}
