//! Persistence of pending agent-edit reviews across sessions (`review_dir/<hash>.json`).

use crate::{
    document::{DocRef, Document},
    hooks::HookId,
    review_ui::{self, TurnInfo},
    saver,
    ui::Debouncer,
    weak_cb,
    window::WindowState,
};
use adw::prelude::*;
use lemma_core::fnv1a64;
use lemma_review::{FileReview, PersistedReview};
use serde::{Deserialize, Serialize, Serializer};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const DEBOUNCE: Duration = Duration::from_millis(500);
pub const MAX_DELAY: Duration = Duration::from_secs(2);
const VERSION: u32 = 1;
const READING: u8 = 0;
const LOADED: u8 = 1;
const APPLYING: u8 = 2;
const READY: u8 = 3;
const UNREADABLE: u8 = 4;
const CLOSED: u8 = 5;

macro_rules! def_types { ($($it:item)*) => { $($it)* }; }
macro_rules! one_liners { ($($it:item)*) => { $($it)* }; }

def_types! {
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    pub struct StateFile {
        pub version: u32,
        #[serde(serialize_with = "lossy_path")] pub root: PathBuf,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] pub turns: Vec<SavedTurn>,
        #[serde(default)] pub reviews: Vec<SavedReview>,
    }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct SavedReview {
        #[serde(flatten)] pub review: PersistedReview,
        #[serde(default, skip_serializing_if = "is_false")] pub new_file: bool,
    }
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SavedTurn {
        pub turn: u32, pub label: u32, pub started_unix: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")] pub name: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")] pub outside: bool,
    }
    #[derive(Serialize)]
    struct Wire {
        version: u32,
        #[serde(serialize_with = "lossy_path")] root: PathBuf,
        #[serde(skip_serializing_if = "Vec::is_empty")] turns: Vec<SavedTurn>,
        #[serde(serialize_with = "ser_arcs")] reviews: Vec<Arc<SavedReview>>,
    }
    type Committed = (u64, Option<(PathBuf, u64)>);
    type Cached = (u64, Option<(u64, u64, bool)>, Arc<SavedReview>);
    type Fingerprint = (PathBuf, Vec<u64>, Vec<SavedTurn>);
    type Pending = (u64, Option<Arc<Wire>>);
    #[derive(Default)]
    struct Inner {
        phase: u8, epoch: u64, saved: Vec<SavedReview>, wanted: bool, restored: usize,
        lost: Vec<(String, &'static str)>, delays: Option<(Duration, Duration)>,
        first_change: Option<Instant>, last: HashMap<PathBuf, Cached>, next_id: u64,
        saving: HashMap<PathBuf, Arc<SavedReview>>, scheduled: Option<Fingerprint>,
        pending: Option<Pending>, seq: u64,
        hooks: (Option<HookId>, Option<HookId>), reported: bool,
    }
    struct Persister {
        state: Weak<WindowState>, dir: PathBuf, debouncer: Debouncer,
        committed: Arc<Mutex<Committed>>, inner: RefCell<Inner>,
    }
}

thread_local! {
    static LIST: RefCell<Vec<Rc<Persister>>> = const { RefCell::new(Vec::new()) };
}

