//! Content-addressed local history (`history_dir/<hash>/objects` + `index.jsonl`).

use crate::document::DocRef;
use crate::fsutil::{path_hash, unix_now, write_atomic};
use crate::hooks::HookId;
use crate::ui::add_action;
use crate::window::WindowState;
use crate::workspace::{TurnSnapshot, normalize};
use crate::{review_ui, weak_cb};
use adw::prelude::*;
use lemma_core::{Origin, fnv1a64};
use lemma_review::minimal_edits;
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    future::Future,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

macro_rules! def_types { ($($it:item)*) => { $($it)* }; }
macro_rules! one_liners { ($($it:item)*) => { $($it)* }; }
macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

pub const RESTORE_NAME: &str = "Restore from History";
const INDEX: &str = "index.jsonl";
const OBJECTS: &str = "objects";
const LOCK: &str = "index.lock";
const LOCK_WAIT: Duration = Duration::from_secs(5);
const CLOSE_WAIT: Duration = Duration::from_secs(2);
const ORPHAN_AGE: Duration = Duration::from_secs(3600);

def_types! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum HistoryReason { Save, Turn(u32), TurnAfter(u32), Accept, Reject }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct HistoryEntry { pub path: PathBuf, pub hash: u64, pub unix: u64, pub reason: HistoryReason, pub group: Option<u64> }
    #[derive(Serialize, Deserialize)]
    struct IndexLine { path: PathBuf, hash: String, unix: u64, reason: String, #[serde(default, skip_serializing_if = "Option::is_none")] group: Option<u64> }
    type Pending = (PathBuf, String, HistoryReason, u64, Option<u64>);
    type Newest = HashMap<PathBuf, (u64, HistoryReason)>;
    type CloseDl = Mutex<Option<Instant>>;
    type Task = Box<dyn FnOnce(&mut Newest, &CloseDl) + Send>;
    #[derive(Default)]
    struct Store {
        state: Weak<WindowState>, dir: RefCell<Option<PathBuf>>, last_save: RefCell<HashMap<PathBuf, Instant>>,
        min_iv: Cell<Option<Duration>>, waiting: RefCell<HashMap<PathBuf, (String, glib::SourceId)>>,
        sweep_idle: RefCell<Option<glib::SourceId>>, worker: RefCell<Option<mpsc::Sender<Task>>>,
        close_deadline: Arc<CloseDl>, saved_hook: Cell<Option<HookId>>,
    }
    #[allow(dead_code)]
    struct IndexLock(Option<std::fs::File>);
}

impl HistoryReason {
    one_liners! {
        pub fn as_index_str(self) -> String { match self { Self::Save => "save".into(), Self::Turn(n) => format!("turn:{n}"), Self::TurnAfter(n) => format!("turn_after:{n}"), Self::Accept => "accept".into(), Self::Reject => "reject".into() } }
        pub fn from_index_str(s: &str) -> Option<Self> { match s { "save" => Some(Self::Save), "accept" => Some(Self::Accept), "reject" => Some(Self::Reject), _ => s.strip_prefix("turn_after:").and_then(|n| n.parse().ok().map(Self::TurnAfter)).or_else(|| s.strip_prefix("turn:")?.parse().ok().map(Self::Turn)) } }
        pub fn label(self) -> String { match self { Self::Save => "Saved".into(), Self::Turn(n) => format!("Before agent turn {n}"), Self::TurnAfter(n) => format!("After agent turn {n}"), Self::Accept => "Accepted changes".into(), Self::Reject => "Before a reject".into() } }
        fn is_milestone(self) -> bool { matches!(self, Self::TurnAfter(_) | Self::Accept | Self::Reject) }
    }
}

impl IndexLine {
    one_liners! {
        fn entry(&self) -> Option<HistoryEntry> { Some(HistoryEntry { path: self.path.clone(), hash: u64::from_str_radix(&self.hash, 16).ok()?, unix: self.unix, reason: HistoryReason::from_index_str(&self.reason)?, group: self.group }) }
    }
}

thread_local! {
    static STORES: RefCell<Vec<Weak<Store>>> = const { RefCell::new(Vec::new()) };
}

