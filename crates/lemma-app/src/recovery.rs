//! Crash/kill/logout recovery of unsaved document text, with lazy banner UI and per-process locks.

use crate::document::{self, DocRef, Document, ObserverId};
use crate::editor::Editor;
use crate::fsutil::{self, lock, path_hash, unix_now};
use crate::review_ui;
use crate::saver::SaveError;
use crate::settings::ConfigFile;
use crate::window::WindowState;
use adw::prelude::*;
use lemma_config::Paths;
use lemma_core::Origin;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

macro_rules! set { ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let __w = $w; $(__w.$m($($a),*);)* __w }}; }
macro_rules! compact { ($($it:tt)*) => { $($it)* }; }

pub const DELAY: Duration = Duration::from_secs(5);
pub const MAX_DELAY: Duration = Duration::from_secs(30);
pub const VERSION: u32 = 1;
pub const TURN_NAME: &str = "Recovered changes";
const STALE_TMP_AGE: Duration = Duration::from_secs(600);
const PRUNE_AGE: Duration = Duration::from_secs(180 * 86_400);
const CSS: &str = ".lemma-recovery { padding: 6px 12px; background-color: color-mix(in srgb, var(--accent-bg-color) 30%, transparent); }";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryFile {
    #[serde(default)]
    pub version: u32,
    pub path: String,
    #[serde(default)]
    pub disk_hash: Option<u64>,
    #[serde(default)]
    pub saved_at: u64,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<RecoveredText>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveredText {
    #[serde(default)]
    pub disk_hash: Option<u64>,
    #[serde(default)]
    pub saved_at: u64,
    pub text: String,
}

impl RecoveryFile {
    compact! {
        pub fn writer_lock(&self) -> Option<String> { self.writer.clone().or_else(|| self.pid.map(|p| p.to_string())) }
        pub fn into_texts(self) -> Vec<RecoveredText> { std::iter::once(RecoveredText { disk_hash: self.disk_hash, saved_at: self.saved_at, text: self.text }).chain(self.earlier).collect() }
    }
}

compact! {
    #[derive(Clone, Debug, PartialEq, Eq)] pub enum Found { Offer(Vec<RecoveredText>), Remove, Ignore }
    #[derive(Clone, Debug, PartialEq, Eq)] pub struct OfferLabel { pub name: String, pub age: u64, pub changed: bool }
    pub fn writer_id() -> &'static str { static ID: LazyLock<String> = LazyLock::new(|| format!("{}-{:08x}", std::process::id(), glib::random_int())); &ID }
    pub fn file_for(dir: &Path, path: &Path) -> PathBuf { file_of(dir, path, writer_id()) }
    pub fn file_of(dir: &Path, path: &Path, writer: &str) -> PathBuf { dir.join(format!("{}.{writer}.json", path_hash(path))) }
    pub fn lock_file(dir: &Path, writer: &str) -> PathBuf { dir.join(format!("{writer}.lock")) }
    pub fn parse(bytes: &[u8]) -> Result<RecoveryFile, String> { serde_json::from_slice(bytes).map_err(|e| e.to_string()) }
    pub fn flush() { WRITER.flush(); }
    pub fn wait_left(first: Instant, last: Instant, now: Instant, delay: Duration, max: Duration) -> Option<Duration> { let (q, w) = (now.saturating_duration_since(last), now.saturating_duration_since(first)); (q < delay && w < max).then(|| (delay - q).min(max - w)) }
    pub fn is_running(dir: &Path, writer: &str) -> bool { writer != writer_id() && std::fs::File::open(lock_file(dir, writer)).is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock))) }
    pub fn is_left(dir: &Path, path: &Path) -> bool { let want = path.to_string_lossy(); read_files(dir, path).into_iter().any(|(_, r)| r.is_ok_and(|(rf, runs)| !runs && rf.path == want)) }
    pub fn directory(state: &WindowState) -> Option<PathBuf> { recovery(state)?.enabled(state).then(|| state.paths.as_ref().map(Paths::recovery_dir)).flatten() }
    pub fn copy_now(state: &WindowState) { if let Some(r) = recovery(state) { r.copy_now(); } }
    pub fn set_enabled(state: &WindowState, on: Option<bool>) { if let Some(r) = recovery(state) { r.enabled.set(on); } }
    pub fn set_delays(state: &WindowState, d: Duration, max: Duration) { if let Some(r) = recovery(state) { r.delay.set(d); r.max_delay.set(max); } }
    pub fn is_scheduled(state: &WindowState) -> bool { recovery(state).is_some_and(|r| r.timer.borrow().is_some()) }
    pub fn offered(state: &WindowState) -> Vec<PathBuf> { recovery(state).map_or_else(Vec::new, |r| r.inner.borrow().offers.keys().cloned().collect()) }
    pub fn shown(state: &WindowState) -> Option<String> { recovery(state)?.inner.borrow().bar.as_ref().filter(|b| b.0.reveals_child()).map(|b| b.1.text().into()) }
    fn is_writer(name: &str) -> bool { let (p, t) = name.split_once('-').map_or((name, None), |(p, t)| (p, Some(t))); p.parse::<u32>().is_ok() && t.is_none_or(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_hexdigit())) }
    fn recovery(state: &WindowState) -> Option<Rc<Recovery>> { RECOVERIES.with_borrow_mut(|l| { l.retain(|r| r.win.strong_count() > 0); l.iter().find(|r| std::ptr::eq(r.win.as_ptr(), state)).cloned() }) }
}