one_liners! {
    fn is_false(b: &bool) -> bool { !*b }
    fn lossy_path<S: Serializer>(p: &Path, s: S) -> Result<S::Ok, S::Error> { s.serialize_str(&p.to_string_lossy()) }
    fn ser_arcs<S: Serializer>(v: &[Arc<SavedReview>], s: S) -> Result<S::Ok, S::Error> { use serde::ser::SerializeSeq as _; let mut seq = s.serialize_seq(Some(v.len()))?; for x in v { seq.serialize_element(x.as_ref())?; } seq.end() }
    pub fn file_for_root(dir: &Path, root: &Path) -> PathBuf { dir.join(format!("{}.json", crate::fsutil::path_hash(root))) }
    fn of(st: &WindowState) -> Option<Rc<Persister>> { LIST.with(|l| l.borrow().iter().find(|p| std::ptr::eq(p.state.as_ptr(), st)).cloned()) }
    fn same_doc(st: &WindowState, doc: &Document) -> bool { st.workspace.get(doc.path()).is_some_and(|d| std::ptr::eq(Rc::as_ptr(&d), doc)) }
    fn saved_arc(review: PersistedReview, new_file: bool) -> Arc<SavedReview> { Arc::new(SavedReview { review, new_file }) }
    pub fn changed(st: &WindowState) { if let Some(p) = of(st) { p.changed(); } }
    pub fn editor_attached(st: &WindowState) { if let Some(p) = of(st) { p.want_restore(); } }
    pub fn flush(st: &WindowState) { if let Some(p) = of(st) { p.flush(); } }
    pub fn state_file(st: &WindowState) -> Option<PathBuf> { let p = of(st)?; let s = p.state.upgrade()?; Some(p.file(&s)) }
    pub fn set_delays(st: &WindowState, d: Duration, m: Duration) { if let Some(p) = of(st) { p.inner.borrow_mut().delays = Some((d, m)); } }
    pub fn is_restored(st: &WindowState) -> bool { of(st).is_some_and(|p| p.inner.borrow().phase == READY) }
    fn restorable(doc: &DocRef, e: &SavedReview) -> Option<FileReview> { if doc.is_dirty() || doc.review.borrow().is_some() { return None; } doc.with_text(|t| FileReview::from_persisted(&e.review, t)).filter(|r| !r.hunks().is_empty()) }
    fn rebase(e: &SavedReview, agent: &str, disk: &str) -> Option<FileReview> { let mut r = FileReview::from_persisted(&e.review, agent)?; r.on_edits(&lemma_review::minimal_edits(agent, disk), lemma_core::Origin::Reload); r.recompute(disk); (!r.hunks().is_empty()).then_some(r) }
    pub fn parse(bytes: &[u8]) -> Result<StateFile, String> { #[derive(Deserialize)] #[serde(untagged)] enum Any { Full(StateFile), Bare(Vec<SavedReview>) } match serde_json::from_slice::<Any>(bytes).map_err(|e| e.to_string())? { Any::Full(f) => Ok(f), Any::Bare(reviews) => Ok(StateFile { version: VERSION, reviews, ..Default::default() }) } }
    fn sticky_toast(st: &WindowState, msg: String) { tracing::info!("review state: {msg}"); let t = adw::Toast::new(&msg); t.set_use_markup(false); t.set_timeout(0); st.toasts.add_toast(t); }
    fn write_snap(f: &Path, snap: Option<&Wire>, seq: u64, com: &Mutex<Committed>) -> Result<(), String> {
        let b = snap.map(serde_json::to_vec).transpose().map_err(|e| format!("cannot serialize the review state: {e}"))?;
        write_state(f, b.as_deref(), seq, com)
    }
    fn write_state(f: &Path, body: Option<&[u8]>, seq: u64, com: &Mutex<Committed>) -> Result<(), String> {
        let mut c = com.lock().map_err(|_| "a writer panicked".to_owned())?;
        if seq <= c.0 { return Ok(()); }
        let hash = body.map_or(0, |b| fnv1a64(&[b]));
        if c.1.as_ref().is_some_and(|(p, h)| p == f && *h == hash) { c.0 = seq; return Ok(()); }
        let err = |e: std::io::Error| format!("{}: {e}", f.display());
        match body { None => match std::fs::remove_file(f) { Ok(()) => {} Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} Err(e) => return Err(err(e)) } Some(b) => crate::fsutil::write_atomic_private(f, b).map_err(err)? }
        *c = (seq, Some((f.into(), hash))); Ok(())
    }
}

pub fn install(state: &Rc<WindowState>) {
    let Some(paths) = state.paths.as_ref().filter(|_| !state.scripted) else {
        return;
    };
    let p = Rc::new(Persister {
        state: Rc::downgrade(state),
        dir: paths.review_dir(),
        debouncer: Debouncer::new(),
        committed: Arc::default(),
        inner: RefCell::default(),
    });
    LIST.with(|l| l.borrow_mut().push(p.clone()));
    glib::spawn_future_local(read(p.clone(), 0));
    state.connect_root_changed(weak_cb!(&p, |p, _r| p.root_changed()));
    let h1 = saver::connect_saving(weak_cb!(&p, |p, d| _ = p.saving(d)));
    let h2 = saver::connect_saved(weak_cb!(&p, |p, path, text| p.saved(path, text)));
    p.inner.borrow_mut().hooks = (Some(h1), Some(h2));
    let w = Rc::downgrade(&p);
    state.window.connect_close_request(move |_| {
        if let Some(p) = w.upgrade() {
            p.flush();
        }
        glib::Propagation::Proceed
    });
    state
        .window
        .connect_destroy(weak_cb!(&p, |p, _w| p.close()));
}