one_liners! {
    fn close_dl(m: &CloseDl) -> Option<Instant> { *m.lock().unwrap_or_else(|e| e.into_inner()) }
    fn store_of(st: &WindowState) -> Option<Rc<Store>> { STORES.with(|s| s.borrow().iter().filter_map(Weak::upgrade).find(|s| std::ptr::eq(s.state.as_ptr(), st))) }
    fn next_group(unix: u64) -> u64 { static SEQ: AtomicU64 = AtomicU64::new(1); (unix << 16) | (SEQ.fetch_add(1, Ordering::Relaxed) & 0xffff) }
    pub fn project_dir(history_dir: &Path, root: &Path) -> PathBuf { history_dir.join(path_hash(root)) }
    pub fn all_entries(st: &Rc<WindowState>) -> impl Future<Output = Vec<HistoryEntry>> + use<> { query(st, None) }
    pub fn entries(st: &Rc<WindowState>, p: &Path) -> impl Future<Output = Vec<HistoryEntry>> + use<> { query(st, Some(normalize(p))) }
    pub fn load(st: &Rc<WindowState>, e: &HistoryEntry) -> impl Future<Output = Result<String, String>> + use<> { let (dir, hash) = (store_of(st).and_then(|s| s.dir.borrow().clone()), e.hash); async move { let dir = dir.ok_or("local history is not available (no home directory)")?; gio::spawn_blocking(move || read_object(&dir, hash)).await.map_err(|_| "reading the snapshot failed".to_owned())? } }
    pub fn text_with_hash(st: &WindowState, hash: u64) -> impl Future<Output = Option<String>> + use<> { let dir = store_of(st).and_then(|s| s.dir.borrow().clone()); async move { let dir = dir?; gio::spawn_blocking(move || read_object(&dir, hash).ok()).await.ok().flatten() } }
    pub fn record(st: &Rc<WindowState>, path: &Path, text: &str, reason: HistoryReason) { if let Some(s) = store_of(st) { _ = s.enqueue(vec![(normalize(path), text.to_owned(), reason, unix_now(), None)]); } }
    pub fn record_batch(st: &Rc<WindowState>, files: Vec<(PathBuf, String)>, reason: HistoryReason) { let Some(s) = store_of(st) else { return }; let (root, u) = (st.workspace.root().path().to_path_buf(), unix_now()); let g = (files.len() > 1 || reason.is_milestone()).then(|| next_group(u)); _ = s.enqueue(files.into_iter().map(|(p, t)| (normalize(&p), t)).filter(|(p, _)| p.starts_with(&root)).map(|(p, t)| (p, t, reason, u, g)).collect()); }
    pub fn record_turn(st: &Rc<WindowState>, turn: u32, snap: &TurnSnapshot) { let Some(s) = store_of(st) else { return }; let (root, u, r) = (st.workspace.root().path().to_path_buf(), unix_now(), HistoryReason::Turn(turn)); let g = Some(next_group(u)); let mut list: Vec<Pending> = st.workspace.documents().into_iter().filter(|d| d.path().starts_with(&root)).map(|d| (d.path().into(), d.text(), r, u, g)).collect(); list.extend(snap.files.iter().map(|(p, t)| (p.clone(), t.clone(), r, u, g))); _ = s.enqueue(list); }
    pub fn record_turn_end(st: &Rc<WindowState>, turn: u32) { let files: Vec<_> = review_ui::reviewed_documents(&st.workspace).into_iter().map(|d| (d.path().into(), d.text())).collect(); if !files.is_empty() { record_batch(st, files, HistoryReason::TurnAfter(turn)); } }
    pub fn set_min_interval(st: &WindowState, d: Duration) { if let Some(s) = store_of(st) { s.min_iv.set(Some(d)); } }
    pub fn write_waiting(st: &Rc<WindowState>) { if let Some(s) = store_of(st) { s.write_waiting(); } }
    pub fn close(st: &Rc<WindowState>) { if let Some(s) = store_of(st) { s.close(); } }
    fn query(st: &Rc<WindowState>, path: Option<PathBuf>) -> impl Future<Output = Vec<HistoryEntry>> + use<> { let store = store_of(st); async move { let Some(s) = store else { return Vec::new() }; let Some(dir) = s.dir.borrow().clone() else { return Vec::new() }; let (tx, rx) = async_channel::bounded(1); s.send(move |_, _| _ = tx.try_send(read_entries(&dir, path.as_deref()))); rx.recv().await.unwrap_or_default() } }
    pub fn flush(st: &Rc<WindowState>) -> impl Future<Output = ()> + use<> { let store = store_of(st); if let Some(s) = &store && let Some(id) = s.sweep_idle.take() { id.remove(); _ = s.sweep_once(); } async move { let Some(s) = store else { return }; let (tx, rx) = async_channel::bounded(1); s.send(move |_, _| _ = tx.try_send(())); let _ = rx.recv().await; } }
    fn object_path(dir: &Path, hash: u64, compressed: bool) -> PathBuf { dir.join(OBJECTS).join(format!("{hash:016x}{}", if compressed { ".zst" } else { "" })) }
    fn read_index(dir: &Path) -> std::io::Result<Vec<IndexLine>> { let bytes = match std::fs::read(dir.join(INDEX)) { Ok(b) => b, Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()), Err(e) => return Err(e) }; Ok(String::from_utf8_lossy(&bytes).lines().filter_map(|l| serde_json::from_str::<IndexLine>(l).ok()).filter(|l| l.entry().is_some()).collect()) }
    fn read_entries(dir: &Path, path: Option<&Path>) -> Vec<HistoryEntry> { let mut list: Vec<_> = read_index(dir).unwrap_or_default().iter().filter_map(IndexLine::entry).filter(|e| path.is_none_or(|p| e.path == p)).collect(); list.reverse(); list.sort_by_key(|e| std::cmp::Reverse(e.unix)); list }
    fn format_time(unix: u64) -> String { i64::try_from(unix).ok().and_then(|u| glib::DateTime::from_unix_local(u).ok()).and_then(|t| t.format("%e %b %Y, %H:%M:%S").ok()).map_or_else(|| unix.to_string(), |s| s.trim().to_owned()) }
    fn try_lock(file: &std::fs::File) -> Result<(), std::fs::TryLockError> { #[cfg(test)] if tests::UNSUPPORTED_LOCKS.get() { return Err(std::fs::TryLockError::Error(tests::no_locks_error())); } file.try_lock() }
    fn open_dir(dir: &Path, mb: u64, ma: u64, now: u64, cl: Option<&CloseDl>) -> Result<Newest, String> { if !dir.exists() { return Ok(HashMap::new()); } let _lock = lock_index_until(dir, Instant::now() + LOCK_WAIT, cl)?; collect(dir, mb, ma, now) }
    fn is_same_file(file: &std::fs::File, path: &Path) -> bool { let Ok(now) = std::fs::metadata(path) else { return false }; #[cfg(unix)] { use std::os::unix::fs::MetadataExt as _; file.metadata().is_ok_and(|m| (m.dev(), m.ino()) == (now.dev(), now.ino())) } #[cfg(not(unix))] { let _ = (file, now); true } }
    fn read_object(dir: &Path, hash: u64) -> Result<String, String> { let bytes = match std::fs::read(object_path(dir, hash, true)) { Ok(z) => { let mut dec = ruzstd::decoding::StreamingDecoder::new(z.as_slice()).map_err(|e| format!("the snapshot is damaged: {e}"))?; let mut out = Vec::new(); dec.read_to_end(&mut out).map_err(|e| format!("the snapshot is damaged: {e}"))?; out } Err(_) => std::fs::read(object_path(dir, hash, false)).map_err(|e| format!("the snapshot is missing: {e}"))? }; if fnv1a64(&[&bytes]) != hash { return Err("the snapshot is damaged (its hash does not match)".into()); } String::from_utf8(bytes).map_err(|_| "the snapshot is damaged (not UTF-8)".into()) }
}

pub fn install(state: &Rc<WindowState>) {
    let store = Rc::new(Store {
        state: Rc::downgrade(state),
        ..Default::default()
    });
    STORES.with(|s| {
        let mut l = s.borrow_mut();
        l.retain(|w| w.strong_count() > 0);
        l.push(Rc::downgrade(&store));
    });
    let h = crate::saver::connect_saved(weak_cb!(&store, |s, p, t| _ = s.saved(p, t)));
    store.saved_hook.set(Some(h));
    state
        .window
        .connect_destroy(weak_cb!(&store, |s, _w| s.close()));
    add_action(
        &state.window,
        "history-restore",
        weak_cb!(state, |st| _ =
            glib::spawn_future_local(show_restore_dialog(st))),
    );
    state
        .header
        .menu_files
        .append(Some("Restore from _History…"), Some("win.history-restore"));
    _ = store.open();
    let weak = Rc::downgrade(&store);
    let id = glib::idle_add_local_full(glib::Priority::LOW, move || {
        if let Some(s) = weak.upgrade() {
            s.sweep_idle.take();
            _ = s.sweep_once();
        }
        glib::ControlFlow::Break
    });
    store.sweep_idle.replace(Some(id));
    state.connect_root_changed(move |_| _ = store.open());
}

pub fn restore(
    st: &Rc<WindowState>,
    doc: &DocRef,
    e: &HistoryEntry,
) -> impl Future<Output = Result<usize, String>> + use<> {
    let (text, st, doc) = (load(st, e), st.clone(), doc.clone());
    async move {
        let old = text.await?;
        let edits = doc.with_text(|cur| minimal_edits(cur, &old));
        if edits.is_empty() {
            return Ok(review_ui::hunk_count(&doc));
        }
        review_ui::start_review(&doc, false);
        let turn = review_ui::begin_named_change(&st, RESTORE_NAME);
        let name = doc.display_name();
        review_ui::in_turn(&doc, turn, || {
            doc.apply_edits(&edits, Origin::Agent { call: 0 })
        })
        .map_err(|err| format!("cannot restore {name}: {err}"))?;
        review_ui::recompute(&doc);
        doc.save()
            .await
            .map_err(|err| format!("restored, but saving {name} failed: {err}"))?;
        Ok(review_ui::hunk_count(&doc))
    }
}

impl Store {
    one_liners! {
        fn enabled(&self) -> bool { self.dir.borrow().is_some() && self.state.upgrade().is_some_and(|s| s.config.history.enabled) }
        fn enqueue(&self, entries: Vec<Pending>) -> Option<()> { (!entries.is_empty() && self.enabled()).then_some(())?; let dir = self.dir.borrow().clone()?; self.send(move |newest, dl| if let Err(e) = write_entries_until(&dir, entries, newest, close_dl(dl), Some(dl)) { tracing::warn!("local history: {e}"); }); Some(()) }
        fn write_save(&self, path: &Path, text: String) { self.last_save.borrow_mut().insert(path.into(), Instant::now()); _ = self.enqueue(vec![(path.into(), text, HistoryReason::Save, unix_now(), None)]); }
        fn write_waiting(&self) { for (p, (t, id)) in std::mem::take(&mut *self.waiting.borrow_mut()) { id.remove(); self.write_save(&p, t); } }
        fn sweep_once(&self) -> Option<()> { thread_local! { static SWEPT: RefCell<HashSet<PathBuf>> = RefCell::default(); } let st = self.state.upgrade()?; let c = &st.config.history; let (paths, cur) = (st.paths.as_ref()?, self.dir.borrow().clone()?); let hdir = paths.history_dir(); (c.enabled && SWEPT.with(|s| s.borrow_mut().insert(hdir.clone()))).then_some(())?; let (mb, ma) = (u64::from(c.max_mib) << 20, u64::from(c.max_days) * 86_400); self.send(move |_, dl| if close_dl(dl).is_none() { sweep(&hdir, &cur, mb, ma, unix_now(), Some(dl)); }); Some(()) }
        fn send(&self, f: impl FnOnce(&mut Newest, &CloseDl) + Send + 'static) { let mut slot = self.worker.borrow_mut(); let tx = slot.get_or_insert_with(|| { let (tx, rx) = mpsc::channel::<Task>(); let dl = self.close_deadline.clone(); let _ = std::thread::Builder::new().name("lemma-history".into()).spawn(move || { let mut newest = HashMap::new(); while let Ok(job) = rx.recv() { job(&mut newest, &dl); } }); tx }); let _ = tx.send(Box::new(f)); }
        fn close(&self) {
            if let Some(id) = self.sweep_idle.take() { id.remove(); }
            if let Some(id) = self.saved_hook.take() { crate::saver::disconnect_saved(id); }
            let dl = Instant::now() + CLOSE_WAIT;
            *self.close_deadline.lock().unwrap_or_else(|e| e.into_inner()) = Some(dl);
            self.write_waiting();
            if self.worker.borrow().is_some() { let (tx, rx) = mpsc::sync_channel(1); self.send(move |_, _| _ = tx.send(())); self.worker.take(); let _ = rx.recv_timeout(dl.saturating_duration_since(Instant::now())); }
        }
    }

    fn open(&self) -> Option<()> {
        let st = self.state.upgrade()?;
        self.write_waiting();
        let root_ref = st.workspace.root();
        let dir = st
            .paths
            .as_ref()
            .map(|p| project_dir(&p.history_dir(), root_ref.path()));
        drop(root_ref);
        self.dir.replace(dir.clone());
        self.last_save.borrow_mut().clear();
        let c = &st.config.history;
        let d = dir.filter(|_| c.enabled)?;
        let (mb, ma) = (u64::from(c.max_mib) << 20, u64::from(c.max_days) * 86_400);
        self.send(move |newest, dl| {
            newest.clear();
            if close_dl(dl).is_some() {
                return;
            }
            match open_dir(&d, mb, ma, unix_now(), Some(dl)) {
                Ok(n) => *newest = n,
                Err(e) => tracing::warn!("local history: {e}"),
            }
        });
        Some(())
    }

    fn saved(self: &Rc<Self>, path: &Path, text: &str) -> Option<()> {
        let st = self.state.upgrade()?;
        let ok = self.enabled()
            && path.starts_with(st.workspace.root().path())
            && st.workspace.get(path).is_some();
        ok.then_some(())?;
        let now = Instant::now();
        let iv = self
            .min_iv
            .get()
            .unwrap_or_else(|| Duration::from_secs(u64::from(st.config.history.min_interval_s)));
        if let Some(last) = self.last_save.borrow().get(path).copied()
            && now.saturating_duration_since(last) < iv
        {
            let mut w = self.waiting.borrow_mut();
            if let Some((t, _)) = w.get_mut(path) {
                *t = text.to_owned();
                return Some(());
            }
            let delay = iv.saturating_sub(now.saturating_duration_since(last));
            let (weak, key) = (Rc::downgrade(self), path.to_path_buf());
            let id = glib::timeout_add_local_once(delay, move || {
                if let Some(s) = weak.upgrade()
                    && let Some((t, _)) = s.waiting.borrow_mut().remove(&key)
                {
                    s.write_save(&key, t);
                }
            });
            w.insert(path.into(), (text.to_owned(), id));
            return Some(());
        }
        if let Some((_, id)) = self.waiting.borrow_mut().remove(path) {
            id.remove();
        }
        self.write_save(path, text.to_owned());
        Some(())
    }
}

fn lock_index_until(dir: &Path, dl: Instant, cl: Option<&CloseDl>) -> Result<IndexLock, String> {
    let path = dir.join(LOCK);
    let eff = || cl.and_then(close_dl).map_or(dl, |c| dl.min(c));
    loop {
        super::tools::create_private_dir(dir)?;
        let file = loop {
            match crate::fsutil::private_file_options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
            {
                Ok(f) => break f,
                Err(e)
                    if cfg!(windows)
                        && e.kind() == std::io::ErrorKind::PermissionDenied
                        && Instant::now() < eff() =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
            }
        };
        loop {
            match try_lock(&file) {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < eff() => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(format!(
                        "{} is held by another Lemma; nothing was written",
                        path.display()
                    ));
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    static TOLD: AtomicBool = AtomicBool::new(false);
                    if !TOLD.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            "local history: cannot lock {} ({e}); writing without the lock",
                            path.display()
                        );
                    }
                    return Ok(IndexLock(None));
                }
            }
        }
        if is_same_file(&file, &path) {
            return Ok(IndexLock(Some(file)));
        }
    }
}