pub fn files_of(dir: &Path, path: &Path) -> Vec<PathBuf> {
    compact! {
        let hash = path_hash(path);
        let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut files: Vec<_> = rd.flatten().filter(|e| {
            let nm = e.file_name();
            nm.to_str().and_then(|n| n.strip_prefix(&hash)?.strip_suffix(".json"))
                .is_some_and(|r| r.is_empty() || r.strip_prefix('.').is_some_and(is_writer))
        }).map(|e| e.path()).collect();
        files.sort();
        files
    }
}

pub fn encode(
    path: &Path,
    disk_hash: Option<u64>,
    saved_at: u64,
    text: &str,
    earlier: &[Arc<RecoveredText>],
) -> Result<Vec<u8>, String> {
    compact! {
        #[derive(Serialize)]
        struct B<'a> { version: u32, path: &'a str, disk_hash: Option<u64>, saved_at: u64, pid: u32, writer: &'a str, text: &'a str, #[serde(skip_serializing_if = "Vec::is_empty")] earlier: Vec<&'a RecoveredText> }
        serde_json::to_vec(&B { version: VERSION, path: &path.to_string_lossy(), disk_hash, saved_at, pid: std::process::id(), writer: writer_id(), text, earlier: earlier.iter().map(|t| &**t).collect() }).map_err(|e| e.to_string())
    }
}

pub fn decide(file: RecoveryFile, path: &Path, text: &str, writer_runs: bool) -> Found {
    compact! {
        if writer_runs || file.path != path.to_string_lossy() { return Found::Ignore; }
        let texts = file.into_texts();
        if texts.iter().any(|t| t.text.contains('\0')) { return Found::Ignore; }
        let mut out = Vec::with_capacity(texts.len());
        for t in texts {
            if t.text != text && out.iter().all(|o: &RecoveredText| o.text != t.text) { out.push(t); }
        }
        if out.is_empty() { Found::Remove } else { Found::Offer(out) }
    }
}

pub fn relative_time(s: u64) -> String {
    compact! {
        let pl = |n, u| if n == 1 { format!("1 {u} ago") } else { format!("{n} {u}s ago") };
        match s { 0..60 => "less than a minute ago".into(), 60..3_600 => pl(s / 60, "minute"), 3_600..86_400 => pl(s / 3_600, "hour"), 86_400..172_800 => "yesterday".into(), _ => pl(s / 86_400, "day") }
    }
}

pub fn offer_text(offers: &[OfferLabel]) -> String {
    compact! {
        let ch: Vec<_> = offers.iter().filter(|o| o.changed).collect();
        match offers {
            [] => String::new(),
            [o] => format!("Unsaved changes to “{}” from {} were recovered{}", o.name, relative_time(o.age), if o.changed { "; the file changed on disk since" } else { "" }),
            many => {
                let age = relative_time(many.iter().map(|o| o.age).min().unwrap_or(0));
                let list = many.iter().map(|o| o.name.as_str()).collect::<Vec<_>>().join(", ");
                let s = match ch.as_slice() {
                    [] => String::new(),
                    [o] => format!("; “{}” changed on disk since", o.name),
                    all if all.len() == many.len() => "; the files changed on disk since".into(),
                    some => format!("; {} of the files changed on disk since", some.len()),
                };
                format!("Unsaved changes to {} documents from {age} were recovered: {list}{s}", many.len())
            }
        }
    }
}

type ReadFile = (PathBuf, Result<(RecoveryFile, bool), String>);