pub fn take_saved(doc: &DocRef) -> Option<(FileReview, bool)> {
    let p = LIST.with(|l| {
        l.borrow()
            .iter()
            .find(|p| p.state.upgrade().is_some_and(|s| same_doc(&s, doc)))
            .cloned()
    })?;
    let rel = doc
        .path()
        .strip_prefix(p.state.upgrade()?.workspace.root().path())
        .ok()?
        .to_path_buf();
    let entry = {
        let mut g = p.inner.borrow_mut();
        matches!(g.phase, LOADED | APPLYING).then_some(())?;
        let i = g.saved.iter().position(|e| e.review.path == rel)?;
        g.saved.remove(i)
    };
    let Some(rev) = restorable(doc, &entry) else {
        if doc.review.borrow().is_none() {
            let w = if doc.is_dirty() {
                Some("it has unsaved changes")
            } else {
                (doc.with_text(|t| fnv1a64(&[t.as_bytes()])) != entry.review.current_hash)
                    .then_some("it was changed outside Lemma")
            };
            if let Some(w) = w {
                p.inner
                    .borrow_mut()
                    .lost
                    .push((rel.display().to_string(), w));
            }
        }
        return None;
    };
    let nf = entry.new_file;
    let mut g = p.inner.borrow_mut();
    g.restored += rev.hunks().len();
    g.remember(doc.path().into(), Arc::new(entry));
    Some((rev, nf))
}

impl Inner {
    fn remember(&mut self, path: PathBuf, e: Arc<SavedReview>) {
        self.next_id += 1;
        self.last.insert(path, (self.next_id, None, e));
    }
}

impl Persister {
    one_liners! {
        fn file(&self, st: &WindowState) -> PathBuf { file_for_root(&self.dir, st.workspace.root().path()) }
        fn active(&self, ep: u64, ph: u8) -> bool { let g = self.inner.borrow(); g.epoch == ep && g.phase == ph }
        fn flush(self: &Rc<Self>) { self.debouncer.cancel(); self.inner.borrow_mut().first_change = None; _ = self.save(true); }
        fn failed(&self, st: &WindowState, err: &str) { tracing::warn!("cannot save the review state: {err}"); let first = { let mut g = self.inner.borrow_mut(); g.scheduled = None; !std::mem::replace(&mut g.reported, true) }; if first { st.toast(&format!("Could not save the pending changes for later: {err}")); } }
        fn changed(self: &Rc<Self>) { let ph = self.inner.borrow().phase; if ph == READY { return self.schedule(); } let any = |s: Rc<WindowState>| s.workspace.documents().iter().any(|d| d.review.borrow().is_some()); if matches!(ph, READING | LOADED) && self.state.upgrade().is_some_and(any) { self.want_restore(); } }
        fn want_restore(self: &Rc<Self>) { let ep = { let mut g = self.inner.borrow_mut(); g.wanted = true; if g.phase != LOADED { return; } g.phase = APPLYING; g.epoch }; glib::spawn_future_local(apply(self.clone(), ep)); }
        fn root_changed(self: &Rc<Self>) { let ep = { let mut g = self.inner.borrow_mut(); if g.phase == CLOSED { return; } self.debouncer.cancel(); (g.phase, g.epoch, g.wanted, g.restored, g.first_change, g.scheduled, g.pending) = (READING, g.epoch + 1, true, 0, None, None, None); g.saved.clear(); g.lost.clear(); g.last.clear(); g.saving.clear(); g.epoch }; glib::spawn_future_local(read(self.clone(), ep)); }
        fn schedule(self: &Rc<Self>) { let delay = { let mut g = self.inner.borrow_mut(); let (deb, max) = g.delays.unwrap_or((DEBOUNCE, MAX_DELAY)); deb.min(max.saturating_sub(g.first_change.get_or_insert_with(Instant::now).elapsed())) }; self.debouncer.trigger(delay, weak_cb!(self, |p| { p.inner.borrow_mut().first_change = None; _ = p.save(false); })); }
        fn saving(&self, doc: &Document) -> Option<()> { let st = self.state.upgrade().filter(|s| same_doc(s, doc))?; let rel = doc.path().strip_prefix(st.workspace.root().path()).ok()?; let rev = doc.review.borrow(); let rev = rev.as_ref().filter(|r| !r.hunks().is_empty())?; let r = doc.with_text(|t| rev.to_persisted(rel.into(), t)); self.inner.borrow_mut().saving.insert(doc.path().into(), saved_arc(r, review_ui::is_new_file(doc))); Some(()) }
        fn saved(self: &Rc<Self>, path: &Path, text: &str) {
            let h = fnv1a64(&[text.as_bytes()]);
            { let mut g = self.inner.borrow_mut(); if let Some(e) = g.saving.remove(path).filter(|e| e.review.current_hash == h) { g.remember(path.into(), e); } }
            if self.state.upgrade().and_then(|s| s.workspace.get(path)).is_some_and(|d| d.review.borrow().is_some()) { self.changed(); }
        }
        fn write_pending_now(&self, st: &WindowState, file: &Path) {
            let Some((seq, snap)) = self.inner.borrow().pending.clone() else { return };
            if !self.committed.lock().is_ok_and(|c| c.0 < seq) { return; }
            let seq = { let mut g = self.inner.borrow_mut(); g.seq += 1; g.pending = Some((g.seq, snap.clone())); g.seq };
            if let Err(e) = write_snap(file, snap.as_deref(), seq, &self.committed) { self.failed(st, &e); }
        }
        fn close(self: &Rc<Self>) {
            if self.inner.borrow().phase == CLOSED { return; }
            self.flush();
            let (h1, h2) = { let mut g = self.inner.borrow_mut(); g.phase = CLOSED; std::mem::take(&mut g.hooks) };
            if let Some(h) = h1 { saver::disconnect_saving(h); }
            if let Some(h) = h2 { saver::disconnect_saved(h); }
            LIST.with(|l| l.borrow_mut().retain(|p| !Rc::ptr_eq(p, self)));
        }
    }