fn write_entries_until(
    dir: &Path,
    entries: Vec<Pending>,
    newest: &mut Newest,
    dl: Option<Instant>,
    cl: Option<&CloseDl>,
) -> Result<usize, String> {
    let _lock = lock_index_until(dir, dl.unwrap_or_else(|| Instant::now() + LOCK_WAIT), cl)?;
    let objs = dir.join(OBJECTS);
    crate::fsutil::private_dir_builder()
        .create(&objs)
        .map_err(|e| format!("cannot create {}: {e}", objs.display()))?;
    let (mut lines, mut written, mut left) = (String::new(), 0usize, 0usize);
    for (path, text, reason, unix, group) in entries {
        let stop = dl.or_else(|| cl.and_then(close_dl));
        if stop.is_some_and(|d| Instant::now() >= d) {
            left += 1;
            continue;
        }
        let hash = fnv1a64(&[text.as_bytes()]);
        if let Some(&(ph, pr)) = newest.get(&path)
            && ph == hash
            && (!reason.is_milestone() || pr == reason)
        {
            continue;
        }
        if !object_path(dir, hash, true).exists() && !object_path(dir, hash, false).exists() {
            let z = ruzstd::encoding::compress_to_vec(
                text.as_bytes(),
                ruzstd::encoding::CompressionLevel::Fastest,
            );
            let (op, b) = if z.len() < text.len() {
                (object_path(dir, hash, true), z.as_slice())
            } else {
                (object_path(dir, hash, false), text.as_bytes())
            };
            write_atomic(&op, b).map_err(|e| format!("cannot write {}: {e}", op.display()))?;
        }
        let il = IndexLine {
            path: path.clone(),
            hash: format!("{hash:016x}"),
            unix,
            reason: reason.as_index_str(),
            group,
        };
        let Ok(json) = serde_json::to_string(&il) else {
            continue;
        };
        lines.push_str(&json);
        lines.push('\n');
        newest.insert(path, (hash, reason));
        written += 1;
    }
    if left > 0 {
        tracing::warn!("local history: {left} snapshots not written before the window closed");
    }
    if !lines.is_empty() {
        let mut f = crate::fsutil::private_file_options()
            .create(true)
            .append(true)
            .read(true)
            .open(dir.join(INDEX))
            .map_err(|e| format!("cannot write the history index: {e}"))?;
        (|| -> std::io::Result<()> {
            if f.metadata()?.len() > 0 {
                f.seek(SeekFrom::End(-1))?;
                let mut b = [0];
                f.read_exact(&mut b)?;
                if b[0] != b'\n' {
                    lines.insert(0, '\n');
                }
            }
            f.write_all(lines.as_bytes())
        })()
        .map_err(|e| format!("cannot write the history index: {e}"))?;
    }
    Ok(written)
}