fn read_files(dir: &Path, path: &Path) -> Vec<ReadFile> {
    compact! {
        files_of(dir, path).into_iter().filter_map(|f| match std::fs::read(&f) {
            Ok(b) => Some((f, parse(&b).map(|rf| { let runs = rf.writer_lock().is_some_and(|w| is_running(dir, &w)); (rf, runs) }))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some((f, Err(e.to_string()))),
        }).collect()
    }
}

static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Option<std::fs::File>>>> =
    LazyLock::new(Mutex::default);

fn hold_lock(dir: &Path) {
    compact! {
        let mut locks = lock(&LOCKS);
        if locks.contains_key(dir) { return; }
        let file = lock_file(dir, writer_id());
        let held = fsutil::private_file_options().write(true).create(true).truncate(false).open(&file)
            .and_then(|f| f.try_lock().map(|()| f).map_err(std::io::Error::from));
        if let Err(e) = &held { tracing::warn!("recovery: cannot lock {}: {e}", file.display()); }
        locks.insert(dir.to_path_buf(), held.ok());
    }
}

type OwnText = (Option<u64>, u64, glib::GString);
enum Op {
    Write(PathBuf, Option<OwnText>, Vec<Arc<RecoveredText>>),
    Remove,
}

#[derive(Default)]
struct Pending {
    op: Option<Op>,
    replaced: Vec<PathBuf>,
}

#[derive(Default)]
struct Writer {
    queued: Mutex<HashMap<PathBuf, Pending>>,
    running: Mutex<()>,
}

static WRITER: LazyLock<Writer> = LazyLock::new(Writer::default);

impl Writer {
    fn queue(
        &'static self,
        file: PathBuf,
        op: Op,
        replaced: Vec<PathBuf>,
        failed: impl FnOnce(String) + 'static,
    ) {
        compact! {
            {
                let mut q = lock(&self.queued);
                let p = q.entry(file.clone()).or_default();
                p.op = Some(op);
                p.replaced.extend(replaced);
            }
            glib::spawn_future_local(async move {
                let err = match gio::spawn_blocking(move || self.run(&file)).await {
                    Ok(Ok(())) => return,
                    Ok(Err(e)) => e,
                    Err(_) => "the writer panicked".into(),
                };
                failed(err);
            });
        }
    }

    compact! {
        fn run(&self, file: &Path) -> Result<(), String> {
            let _r = lock(&self.running);
            let p = { let mut q = lock(&self.queued); matches!(q.get(file), Some(Pending { op: Some(_), .. })).then(|| q.remove(file)).flatten() };
            p.map_or(Ok(()), |p| self.perform(file, p))
        }
        fn flush(&self) {
            let _r = lock(&self.running);
            let ops: Vec<_> = lock(&self.queued).extract_if(|_, p| p.op.is_some()).collect();
            for (f, p) in ops { if let Err(e) = self.perform(&f, p) { tracing::warn!("recovery: {e}"); } }
        }
    }

    fn perform(&self, file: &Path, Pending { op, replaced }: Pending) -> Result<(), String> {
        compact! {
            let done = op.map_or(Ok(()), |op| apply_op(file, op));
            if done.is_err() {
                if !replaced.is_empty() { lock(&self.queued).entry(file.to_path_buf()).or_default().replaced.extend(replaced); }
                return done;
            }
            replaced.into_iter().for_each(|other| { let _ = std::fs::remove_file(other); });
            Ok(())
        }
    }
}

fn apply_op(file: &Path, op: Op) -> Result<(), String> {
    compact! {
        let err = |e: std::io::Error| format!("{}: {e}", file.display());
        match op {
            Op::Write(path, own, offered) => {
                let bytes = match (&own, offered.split_first()) {
                    (Some((h, ts, t)), _) => encode(&path, *h, *ts, t, &offered),
                    (None, Some((f, r))) => encode(&path, f.disk_hash, f.saved_at, &f.text, r),
                    (None, None) => return apply_op(file, Op::Remove),
                }?;
                if let Some(dir) = file.parent() { fsutil::private_dir_builder().create(dir).map_err(err)?; hold_lock(dir); }
                fsutil::write_atomic_private(file, &bytes).map_err(err)
            }
            Op::Remove => match std::fs::remove_file(file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(err(e)),
                _ => Ok(()),
            },
        }
    }
}

enum Entry {
    Checking,
    Written(Option<u64>),
    Discarded(u64),
}
struct Offer {
    doc: Weak<Document>,
    texts: Vec<Arc<RecoveredText>>,
    reviewed: bool,
}
type Watched = (Weak<Editor>, DocRef, ObserverId, glib::SignalHandlerId);
#[derive(Clone)]
struct Bar(gtk::Revealer, gtk::Label);

impl Bar {
    fn new(state: &Rc<WindowState>) -> Self {
        compact! {
            crate::ui::install_css_once("lemma-recovery", CSS);
            let label = set! { gtk::Label::new(None); set_xalign(0.0), set_hexpand(true), set_wrap(true) };
            let rev = set! { gtk::Button::with_label("Review"); add_css_class("suggested-action") };
            let dis = gtk::Button::with_label("Discard");
            rev.connect_clicked(crate::weak_cb!(state, |st, _b| { glib::spawn_future_local(async move { review(&st).await; }); }));
            dis.connect_clicked(crate::weak_cb!(state, |st, _b| discard_offered(&st)));
            let row = set! { gtk::Box::new(gtk::Orientation::Horizontal, 6); add_css_class("lemma-recovery"), append(&label), append(&rev), append(&dis) };
            let revealer = set! { gtk::Revealer::new(); set_child(Some(&row)), set_transition_type(gtk::RevealerTransitionType::SlideDown) };
            if let Some(tb) = state.toasts.child().and_then(|c| c.downcast::<adw::ToolbarView>().ok()) { tb.add_top_bar(&revealer); }
            Self(revealer, label)
        }
    }
}

#[derive(Default)]
struct State {
    first: Option<Instant>,
    last: Option<Instant>,
    entries: HashMap<PathBuf, Entry>,
    offers: BTreeMap<PathBuf, Offer>,
    watched: Vec<Watched>,
    bar: Option<Bar>,
}

#[derive(Default)]
struct Recovery {
    win: Weak<WindowState>,
    enabled: Cell<Option<bool>>,
    delay: Cell<Duration>,
    max_delay: Cell<Duration>,
    timer: RefCell<Option<glib::SourceId>>,
    reported: Cell<bool>,
    inner: RefCell<State>,
}

thread_local! {
    static RECOVERIES: RefCell<Vec<Rc<Recovery>>> = const { RefCell::new(Vec::new()) };
}

/// Installs recovery hooks; the banner widget is built lazily on first recovery offer.
pub fn install(state: &Rc<WindowState>) {
    compact! {
        let rec = Rc::new(Recovery { win: Rc::downgrade(state), delay: Cell::new(DELAY), max_delay: Cell::new(MAX_DELAY), ..Recovery::default() });
        RECOVERIES.with_borrow_mut(|l| l.push(rec.clone()));
        state.window.connect_is_active_notify(crate::weak_cb!(&rec, |r, w| if !w.is_active() { r.copy_now(); }));
        state.connect_config_changed(crate::weak_cb!(&rec, |r, s, f| if f == ConfigFile::Config && !r.enabled(s) { r.switched_off(); }));
        state.window.connect_close_request(|_| { flush(); glib::Propagation::Proceed });
        let w = Rc::downgrade(&rec);
        state.window.connect_destroy(move |_| { if let Some(r) = w.upgrade() { r.cancel_timer(); } flush(); });
    }
}

pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    compact! {
        let Some(rec) = recovery(state) else { return };
        let doc = editor.document().clone();
        let obs = doc.connect_edit(crate::weak_cb!(&rec, |r, _d, _e, _o| r.changed()));
        let (w, wd) = (Rc::downgrade(&rec), Rc::downgrade(&doc));
        let mod_id = editor.buffer().connect_modified_changed(move |_| {
            if let (Some(r), Some(d)) = (w.upgrade(), wd.upgrade()) && !d.is_dirty() { r.cleaned(&d); }
        });
        rec.inner.borrow_mut().watched.push((Rc::downgrade(editor), doc.clone(), obs, mod_id));
        if rec.enabled(state) {
            if doc.is_dirty() { rec.changed(); } else { rec.check(state, &doc); }
        }
    }
}