    fn save(self: &Rc<Self>, now: bool) -> Option<()> {
        (self.inner.borrow().phase == READY).then_some(())?;
        let st = self.state.upgrade()?;
        let file = self.file(&st);
        let next = {
            let mut g = self.inner.borrow_mut();
            let g = &mut *g;
            let (wire, fp) = snapshot(&mut g.last, &mut g.next_id, &st);
            if g.scheduled.as_ref() == Some(&fp) {
                None
            } else {
                let snap = wire.map(Arc::new);
                g.seq += 1;
                g.scheduled = Some(fp);
                g.pending = Some((g.seq, snap.clone()));
                Some((g.seq, snap))
            }
        };
        let Some((seq, snap)) = next else {
            if now {
                self.write_pending_now(&st, &file);
            }
            return Some(());
        };
        if now {
            if let Err(e) = write_snap(&file, snap.as_deref(), seq, &self.committed) {
                self.failed(&st, &e);
            }
            return Some(());
        }
        let (com, weak) = (self.committed.clone(), Rc::downgrade(self));
        glib::spawn_future_local(async move {
            let err =
                match gio::spawn_blocking(move || write_snap(&file, snap.as_deref(), seq, &com))
                    .await
                {
                    Ok(Ok(())) => return,
                    Ok(Err(e)) => e,
                    Err(_) => "the writer panicked".into(),
                };
            if let Some(p) = weak.upgrade()
                && let Some(st) = p.state.upgrade()
            {
                p.failed(&st, &err);
            }
        });
        Some(())
    }
}