fn collect(dir: &Path, max_bytes: u64, max_age: u64, now: u64) -> Result<Newest, String> {
    let lines =
        read_index(dir).map_err(|e| format!("cannot read the index of {}: {e}", dir.display()))?;
    let total_lines = lines.len();
    let indexed: HashSet<String> = lines.iter().map(|l| l.hash.clone()).collect();
    let mut keep: Vec<_> = lines
        .into_iter()
        .filter(|l| l.unix.saturating_add(max_age) >= now)
        .collect();
    keep.sort_by_key(|l| l.unix);
    let mut refs: HashMap<String, usize> = HashMap::new();
    for l in &keep {
        *refs.entry(l.hash.clone()).or_default() += 1;
    }
    let sizes: HashMap<String, u64> = refs
        .keys()
        .map(|h| {
            let m = u64::from_str_radix(h, 16).ok().and_then(|v| {
                [true, false]
                    .iter()
                    .find_map(|&c| std::fs::metadata(object_path(dir, v, c)).ok())
            });
            (h.clone(), m.map_or(0, |m| m.len()))
        })
        .collect();
    let (mut total, mut drop_n) = (sizes.values().sum::<u64>(), 0);
    while total > max_bytes && drop_n < keep.len() {
        let h = &keep[drop_n].hash;
        let c = refs.get_mut(h).expect("counted");
        *c -= 1;
        if *c == 0 {
            total = total.saturating_sub(sizes.get(h).copied().unwrap_or(0));
        }
        drop_n += 1;
    }
    keep.drain(..drop_n);
    if keep.len() != total_lines {
        let mut text = String::new();
        for l in &keep {
            if let Ok(j) = serde_json::to_string(l) {
                text.push_str(&j);
                text.push('\n');
            }
        }
        write_atomic(&dir.join(INDEX), text.as_bytes())
            .map_err(|e| format!("cannot rewrite the history index: {e}"))?;
    }
    let kept: HashSet<&str> = keep.iter().map(|l| l.hash.as_str()).collect();
    if let Ok(objs) = std::fs::read_dir(dir.join(OBJECTS)) {
        for obj in objs.flatten() {
            let name = obj.file_name().to_string_lossy().into_owned();
            let h = name.strip_suffix(".zst").unwrap_or(&name);
            if kept.contains(h) {
                continue;
            }
            let old = obj
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|a| a > ORPHAN_AGE));
            if old || indexed.contains(h) {
                let _ = std::fs::remove_file(obj.path());
            }
        }
    }
    Ok(keep
        .into_iter()
        .filter_map(|l| l.entry())
        .map(|e| (e.path, (e.hash, e.reason)))
        .collect())
}