pub fn detach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    compact! {
        let Some(rec) = recovery(state) else { return };
        let rem: Vec<_> = rec.inner.borrow_mut().watched.extract_if(.., |w| w.0.as_ptr() == Rc::as_ptr(editor)).collect();
        for (_, doc, obs, mod_id) in rem {
            doc.disconnect(obs);
            editor.buffer().disconnect(mod_id);
            let (was_w, had_o) = {
                let mut st = rec.inner.borrow_mut();
                (matches!(st.entries.remove(doc.path()), Some(Entry::Written(_))), st.offers.remove(doc.path()).is_some())
            };
            if was_w && !doc.is_dirty() { rec.queue_offered(doc.path(), Vec::new()); }
            if had_o { rec.refresh_bar(); }
        }
    }
}

pub fn discard(state: &WindowState, doc: &Document) {
    compact! {
        let Some(rec) = recovery(state) else { return };
        let written = {
            let mut st = rec.inner.borrow_mut();
            if matches!(st.entries.get(doc.path()), Some(Entry::Checking)) { return; }
            let w = matches!(st.entries.get(doc.path()), Some(Entry::Written(_)));
            st.entries.insert(doc.path().to_path_buf(), Entry::Discarded(doc.version()));
            w
        };
        if written { rec.queue_offered(doc.path(), Vec::new()); }
    }
}

compact! {
    pub fn write_now(state: &Rc<WindowState>) {
        if let Some(rec) = recovery(state) && rec.enabled(state) { rec.cancel_timer(); state.workspace.dirty_documents().iter().for_each(|d| rec.copy_doc(d, false)); }
        flush();
    }
    pub fn discard_offered(state: &WindowState) {
        let Some(rec) = recovery(state) else { return };
        for (path, weak, _, _) in rec.take_answered() { match weak.upgrade() { Some(doc) => rec.copy_doc(&doc, true), None => rec.queue_offered(&path, Vec::new()) } }
    }
}

pub fn review(state: &Rc<WindowState>) -> impl Future<Output = usize> + use<> {
    let (rec, state) = (recovery(state), state.clone());
    async move {
        compact! {
            let Some(rec) = rec else { return 0 };
            let (mut turn, mut changed, mut to_save) = (None, Vec::new(), Vec::new());
            for (path, weak, off, reviewed) in rec.take_answered() {
                let live = |d: &DocRef| state.workspace.get(d.path()).is_some_and(|w| Rc::ptr_eq(&w, d));
                let Some(doc) = weak.upgrade().filter(live) else { continue };
                doc.settle_user_action();
                let clean = !doc.is_dirty();
                let edits = doc.with_text(|t| lemma_review::minimal_edits(t, &off.text));
                if edits.is_empty() { rec.copy_doc(&doc, true); continue; }
                review_ui::recompute_if_stale(&doc);
                if review_ui::hunk_count(&doc) > 0 && (reviewed || doc.saver.disk_hash() != off.disk_hash) {
                    rec.offer_again(&path, weak, off, reviewed);
                    state.toast(&format!("Keep or reject the changes to “{}” first: the recovered text does not have them", doc.display_name()));
                    continue;
                }
                let tid = *turn.get_or_insert_with(|| review_ui::begin_named_turn(&state, TURN_NAME));
                review_ui::start_review(&doc, false);
                let res = review_ui::in_turn(&doc, tid, || doc.apply_edits(&edits, Origin::Agent { call: 0 }));
                if let Err(e) = res {
                    rec.offer_again(&path, weak, off, reviewed);
                    state.toast(&format!("Could not recover the changes to “{}”: {e}", doc.display_name()));
                    continue;
                }
                review_ui::recompute(&doc);
                if let Some(o) = rec.inner.borrow_mut().offers.get_mut(&path) { o.reviewed = true; }
                rec.copy_doc(&doc, true);
                if clean { to_save.push(doc.clone()); }
                changed.push(doc);
            }
            let first = changed.iter().find_map(|d| Some((d.clone(), d.review.borrow().as_ref()?.hunks().first()?.cur_lines.start)));
            if let Some((doc, line)) = first { review_ui::show_line(&state, &doc, line); }
            for doc in to_save {
                match doc.save().await {
                    Ok(()) => {}
                    Err(SaveError::ExternallyModified) => state.offer_overwrite(&doc),
                    Err(e) => state.toast(&format!("Could not save “{}”: {e}", doc.display_name())),
                }
            }
            rec.refresh_bar();
            changed.iter().map(|d| review_ui::hunk_count(d)).sum()
        }
    }
}