fn snapshot(
    last: &mut HashMap<PathBuf, Cached>,
    next_id: &mut u64,
    st: &WindowState,
) -> (Option<Wire>, Fingerprint) {
    let root = st.workspace.root().path().to_path_buf();
    let (mut ids, mut reviews, mut kept) = (Vec::new(), Vec::new(), HashMap::new());
    for d in review_ui::reviewed_documents(&st.workspace) {
        let Ok(rel) = d.path().strip_prefix(&root) else {
            continue;
        };
        let nf = review_ui::is_new_file(&d);
        let entry = if d.is_dirty() {
            last.get(d.path()).cloned()
        } else {
            d.review.borrow().as_ref().map(|r| {
                let key = Some((d.version(), r.generation(), nf));
                last.get(d.path())
                    .filter(|c| c.1 == key)
                    .cloned()
                    .unwrap_or_else(|| {
                        *next_id += 1;
                        (
                            *next_id,
                            key,
                            saved_arc(d.with_text(|t| r.to_persisted(rel.into(), t)), nf),
                        )
                    })
            })
        };
        if let Some(c) = entry {
            ids.push(c.0);
            reviews.push(c.2.clone());
            kept.insert(d.path().into(), c);
        }
    }
    *last = kept;
    let used: BTreeSet<u32> = reviews
        .iter()
        .flat_map(|r| r.review.attribution.iter().map(|a| a.turn))
        .collect();
    let turns = if used.is_empty() {
        Vec::new()
    } else {
        review_ui::turn_infos(st)
            .into_iter()
            .filter(|(t, _)| used.contains(t))
            .map(|(turn, i)| SavedTurn {
                turn,
                label: i.label,
                started_unix: i.started_unix,
                name: i.name,
                outside: i.outside,
            })
            .collect()
    };
    let fp = (root.clone(), ids, turns.clone());
    let wire = (!reviews.is_empty()).then_some(Wire {
        version: VERSION,
        root,
        turns,
        reviews,
    });
    (wire, fp)
}

async fn read(p: Rc<Persister>, ep: u64) {
    let Some(file) = p.state.upgrade().map(|s| p.file(&s)) else {
        return;
    };
    let res = match gio::File::for_path(&file).load_contents_future().await {
        Ok((b, _)) if !b.trim_ascii().is_empty() => parse(&b),
        Ok(_) => Ok(StateFile::default()),
        Err(e) if e.matches(gio::IOErrorEnum::NotFound) => Ok(StateFile::default()),
        Err(e) => Err(e.to_string()),
    };
    let saved = match res {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("cannot load review state {}: {e}", file.display());
            if p.active(ep, READING) {
                p.inner.borrow_mut().phase = UNREADABLE;
            }
            return;
        }
    };
    let Some(st) = p.active(ep, READING).then(|| p.state.upgrade()).flatten() else {
        return;
    };
    let (mut infos, mut max_t) = (BTreeMap::new(), 0);
    for t in saved.turns {
        max_t = max_t.max(t.turn);
        infos.insert(
            t.turn,
            TurnInfo {
                label: t.label,
                started_unix: t.started_unix,
                this_session: false,
                name: t.name,
                outside: t.outside,
            },
        );
    }
    for a in saved.reviews.iter().flat_map(|r| &r.review.attribution) {
        max_t = max_t.max(a.turn);
    }
    review_ui::restore_turns(&st, &infos, max_t);
    let wanted = {
        let mut g = p.inner.borrow_mut();
        (g.saved, g.phase) = (saved.reviews, LOADED);
        g.wanted
    };
    if wanted {
        p.want_restore();
    }
}