fn sweep(hdir: &Path, cur: &Path, mb: u64, ma: u64, now: u64, cl: Option<&CloseDl>) {
    let Ok(dirs) = std::fs::read_dir(hdir) else {
        return;
    };
    for d in dirs.flatten() {
        if cl.and_then(close_dl).is_some() {
            return;
        }
        let p = d.path();
        let ok = d
            .file_name()
            .to_str()
            .is_some_and(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit()));
        if !ok || p == cur || !d.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(lock) = lock_index_until(&p, Instant::now() + LOCK_WAIT, cl)
            .inspect_err(|e| tracing::warn!("local history: {e}"))
        else {
            continue;
        };
        if let Err(e) = collect(&p, mb, ma, now) {
            tracing::warn!("local history: {e}");
            continue;
        }
        let empty = !std::fs::metadata(p.join(INDEX)).is_ok_and(|m| m.len() > 0);
        let no_obj = !std::fs::read_dir(p.join(OBJECTS)).is_ok_and(|mut o| o.next().is_some());
        if empty && no_obj {
            let _ = std::fs::remove_file(p.join(INDEX));
            let _ = std::fs::remove_dir(p.join(OBJECTS));
            let _ = std::fs::remove_file(p.join(LOCK));
            drop(lock);
            if std::fs::remove_dir(&p).is_ok() {
                tracing::info!("local history: removed the empty {}", p.display());
            }
        }
    }
}