impl Recovery {
    compact! {
        fn enabled(&self, st: &WindowState) -> bool { self.enabled.get().unwrap_or(!st.scripted && st.paths.is_some()) && st.paths.is_some() && st.config.editor.recovery }
        fn cancel_timer(&self) { if let Some(t) = self.timer.take() { t.remove(); } }
        fn changed(self: &Rc<Self>) {
            let now = Instant::now();
            { let mut st = self.inner.borrow_mut(); st.last = Some(now); st.first.get_or_insert(now); }
            if self.timer.borrow().is_none() && self.win.upgrade().is_some_and(|s| self.enabled(&s)) { self.arm(self.delay.get()); }
        }
        fn arm(self: &Rc<Self>, after: Duration) {
            let cb = crate::weak_cb!(self, |r| {
                r.timer.take();
                let (f, l) = { let st = r.inner.borrow(); (st.first, st.last) };
                if let (Some(f), Some(l)) = (f, l) {
                    match wait_left(f, l, Instant::now(), r.delay.get(), r.max_delay.get()) { None => r.copy_now(), Some(left) => r.arm(left) }
                }
            });
            self.timer.replace(Some(glib::timeout_add_local_once(after, cb)));
        }
    }

    fn copy_now(&self) {
        compact! {
            self.cancel_timer();
            let docs: Vec<DocRef> = {
                let mut st = self.inner.borrow_mut();
                (st.first, st.last) = (None, None);
                if !self.win.upgrade().is_some_and(|s| self.enabled(&s)) { return; }
                let mut out: Vec<DocRef> = Vec::new();
                for w in &st.watched {
                    if !out.iter().any(|d| Rc::ptr_eq(d, &w.1)) { out.push(w.1.clone()); }
                }
                out
            };
            for doc in docs { self.copy_doc(&doc, false); }
        }
    }

    fn copy_doc(&self, doc: &DocRef, force: bool) {
        compact! {
            let path = doc.path();
            let can_own = !force || self.win.upgrade().is_some_and(|s| self.enabled(&s));
            let offered = {
                let mut st = self.inner.borrow_mut();
                let blocked = match st.entries.get(path) { Some(Entry::Checking) => true, Some(Entry::Discarded(v)) => *v == doc.version(), _ => false };
                if blocked {
                    drop(st);
                    if force { self.queue_offered(path, Vec::new()); }
                    return;
                }
                let prev = match st.entries.get(path) { Some(Entry::Written(v)) => Some(*v), _ => None };
                if !can_own || !doc.is_dirty() {
                    if !doc.is_dirty() { st.entries.remove(path); }
                    drop(st);
                    if force || prev.is_some() { self.queue_offered(path, Vec::new()); }
                    return;
                }
                if !force && prev == Some(Some(doc.version())) { return; }
                st.entries.insert(path.to_path_buf(), Entry::Written(Some(doc.version())));
                st.offers.get(path).map(|o| o.texts.clone()).unwrap_or_default()
            };
            let text = doc.buffer().map_or_else(|| doc.text().into(), |b| document::buffer_text(&b));
            let own = Some((doc.saver.disk_hash(), unix_now(), text));
            self.queue_op(path, Op::Write(path.to_path_buf(), own, offered), Vec::new());
        }
    }

    compact! {
        fn queue_offered(&self, path: &Path, replaced: Vec<PathBuf>) {
            let off = self.inner.borrow().offers.get(path).map(|o| o.texts.clone()).unwrap_or_default();
            let op = if off.is_empty() { Op::Remove } else { Op::Write(path.to_path_buf(), None, off) };
            self.queue_op(path, op, replaced);
        }
    }

    fn cleaned(&self, doc: &Document) {
        compact! {
            let p = doc.path();
            let (rm, has_offer) = {
                let mut st = self.inner.borrow_mut();
                let rm = match st.entries.get(p) {
                    Some(Entry::Written(_)) => st.entries.remove(p).is_some(),
                    Some(Entry::Discarded(_)) => { st.entries.remove(p); false }
                    _ => false,
                };
                (rm, st.offers.contains_key(p))
            };
            if rm { self.queue_offered(p, Vec::new()); }
            if has_offer { self.refresh_bar(); }
        }
    }

    fn switched_off(&self) {
        compact! {
            self.cancel_timer();
            let paths: Vec<_> = {
                let mut st = self.inner.borrow_mut();
                let ps: Vec<_> = st.entries.iter().filter(|(_, e)| matches!(e, Entry::Written(_))).map(|(p, _)| p.clone()).collect();
                ps.iter().for_each(|p| { st.entries.remove(p); });
                ps
            };
            for p in paths { self.queue_offered(&p, Vec::new()); }
        }
    }

    fn queue_op(&self, path: &Path, op: Op, replaced: Vec<PathBuf>) {
        compact! {
            let Some(dir) = self.win.upgrade().and_then(|w| w.paths.as_ref().map(Paths::recovery_dir)) else { return };
            let (weak, path) = (self.win.clone(), path.to_path_buf());
            WRITER.queue(file_for(&dir, &path), op, replaced, move |err| {
                if let Some(st) = weak.upgrade() && let Some(rec) = recovery(&st) {
                    tracing::warn!("recovery: {err}");
                    if let Some(Entry::Written(v)) = rec.inner.borrow_mut().entries.get_mut(&path) { *v = None; }
                    if !rec.reported.replace(true) { st.toast(&format!("Could not keep a copy of the unsaved changes: {err}")); }
                }
            });
        }
    }