async fn apply(p: Rc<Persister>, ep: u64) {
    let (mut lost, mut rebased) = (Vec::new(), Vec::new());
    loop {
        let Some(rel) = p.inner.borrow().saved.last().map(|e| e.review.path.clone()) else {
            break;
        };
        let Some(st) = p.state.upgrade() else { return };
        let name = rel.display().to_string();
        let Ok(path) = st.workspace.root().resolve(&rel) else {
            p.inner.borrow_mut().saved.pop();
            lost.push((name, "it cannot be found"));
            continue;
        };
        let doc = st.workspace.get_or_load(&path).await.ok();
        if !p.active(ep, APPLYING) {
            return;
        }
        let entry = {
            let mut g = p.inner.borrow_mut();
            g.saved
                .iter()
                .rposition(|e| e.review.path == rel)
                .map(|i| g.saved.remove(i))
        };
        let Some(entry) = entry else { continue };
        let Some(doc) = doc else {
            if path.exists() {
                lost.push((name, "it cannot be read"));
            } else if !entry.new_file {
                lost.push((name, "it was deleted"));
            }
            continue;
        };
        let mut res = restorable(&doc, &entry).map(|r| (r, Arc::new(entry.clone())));
        if res.is_none() && doc.review.borrow().is_none() {
            if doc.is_dirty() {
                lost.push((name, "it has unsaved changes"));
            } else if doc.with_text(|t| fnv1a64(&[t.as_bytes()])) != entry.review.current_hash {
                let ag =
                    crate::agent::history::text_with_hash(&st, entry.review.current_hash).await;
                if !p.active(ep, APPLYING) {
                    return;
                }
                let ok = same_doc(&st, &doc) && doc.review.borrow().is_none() && !doc.is_dirty();
                match ag.filter(|_| ok) {
                    Some(ag) => {
                        res = doc.with_text(|d| rebase(&entry, &ag, d)).map(|r| {
                            let s = saved_arc(
                                doc.with_text(|t| r.to_persisted(rel.clone(), t)),
                                entry.new_file,
                            );
                            (r, s)
                        });
                        if res.is_some() {
                            rebased.push(name);
                        }
                    }
                    None => lost.push((name, "it was changed outside Lemma")),
                }
            }
        }
        match res {
            Some((rev, saved)) => {
                let n = rev.hunks().len();
                review_ui::adopt_review(&doc, rev);
                if saved.new_file {
                    review_ui::start_review(&doc, true);
                }
                let mut g = p.inner.borrow_mut();
                g.restored += n;
                g.remember(doc.path().into(), saved);
            }
            None if !doc.is_open() && doc.review.borrow().is_none() => st.workspace.release(&doc),
            None => {}
        }
    }
    if !p.active(ep, APPLYING) {
        return;
    }
    let (restored, extra) = {
        let mut g = p.inner.borrow_mut();
        g.phase = READY;
        (g.restored, std::mem::take(&mut g.lost))
    };
    lost.extend(extra);
    if let Some(st) = p.state.upgrade() {
        if restored > 0 {
            review_ui::announce_restored(&st, restored);
        }
        if !lost.is_empty() {
            let list = lost
                .iter()
                .map(|(n, w)| format!("{n} ({w})"))
                .collect::<Vec<_>>()
                .join(", ");
            sticky_toast(
                &st,
                format!(
                    "The pending changes to {list} could not be restored from your last session: what the agent changed there is no longer marked for review"
                ),
            );
        }
        if !rebased.is_empty() {
            let s = match rebased.as_slice() {
                [one] => format!("{one} was"),
                many => format!("{} were", many.join(", ")),
            };
            sticky_toast(
                &st,
                format!(
                    "{s} changed outside Lemma since your last session: those changes are under review too"
                ),
            );
        }
    }
    p.schedule();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[rustfmt::skip]
    fn root_hash_parse_and_atomic_write() {
        let dir = Path::new("/state/review");
        let (a, b) = (file_for_root(dir, Path::new("/home/u/thesis")), file_for_root(dir, Path::new("/home/u/paper")));
        assert!(a.parent() == Some(dir) && a.extension() == Some("json".as_ref()) && a.file_stem().map(|s| s.len()) == Some(16) && a != b);
        let b = parse(br#"[{"path":"m.tex","baseline":"a\n","current_hash":1,"created_unix":2}]"#).unwrap();
        assert!(b.reviews.len() == 1 && !b.reviews[0].new_file);
        let f = parse(br#"{"version":1,"root":"/p","turns":[{"turn":3,"label":1,"started_unix":5}],"reviews":[{"path":"x.tex","baseline":"","current_hash":0,"created_unix":0,"new_file":true}]}"#).unwrap();
        assert!(f.turns[0].turn == 3 && f.reviews[0].new_file && parse(b"{oops").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let tmp = crate::fsutil::private_temp_dir("lemma-persist-").unwrap();
            let (f, c) = (tmp.join("review").join("x.json"), Mutex::new(Committed::default()));
            write_state(&f, Some(b"two"), 2, &c).unwrap();
            write_state(&f, Some(b"one"), 1, &c).unwrap();
            assert_eq!(std::fs::read(&f).unwrap(), b"two");
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert!(mode(&f) == 0o600 && mode(f.parent().unwrap()) == 0o700);
            write_state(&f, None, 3, &c).unwrap();
            assert!(!f.exists());
            write_state(&f, None, 4, &c).unwrap();
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }
}