async fn show_restore_dialog(state: Rc<WindowState>) {
    let Some(ed) = state.active_editor() else {
        return state.toast("Open a document to restore it from its history");
    };
    let doc = ed.document().clone();
    if store_of(&state).is_none_or(|s| s.dir.borrow().is_none()) {
        return state.toast("Local history is not available (no home directory)");
    }
    let (list, name) = (entries(&state, doc.path()).await, doc.display_name());
    let dlg = set!(adw::Dialog::new(); set_title(&format!("Restore {name}")), set_content_width(460), set_content_height(520));
    let tv = set!(adw::ToolbarView::new(); add_top_bar(&adw::HeaderBar::new()));
    if list.is_empty() {
        let desc = format!(
            "Lemma keeps a copy of {} when it is saved and before every agent turn.",
            glib::markup_escape_text(&name)
        );
        tv.set_content(Some(
            &set!(adw::StatusPage::new(); set_icon_name(Some("document-open-recent-symbolic")), set_title("No History Yet"), set_description(Some(&desc))),
        ));
    } else {
        let rows = set!(gtk::ListBox::new(); set_selection_mode(gtk::SelectionMode::None), add_css_class("boxed-list"));
        for entry in list {
            let row = set!(adw::ActionRow::new(); set_use_markup(false), set_title(&format_time(entry.unix)), set_subtitle(&entry.reason.label()), set_activatable(true));
            let (st, d, dlg_w) = (Rc::downgrade(&state), Rc::downgrade(&doc), dlg.downgrade());
            row.connect_activated(move |_| {
                let (Some(st), Some(d)) = (st.upgrade(), d.upgrade()) else {
                    return;
                };
                if let Some(w) = dlg_w.upgrade() {
                    w.close();
                }
                let e = entry.clone();
                glib::spawn_future_local(async move {
                    let (t, dn) = (format_time(e.unix), d.display_name());
                    let msg = match restore(&st, &d, &e).await {
                        Ok(0) => format!("{dn} already has the text of {t}"),
                        Ok(_) => format!("Restored {dn} from {t}: review the changes"),
                        Err(err) => err,
                    };
                    st.toast(&msg);
                });
            });
            rows.append(&row);
        }
        let clamp = set!(adw::Clamp::new(); set_child(Some(&rows)), set_margin_top(12), set_margin_bottom(12), set_margin_start(12), set_margin_end(12));
        tv.set_content(Some(
            &set!(gtk::ScrolledWindow::new(); set_child(Some(&clamp)), set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true)),
        ));
    }
    dlg.set_child(Some(&tv));
    dlg.present(Some(&state.window));
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! { pub(super) static UNSUPPORTED_LOCKS: Cell<bool> = const { Cell::new(false) }; }
    pub(super) fn no_locks_error() -> std::io::Error {
        #[cfg(unix)]
        {
            std::io::Error::from_raw_os_error(libc::ENOLCK)
        }
        #[cfg(not(unix))]
        {
            std::io::ErrorKind::Unsupported.into()
        }
    }

    #[test]
    #[rustfmt::skip]
    fn core_gc_sweep_locks_and_concurrency() {
        use HistoryReason as R;
        let tmp = |n| { let d = crate::fsutil::private_temp_dir(&format!("lemma-hist-{n}-")).unwrap(); std::fs::create_dir_all(&d).unwrap(); d };
        let p = |path: &str, t: &str, u| (path.into(), t.into(), R::Save, u, None);
        let wok = |d: &Path, e| write_entries_until(d, e, &mut HashMap::new(), None, None).unwrap();
        for r in [R::Save, R::Accept, R::Reject, R::Turn(17), R::TurnAfter(17)] { assert_eq!(R::from_index_str(&r.as_index_str()), Some(r)); }
        for s in ["turn:x", "turn_after:x", "other"] { assert!(R::from_index_str(s).is_none()); }
        let (d, big) = (tmp("core"), "\\section{A}\n".repeat(200));
        assert_eq!(wok(&d, vec![p("/p/a.tex", &big, 10), p("/p/a.tex", &big, 11), p("/p/b.tex", "x", 12), p("/p/a.tex", "short", 13)]), 3);
        let (hb, hx) = (fnv1a64(&[big.as_bytes()]), fnv1a64(&[b"x"]));
        assert!(object_path(&d, hb, true).exists() && object_path(&d, hx, false).exists() && read_object(&d, hb).unwrap() == big && read_object(&d, hx).unwrap() == "x");
        let ts = |d: &Path, f: &str| read_entries(d, Some(Path::new(f))).iter().map(|e| e.unix).collect::<Vec<_>>();
        assert_eq!(ts(&d, "/p/a.tex"), [13, 10]);
        std::fs::write(object_path(&d, hx, false), "y").unwrap();
        assert!(read_object(&d, hx).unwrap_err().contains("damaged") && read_object(&d, 42).unwrap_err().contains("missing"));
        let _ = std::fs::remove_dir_all(&d);

        let (d, day) = (tmp("gc"), 86_400);
        let txts: Vec<_> = (0..4).map(|i| format!("{i}").repeat(4000)).collect();
        wok(&d, txts.iter().enumerate().map(|(i, t)| p(&format!("/p/{i}.tex"), t, (100 + i as u64) * day)).collect());
        assert_eq!((open_dir(&d, u64::MAX, 30 * day, 104 * day, None).unwrap().len(), open_dir(&d, u64::MAX, 2 * day, 104 * day, None).unwrap().len()), (4, 2));
        let one = std::fs::metadata(object_path(&d, fnv1a64(&[txts[3].as_bytes()]), true)).unwrap().len();
        assert_eq!(open_dir(&d, one, 30 * day, 104 * day, None).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&d);

        let base = tmp("sw");
        let (o, y, c) = (base.join("00000000000000aa"), base.join("00000000000000bb"), base.join("00000000000000cc"));
        wok(&o, vec![p("/a/x.tex", "old", day)]);
        wok(&y, vec![p("/b/x.tex", "g", day), p("/b/y.tex", "k", 40 * day)]);
        wok(&c, vec![p("/c/x.tex", "m", day)]);
        sweep(&base, &c, u64::MAX, 30 * day, 50 * day, None);
        assert!(!o.exists() && ts(&y, "/b/y.tex").len() == 1 && ts(&c, "/c/x.tex").len() == 1);
        let _ = std::fs::remove_dir_all(&base);

        let d = tmp("dmg");
        wok(&d, vec![p("/p/a.tex", "first", 100)]);
        std::fs::OpenOptions::new().append(true).open(d.join(INDEX)).unwrap().write_all(b"{\"path\":\"/p/caf\xc3").unwrap();
        assert_eq!(open_dir(&d, u64::MAX, u64::MAX, 200, None).unwrap().len(), 1);
        wok(&d, vec![p("/p/a.tex", "second", 200)]);
        assert_eq!(ts(&d, "/p/a.tex"), [200, 100]);
        UNSUPPORTED_LOCKS.set(true); assert_eq!(wok(&d, vec![p("/p/b.tex", "a", 1)]), 1); UNSUPPORTED_LOCKS.set(false);
        let held = lock_index_until(&d, Instant::now() + LOCK_WAIT, None).unwrap();
        assert!(write_entries_until(&d, vec![p("/p/c.tex", "b", 2)], &mut HashMap::new(), Some(Instant::now()), None).is_err());
        let d2 = d.clone();
        let th = std::thread::spawn(move || write_entries_until(&d2, vec![("/p/c.tex".into(), "b".into(), R::Save, 2, None)], &mut HashMap::new(), None, None).unwrap());
        std::thread::sleep(Duration::from_millis(40));
        assert!(!th.is_finished());
        let _ = std::fs::remove_file(d.join(LOCK)); drop(held);
        assert_eq!(th.join().unwrap(), 1);
        let _ = std::fs::remove_dir_all(&d);

        let (d, now) = (tmp("conc"), 1000 * day);
        wok(&d, vec![p("/p/a.tex", "seed", now)]);
        let stop = Arc::new(AtomicBool::new(false));
        let (dc, sc) = (d.clone(), stop.clone());
        let col = std::thread::spawn(move || while !sc.load(Ordering::Relaxed) { open_dir(&dc, u64::MAX, 30 * day, now, None).unwrap(); });
        for i in 0..60 { wok(&d, vec![p("/p/old.tex", &format!("o{i}"), day), p("/p/a.tex", &format!("y{i}"), now)]); }
        stop.store(true, Ordering::Relaxed); col.join().unwrap();
        open_dir(&d, u64::MAX, 30 * day, now, None).unwrap();
        assert_eq!(ts(&d, "/p/a.tex").len(), 61);
        let _ = std::fs::remove_dir_all(&d);
    }
}