    fn check(self: &Rc<Self>, state: &WindowState, doc: &DocRef) {
        compact! {
            let Some(dir) = state.paths.as_ref().map(Paths::recovery_dir) else { return };
            let own = file_for(&dir, doc.path());
            self.inner.borrow_mut().entries.insert(doc.path().to_path_buf(), Entry::Checking);
            let (w, wd, path) = (Rc::downgrade(self), Rc::downgrade(doc), doc.path().to_path_buf());
            glib::spawn_future_local(async move {
                let read = gio::spawn_blocking(move || read_files(&dir, &path)).await.unwrap_or_default();
                if let (Some(rec), Some(doc)) = (w.upgrade(), wd.upgrade()) { rec.checked(&doc, &own, read); }
            });
        }
    }

    fn checked(self: &Rc<Self>, doc: &DocRef, own: &Path, read: Vec<ReadFile>) {
        compact! {
            {
                let mut st = self.inner.borrow_mut();
                if !matches!(st.entries.get(doc.path()), Some(Entry::Checking)) { return; }
                st.entries.remove(doc.path());
            }
            let (mut texts, mut taken) = (Vec::new(), Vec::new());
            for (file, res) in read {
                let Ok((found, runs)) = res else { continue };
                match doc.with_text(|t| decide(found, doc.path(), t, runs)) {
                    Found::Offer(o) => { texts.extend(o); taken.push(file); }
                    Found::Remove => taken.push(file),
                    Found::Ignore => {}
                }
            }
            texts.sort_by_key(|t| std::cmp::Reverse(t.saved_at));
            let mut offered: Vec<Arc<RecoveredText>> = Vec::with_capacity(texts.len());
            for t in texts {
                if offered.iter().all(|o| o.text != t.text) { offered.push(Arc::new(t)); }
            }
            if !offered.is_empty() {
                self.inner.borrow_mut().offers.insert(doc.path().to_path_buf(), Offer { doc: Rc::downgrade(doc), texts: offered, reviewed: false });
                self.refresh_bar();
            }
            if !taken.is_empty() {
                taken.retain(|f| f != own);
                self.queue_offered(doc.path(), taken);
            }
            if doc.is_dirty() { self.changed(); }
        }
    }

    compact! {
        fn take_answered(&self) -> Vec<(PathBuf, Weak<Document>, Arc<RecoveredText>, bool)> {
            let mut out = Vec::new();
            self.inner.borrow_mut().offers.retain(|p, o| {
                if !o.texts.is_empty() { out.push((p.clone(), o.doc.clone(), o.texts.remove(0), o.reviewed)); }
                !o.texts.is_empty()
            });
            self.refresh_bar();
            out
        }
        fn offer_again(&self, path: &Path, doc: Weak<Document>, text: Arc<RecoveredText>, reviewed: bool) {
            {
                let mut st = self.inner.borrow_mut();
                st.offers.entry(path.to_path_buf()).or_insert_with(|| Offer { doc, texts: Vec::new(), reviewed }).texts.insert(0, text);
            }
            self.refresh_bar();
        }
    }

    fn refresh_bar(&self) {
        compact! {
            let Some(win) = self.win.upgrade() else { return };
            let (labels, bar) = {
                let now = unix_now();
                let st = self.inner.borrow();
                let labels: Vec<_> = st.offers.iter().filter_map(|(p, o)| {
                    let f = o.texts.first()?;
                    let ch = o.doc.upgrade().is_some_and(|d| d.saver.disk_hash() != f.disk_hash);
                    Some(OfferLabel { name: review_ui::relative_name(&win, p), age: now.saturating_sub(f.saved_at), changed: ch })
                }).collect();
                (labels, st.bar.clone())
            };
            if labels.is_empty() {
                if let Some(b) = bar { b.0.set_reveal_child(false); }
                return;
            }
            let bar = bar.unwrap_or_else(|| {
                let b = Bar::new(&win);
                self.inner.borrow_mut().bar.get_or_insert(b).clone()
            });
            bar.1.set_text(&offer_text(&labels));
            bar.0.set_reveal_child(true);
        }
    }
}

pub fn prune_once(paths: &Paths) {
    compact! {
        static PRUNED: AtomicBool = AtomicBool::new(false);
        if PRUNED.swap(true, Ordering::Relaxed) { return; }
        let dir = paths.recovery_dir();
        glib::spawn_future_local(async move {
            let now = SystemTime::now();
            if let Ok(n) = gio::spawn_blocking(move || prune_dir(&dir, now)).await && n > 0 { tracing::info!("recovery: removed {n} old files"); }
        });
    }
}

pub fn prune_dir(dir: &Path, now: SystemTime) -> usize {
    compact! {
        let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
        let mut removed = 0;
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !meta.is_file() { continue; }
            let age = meta.modified().ok().and_then(|t| now.duration_since(t).ok()).unwrap_or_default();
            let unlocked = || std::fs::File::open(&path).is_ok_and(|f| !matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
            let stale = if name.ends_with(".tmp") { age > STALE_TMP_AGE } else if name.ends_with(".lock") { age > STALE_TMP_AGE && unlocked() } else { name.ends_with(".json") && age > PRUNE_AGE };
            if stale && std::fs::remove_file(&path).is_ok() { removed += 1; }
        }
        removed
    }
}

#[cfg(unix)]
pub fn connect_termination(f: impl Fn(i32) + 'static) {
    compact! {
        type TermFn = Rc<dyn Fn(i32)>;
        unsafe extern "C" {
            fn g_unix_signal_add_full(p: libc::c_int, s: libc::c_int, h: glib::ffi::GSourceFunc, d: glib::ffi::gpointer, n: glib::ffi::GDestroyNotify) -> libc::c_uint;
        }
        thread_local! {
            static HANDLER: RefCell<Option<TermFn>> = const { RefCell::new(None) };
        }
        unsafe extern "C" fn dispatch(data: glib::ffi::gpointer) -> glib::ffi::gboolean {
            if let Some(f) = HANDLER.with_borrow(Clone::clone) { f(i32::try_from(data.addr()).unwrap_or_default()); }
            glib::ffi::GTRUE
        }
        if !HANDLER.with_borrow_mut(|h| h.replace(Rc::new(f)).is_none()) { return; }
        for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            // SAFETY: zeroed sigaction probes disposition; dispatch matches GSourceFunc on main thread.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN { continue; }
                let data = std::ptr::without_provenance_mut(sig.unsigned_abs() as usize);
                g_unix_signal_add_full(glib::ffi::G_PRIORITY_HIGH, sig, Some(dispatch), data, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(h: Option<u64>, s: u64, t: &str) -> RecoveredText {
        RecoveredText {
            disk_hash: h,
            saved_at: s,
            text: t.into(),
        }
    }
    fn op(own: Option<&str>, off: &[&str]) -> Op {
        Op::Write(
            PathBuf::from("/p/main.tex"),
            own.map(|t| (Some(1), 2, t.into())),
            off.iter().map(|t| Arc::new(rec(Some(3), 1, t))).collect(),
        )
    }

    #[test]
    fn recovery_core_and_io() {
        compact! {
            let path = Path::new("/home/u/thesis/main.tex");
            let txt = "\\section{I}\r\n“q” \\\\ \"x\"\n";
            let bytes = encode(path, Some(u64::MAX - 1), 1_700_000_000, txt, &[]).unwrap();
            let f = parse(&bytes).unwrap();
            assert_eq!((f.writer_lock().as_deref(), f.version, f.disk_hash, f.text.as_str()), (Some(writer_id()), VERSION, Some(u64::MAX - 1), txt));
            assert!(!String::from_utf8(bytes).unwrap().contains("earlier"));
            let b1 = parse(br#"{"path":"/a.tex","text":"t"}"#).unwrap();
            assert_eq!((b1.version, b1.saved_at, b1.disk_hash, b1.writer_lock()), (0, 0, None, None));
            assert_eq!(parse(br#"{"path":"/a.tex","text":"t","pid":42}"#).unwrap().writer_lock().as_deref(), Some("42"));
            assert!([&b"{\"path\":\"/a.tex\"}"[..], b"bad", b""].iter().all(|b| parse(b).is_err()));
            let ear = [Arc::new(rec(Some(3), 200, "off")), Arc::new(rec(None, 100, "old"))];
            assert_eq!(parse(&encode(path, Some(4), 300, "typ", &ear).unwrap()).unwrap().into_texts().len(), 3);

            let dir = Path::new("/state/recovery");
            let a = file_for(dir, path);
            let (h, w) = a.file_name().unwrap().to_str().unwrap().strip_suffix(".json").unwrap().split_once('.').unwrap();
            let (pid, tok) = w.split_once('-').unwrap();
            assert!(h.len() == 16 && w == writer_id() && pid == std::process::id().to_string() && tok.len() == 8);
            assert!(a == file_of(dir, path, writer_id()) && a != file_of(dir, path, pid));

            let p = Path::new("/p/main.tex");
            let rf = RecoveryFile { version: VERSION, path: "/p/main.tex".into(), disk_hash: Some(7), saved_at: 5, pid: Some(1), writer: None, text: "u".into(), earlier: vec![] };
            let wt = |t: &str| RecoveryFile { text: t.into(), ..rf.clone() };
            let we = |e| RecoveryFile { earlier: e, ..rf.clone() };
            assert_eq!(decide(rf.clone(), p, "s", false), Found::Offer(vec![rec(Some(7), 5, "u")]));
            assert_eq!(decide(rf.clone(), p, "u", false), Found::Remove);
            assert_eq!(decide(rf.clone(), Path::new("/p/o.tex"), "s", false), Found::Ignore);
            assert_eq!(decide(wt("a\0b"), p, "s", false), Found::Ignore);
            assert_eq!(decide(rf.clone(), p, "s", true), Found::Ignore);
            let sev = we(vec![rec(Some(6), 4, "o"), rec(Some(6), 3, "u"), rec(Some(5), 2, "s"), rec(None, 1, "old")]);
            assert_eq!(decide(sev.clone(), p, "s", false), Found::Offer(vec![rec(Some(7), 5, "u"), rec(Some(6), 4, "o"), rec(None, 1, "old")]));
            assert_eq!(decide(sev, p, "u", false), Found::Offer(vec![rec(Some(6), 4, "o"), rec(Some(5), 2, "s"), rec(None, 1, "old")]));
            assert_eq!(decide(we(vec![rec(None, 1, "a\0b")]), p, "s", false), Found::Ignore);
            assert_eq!(decide(we(vec![rec(Some(6), 4, "u")]), p, "u", false), Found::Remove);

            for (s, w) in [(0, "less than a minute ago"), (60, "1 minute ago"), (330, "5 minutes ago"), (3600, "1 hour ago"), (30 * 3600, "yesterday"), (3 * 86_400, "3 days ago")] {
                assert_eq!(relative_time(s), w);
            }
            let lb = |n: &str, age, changed| OfferLabel { name: n.into(), age, changed };
            assert_eq!(offer_text(&[]), "");
            assert_eq!(offer_text(&[lb("m.tex", 300, false)]), "Unsaved changes to “m.tex” from 5 minutes ago were recovered");
            assert!(offer_text(&[lb("c.tex", 10, true)]).ends_with("; the file changed on disk since"));
            assert!(offer_text(&[lb("a.tex", 7200, false), lb("b.tex", 4000, true)]).ends_with("; “b.tex” changed on disk since"));
            let three = [lb("a.tex", 60, true), lb("b.tex", 60, true), lb("c.tex", 60, false)];
            assert!(offer_text(&three).ends_with("; 2 of the files changed on disk since") && offer_text(&three[..2]).ends_with("; the files changed on disk since"));

            let (t0, s) = (Instant::now(), Duration::from_secs);
            for (a, b, c, e) in [(0, 0, 0, Some(5)), (0, 0, 5, None), (0, 4, 5, Some(4)), (0, 28, 29, Some(1)), (0, 29, 30, None), (1, 1, 0, Some(5))] {
                assert_eq!(wait_left(t0 + s(a), t0 + s(b), t0 + s(c), s(5), s(30)), e.map(s));
            }

            let td = tempfile::tempdir().unwrap();
            let file = td.path().join("rec/0123456789abcdef.json");
            let w = Writer::default();
            let put = |f: &Path, o, r: Vec<PathBuf>| { lock(&w.queued).insert(f.to_path_buf(), Pending { op: Some(o), replaced: r }); };
            let txts = |f: &Path| parse(&std::fs::read(f).unwrap()).unwrap().into_texts().into_iter().map(|t| t.text).collect::<Vec<_>>();
            put(&file, op(Some("old"), &[]), vec![]);
            put(&file, op(Some("new"), &[]), vec![]);
            w.run(&file).unwrap();
            assert_eq!(txts(&file), ["new"]);
            put(&file, Op::Remove, vec![]);
            w.run(&file).unwrap();
            assert!(!file.exists());
            put(&file, op(Some("t"), &["n", "o"]), vec![]);
            w.flush();
            assert_eq!(txts(&file), ["t", "n", "o"]);
            put(&file, op(None, &["n", "o"]), vec![]);
            w.flush();
            assert_eq!(txts(&file), ["n", "o"]);
            put(&file, op(None, &[]), vec![]);
            w.flush();
            assert!(!file.exists());

            let ldir = tempfile::tempdir().unwrap();
            let pid = std::process::id();
            for wr in [format!("{}-0badc0de", pid.wrapping_add(1)), "4242".into(), format!("{pid}-0badc0de"), pid.to_string()] {
                let lf = std::fs::File::create(lock_file(ldir.path(), &wr)).unwrap();
                assert!(!is_running(ldir.path(), &wr));
                lf.lock().unwrap();
                assert!(is_running(ldir.path(), &wr));
                lf.unlock().unwrap();
                drop(lf);
                assert!(!is_running(ldir.path(), &wr));
            }
            let own = std::fs::File::create(lock_file(ldir.path(), writer_id())).unwrap();
            own.lock().unwrap();
            assert!(!is_running(ldir.path(), writer_id()));
            own.unlock().unwrap();

            let fdir = tempfile::tempdir().unwrap();
            let ph = path_hash(p);
            let valid = [file_for(fdir.path(), p), file_of(fdir.path(), p, "4243-0badc0de"), file_of(fdir.path(), p, "4242"), fdir.path().join(format!("{ph}.json"))];
            let bad = [file_for(fdir.path(), Path::new("/p/o.tex")), fdir.path().join(format!("{ph}.x.json")), lock_file(fdir.path(), "4242")];
            for f in valid.iter().chain(&bad) { std::fs::write(f, "x").unwrap(); }
            let mut exp = valid.to_vec();
            exp.sort();
            assert_eq!(files_of(fdir.path(), p), exp);

            let rdir = tempfile::tempdir().unwrap();
            let (rf2, ra) = (rdir.path().join("0123456789abcdef.1.json"), rdir.path().join("0123456789abcdef.2.json"));
            std::fs::write(&ra, "t").unwrap();
            std::fs::create_dir(&rf2).unwrap();
            put(&rf2, op(None, &["taken"]), vec![ra.clone()]);
            assert!(w.run(&rf2).is_err() && ra.exists());
            std::fs::remove_dir(&rf2).unwrap();
            lock(&w.queued).get_mut(&rf2).unwrap().op = Some(op(None, &["taken"]));
            w.run(&rf2).unwrap();
            assert!(!ra.exists() && txts(&rf2) == ["taken"]);

            let pdir = tempfile::tempdir().unwrap();
            let (fresh, tmp, other) = (pdir.path().join("0000000000000001.json"), pdir.path().join("01.tmp"), pdir.path().join("n.txt"));
            let (ended, running) = (lock_file(pdir.path(), "1"), lock_file(pdir.path(), "2-0badc0de"));
            for f in [&fresh, &tmp, &other, &ended, &running] { std::fs::write(f, "x").unwrap(); }
            let held = std::fs::File::open(&running).unwrap();
            held.lock().unwrap();
            let now = SystemTime::now();
            assert_eq!((prune_dir(pdir.path(), now), prune_dir(pdir.path(), now + Duration::from_secs(660))), (0, 2));
            assert!(!tmp.exists() && !ended.exists() && fresh.exists() && running.exists());
            assert_eq!(prune_dir(pdir.path(), now + PRUNE_AGE + Duration::from_secs(60)), 1);
            assert!(!fresh.exists() && other.exists());
            held.unlock().unwrap();
        }
    }
}
