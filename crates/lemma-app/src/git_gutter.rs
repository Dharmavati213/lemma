//! Git gutter renderer: shows added, changed, and deleted lines relative to `HEAD`.

use crate::document::{Document, ObserverId};
use crate::editor::{Editor, TexView, review_overlay::Palette};
use crate::{hooks::HookId, settings::ConfigFile, ui::Debouncer, weak_cb, window::WindowState};
use gtk::{gdk, glib, graphene, gsk, prelude::*, subclass::prelude::*};
use lemma_core::fnv1a64;
use similar::{Algorithm::Myers, DiffOp::*};
use sourceview5::{prelude::ViewExt as SvViewExt, subclass::prelude::*};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::rc::{Rc, Weak};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::SeqCst},
};
use std::time::{Duration, Instant};

pub const POSITION: i32 = -40;
pub const DIFF_DELAY: Duration = Duration::from_millis(150);
pub const REFRESH_DELAY: Duration = Duration::from_millis(250);
pub const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const DIFF_DEADLINE: Duration = Duration::from_millis(500);
const REHASH_LINES: u32 = 64;
const WIDTH: i32 = 6;

macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($vis:vis fn $name:ident($($arg:tt)*) $(-> $ret:ty)? { $($body:tt)* })*) => {
        $($vis fn $name($($arg)*) $(-> $ret)? { $($body)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkKind {
    Added,
    Changed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Off,
    Pending,
    OutsideRepository,
    Untracked,
    Tracked { in_head: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NoAnswer {
    Missing,
    TimedOut,
}

#[derive(Clone, Debug)]
enum Base {
    Untracked,
    Added,
    Text(Arc<[u64]>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RepoInfo(PathBuf, PathBuf, PathBuf);

structs! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Marks { pub lines: Vec<(Range<u32>, MarkKind)>, pub deleted: Vec<u32> }
    #[derive(Default)]
    struct Gutter { state: Weak<WindowState>, files: RefCell<Vec<Rc<Tracked>>>, repos: RefCell<HashMap<PathBuf, Rc<Repo>>>, dirs: RefCell<HashMap<PathBuf, Option<RepoInfo>>>, git_missing: Cell<bool>, discovering: Cell<u32>, saved_hook: Cell<Option<HookId>> }
    #[derive(Default)]
    struct RepoState { head: Option<Option<String>>, monitors: Vec<gio::FileMonitor>, refreshing: bool, again: bool }
    #[derive(Default)]
    struct TrackedState { repo: Option<Rc<Repo>>, rel: Option<String>, base: Option<(Option<String>, Base)>, observers: Vec<ObserverId>, hashes: Option<Vec<u64>>, dirty: Option<Range<u32>>, flags: (bool, bool, bool, bool, bool, bool), generation: u64, cost: Option<(Duration, Duration)> }
    struct Tracked { editor: Weak<Editor>, doc: Weak<Document>, path: PathBuf, renderer: GitGutterRenderer, view: glib::WeakRef<TexView>, diff_timer: Debouncer, st: RefCell<TrackedState> }
}
struct Repo(RepoInfo, Debouncer, RefCell<RepoState>);

static GIT_RUNS: AtomicU64 = AtomicU64::new(0);
static TIMEOUT_MS: AtomicU64 = AtomicU64::new(GIT_TIMEOUT.as_millis() as u64);
thread_local! { static GUTTERS: RefCell<Vec<Rc<Gutter>>> = const { RefCell::new(Vec::new()) }; }

impl Marks {
    one_liners! {
        pub fn is_empty(&self) -> bool { self.lines.is_empty() && self.deleted.is_empty() }
        pub fn kind_of(&self, line: u32) -> Option<MarkKind> { let (r, k) = self.lines.get(self.lines.partition_point(|(r, _)| r.end <= line))?; (r.start <= line).then_some(*k) }
        pub fn deleted_before(&self, line: u32) -> bool { self.deleted.binary_search(&line).is_ok() }
    }
    fn shift(&mut self, first: u32, removed: u32, added: u32) {
        body! {
            let (end, mv) = (first + removed, |l: u32| (l + added).saturating_sub(removed));
            for (r, _) in &mut self.lines {
                if r.start >= end {
                    *r = mv(r.start)..mv(r.end);
                } else if r.end > first {
                    if r.start >= first { r.start = r.start.min(first + added.max(1) - 1); }
                    r.end = mv(r.end.max(end)).max(r.start + 1);
                }
            }
            let mut w = 0;
            for i in 0..self.lines.len() {
                let (r, k) = self.lines[i].clone();
                if w > 0 && r.start < self.lines[w - 1].0.end {
                    self.lines[w - 1].0.end = self.lines[w - 1].0.end.max(r.end);
                } else {
                    self.lines[w] = (r, k);
                    w += 1;
                }
            }
            self.lines.truncate(w);
            for l in &mut self.deleted {
                *l = if *l >= end { mv(*l) } else if *l > first { first } else { *l };
            }
            self.deleted.dedup();
        }
    }
}

one_liners! {
    pub fn line_hashes(text: &str) -> Vec<u64> { text.split('\n').map(line_hash).collect() }
    pub fn compute_marks(old: &str, new: &str) -> Marks { diff_hashes(&line_hashes(old), &line_hashes(new)) }
    fn line_hash(line: &str) -> u64 { fnv1a64(&[line.strip_suffix('\r').unwrap_or(line).as_bytes()]) }
    pub fn git_runs() -> u64 { GIT_RUNS.load(SeqCst) }
    pub fn set_timeout(timeout: Option<Duration>) { TIMEOUT_MS.store(u64::try_from(timeout.unwrap_or(GIT_TIMEOUT).as_millis()).unwrap_or(u64::MAX), SeqCst); }
    fn git(dir: &Path, args: &[&str]) -> Result<(bool, Vec<u8>), NoAnswer> { GIT_RUNS.fetch_add(1, SeqCst); run_git(git_cmd(dir).args(args)) }
    fn git_path(rel: &str) -> String { if cfg!(windows) { rel.replace('\\', "/") } else { rel.to_owned() } }
    pub fn head_bytes(root: &Path, rel: &str) -> Option<Vec<u8>> { let (ok, out) = run_git(git_cmd(root).args(["show", &format!("HEAD:./{}", git_path(rel))])).ok()?; ok.then_some(out) }
    fn output_within(cmd: &mut Command, timeout: Duration) -> std::io::Result<Option<(ExitStatus, Vec<u8>)>> { let out = lemma_core::process::run_with_timeout(cmd, None, timeout, None)?; Ok(out.status.map(|s| (s, out.stdout))) }
    fn resolve_head(top: &Path) -> Result<Option<String>, NoAnswer> { let (ok, out) = git(top, &["rev-parse", "-q", "--verify", "HEAD^{commit}"])?; let oid = String::from_utf8_lossy(&out).trim().to_owned(); Ok((ok && !oid.is_empty()).then_some(oid)) }
    fn gutter_of(s: &WindowState) -> Option<Rc<Gutter>> { GUTTERS.with_borrow(|l| l.iter().find(|g| std::ptr::eq(g.state.as_ptr(), s)).cloned()) }
    fn tracked_of(ed: &Editor) -> Option<(Rc<Gutter>, Rc<Tracked>)> { GUTTERS.with_borrow(|l| l.iter().find_map(|g| Some((g.clone(), g.files.borrow().iter().find(|t| std::ptr::eq(t.editor.as_ptr(), ed))?.clone())))) }
    pub fn marks(editor: &Editor) -> Option<Marks> { Some(tracked_of(editor)?.1.renderer.imp().marks.borrow().clone()) }
    pub fn last_diff_cost(editor: &Editor) -> Option<(Duration, Duration)> { tracked_of(editor).and_then(|(_, t)| t.st.borrow().cost) }
    pub fn has_renderer(editor: &Editor) -> bool { tracked_of(editor).is_some_and(|(_, t)| t.st.borrow().flags.0) }
    pub fn refresh(state: &WindowState) { let Some(g) = gutter_of(state) else { return }; let rs: Vec<_> = g.repos.borrow().values().cloned().collect(); rs.iter().for_each(|r| { r.1.cancel(); g.refresh_repo(r); }); }
}

pub fn diff_hashes(old: &[u64], new: &[u64]) -> Marks {
    body! {
        let (dl, mut m, ln) = (Some(Instant::now() + DIFF_DEADLINE), Marks::default(), |i: usize| u32::try_from(i).unwrap_or(u32::MAX));
        for op in similar::capture_diff_slices_deadline(Myers, old, new, dl) {
            match op {
                Equal { .. } => {}
                Insert { new_index: i, new_len: n, .. } => m.lines.push((ln(i)..ln(i + n), MarkKind::Added)),
                Replace { old_len: o, new_index: i, new_len: n, .. } => {
                    let ch = o.min(n);
                    m.lines.push((ln(i)..ln(i + ch), MarkKind::Changed));
                    if n > ch { m.lines.push((ln(i + ch)..ln(i + n), MarkKind::Added)); }
                    if o > ch { m.deleted.push(ln(i + n)); }
                }
                Delete { new_index: i, .. } => m.deleted.push(ln(i)),
            }
        }
        m.deleted.dedup();
        m
    }
}

fn gutter_colors(dark: bool) -> [gdk::RGBA; 3] {
    body! {
        let p = if dark { [(87u8, 227u8, 137u8, 0.5), (98, 160, 234, 0.7), (246, 97, 81, 0.7)] } else { [(46, 194, 126, 0.55), (53, 132, 228, 0.55), (224, 27, 36, 0.5)] };
        p.map(|(r, g, b, a)| gdk::RGBA::new(r as f32 / 255., g as f32 / 255., b as f32 / 255., a))
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct GitGutterRenderer {
        pub marks: RefCell<Marks>,
        pub doc: RefCell<Weak<Document>>,
        colors: Cell<Option<[gdk::RGBA; 3]>>,
        last_line: Cell<Option<(u32, u32)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for GitGutterRenderer {
        const NAME: &'static str = "LemmaGitGutter";
        type Type = super::GitGutterRenderer;
        type ParentType = sourceview5::GutterRenderer;
    }
    impl ObjectImpl for GitGutterRenderer {}
    impl WidgetImpl for GitGutterRenderer {
        fn measure(&self, o: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            if o == gtk::Orientation::Horizontal {
                (WIDTH, WIDTH, -1, -1)
            } else {
                (0, 0, -1, -1)
            }
        }
    }
    impl GutterRendererImpl for GitGutterRenderer {
        fn begin(&self, lines: &sourceview5::GutterLines) {
            body! {
                let v = lines.view();
                let dark = match lines.buffer().downcast::<sourceview5::Buffer>() {
                    Ok(b) => Palette::new(v.downcast_ref::<TexView>(), &b).dark,
                    Err(_) => adw::StyleManager::default().is_dark(),
                };
                self.colors.set(Some(gutter_colors(dark)));
                self.last_line.set(None);
            }
        }
        fn query_data(&self, _: &sourceview5::GutterLines, _: u32) {}
        fn snapshot_line(&self, snap: &gtk::Snapshot, lines: &sourceview5::GutterLines, line: u32) {
            body! {
                let marks = self.marks.borrow();
                let (Some(cols), Some(doc)) = (self.colors.get(), self.doc.borrow().upgrade()) else { return };
                if marks.is_empty() { return; }
                let (view, iter) = (lines.view(), lines.iter_at_line(line));
                let dl = match self.last_line.get() {
                    Some((gl, dl)) if gl == line => dl,
                    Some((gl, dl)) if gl + 1 == line => { let mut p = iter; dl + u32::from(p.backward_char() && p.char() == '\n') }
                    _ => doc.line_index().line_of(doc.byte_offset(&iter)),
                };
                self.last_line.set(Some((line, dl)));
                let (kind, mut prev, mut end) = (marks.kind_of(dl), iter, iter);
                let above = marks.deleted_before(dl) && (!prev.backward_char() || prev.char() == '\n');
                if !end.ends_line() { end.forward_to_line_end(); }
                let last = doc.line_index().line_count().saturating_sub(1);
                let below = dl == last && end.is_end() && marks.deleted_before(last + 1);
                if kind.is_none() && !above && !below { return; }
                let shift = lines.line_yrange(line, sourceview5::GutterRendererAlignmentMode::Cell).0 - view.line_yrange(&iter).0;
                let top = (view.iter_location(&iter).y() + shift) as f32;
                let er = view.iter_location(&end);
                let bot = (er.y() + er.height() + shift) as f32;
                if let Some(k) = kind {
                    snap.append_color(&cols[usize::from(matches!(k, MarkKind::Changed))], &graphene::Rect::new(1.0, top, 3.0, (bot - top).max(1.0)));
                }
                if above || below {
                    thread_local! { static PATH: OnceCell<gsk::Path> = const { OnceCell::new() }; }
                    PATH.with(|cell| {
                        let path = cell.get_or_init(|| {
                            let b = gsk::PathBuilder::new();
                            b.move_to(0.0, -4.0);
                            b.line_to(5.0, 0.0);
                            b.line_to(0.0, 4.0);
                            b.close();
                            b.to_path()
                        });
                        for (want, y) in [(above, top), (below, bot)] {
                            if want {
                                snap.save();
                                snap.translate(&graphene::Point::new(0.0, y));
                                snap.append_fill(path, gsk::FillRule::Winding, &cols[2]);
                                snap.restore();
                            }
                        }
                    });
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct GitGutterRenderer(ObjectSubclass<imp::GitGutterRenderer>)
        @extends sourceview5::GutterRenderer, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}
impl GitGutterRenderer {
    fn set_marks(&self, marks: Marks) {
        if *self.imp().marks.borrow() != marks {
            self.imp().marks.replace(marks);
            self.queue_draw();
        }
    }
}

fn git_cmd(dir: &Path) -> Command {
    body! {
        let mut c = lemma_core::process::command("git");
        c.arg("-C").arg(dir).args(["--literal-pathspecs", "-c", "core.fsmonitor=false"]);
        for (k, v) in [("GIT_OPTIONAL_LOCKS", "0"), ("GIT_TERMINAL_PROMPT", "0"), ("GIT_NO_LAZY_FETCH", "1"), ("GIT_ALLOW_PROTOCOL", "none")] {
            c.env(k, v);
        }
        c
    }
}
fn run_git(cmd: &mut Command) -> Result<(bool, Vec<u8>), NoAnswer> {
    body! {
        let t = Duration::from_millis(TIMEOUT_MS.load(SeqCst));
        match output_within(cmd, t) {
            Ok(Some((st, out))) => Ok((st.success(), out)),
            Ok(None) => { tracing::warn!("git gutter: git timed out after {} s: {cmd:?}", t.as_secs_f32()); Err(NoAnswer::TimedOut) }
            Err(e) => { tracing::info!("git gutter: cannot run git: {e}"); Err(NoAnswer::Missing) }
        }
    }
}
fn discover(dir: &Path) -> Result<Option<RepoInfo>, ()> {
    body! {
        let args = ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-dir", "--git-common-dir"];
        let (ok, out) = match git(dir, &args) {
            Ok(r) => r,
            Err(NoAnswer::TimedOut) => return Ok(None),
            Err(NoAnswer::Missing) => return Err(()),
        };
        if !ok { return Ok(None); }
        let txt = String::from_utf8_lossy(&out);
        let mut ls = txt.lines().map(PathBuf::from);
        let (Some(top), Some(gd), Some(cd)) = (ls.next(), ls.next(), ls.next()) else { return Ok(None) };
        Ok((!top.as_os_str().is_empty()).then(|| RepoInfo(lemma_core::canonicalize(&top).unwrap_or(top), gd, cd)))
    }
}
fn read_base(top: &Path, rel: &str, head: Option<&str>, charset: Option<&str>) -> Base {
    body! {
        if let Some(h) = head {
            match git(top, &["cat-file", "blob", &format!("{h}:./{rel}")]) {
                Ok((true, b)) => return crate::saver::decode(&b, charset).map_or(Base::Untracked, |d| Base::Text(Arc::from(line_hashes(&d.text)))),
                Err(NoAnswer::TimedOut) => return Base::Untracked,
                Ok((false, _)) | Err(NoAnswer::Missing) => {}
            }
        }
        match git(top, &["ls-files", "--error-unmatch", "--", rel]) {
            Ok((true, _)) => Base::Added,
            _ => Base::Untracked,
        }
    }
}
async fn bg<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    gio::spawn_blocking(f).await.ok()
}

pub fn install(state: &Rc<WindowState>) {
    body! {
        let g = Rc::new(Gutter { state: Rc::downgrade(state), ..Default::default() });
        GUTTERS.with_borrow_mut(|l| l.push(g.clone()));
        g.saved_hook.set(Some(crate::saver::connect_saved(weak_cb!(&g, |g, p, _ok| g.saved(p)))));
        state.connect_config_changed(weak_cb!(&g, |g, _s, f| if f == ConfigFile::Config { g.config_changed(); }));
        state.window.connect_is_active_notify(weak_cb!(&g, |g, w| if w.is_active() {
            let rs: Vec<_> = g.repos.borrow().values().cloned().collect();
            rs.iter().for_each(|r| g.schedule_refresh(r));
        }));
        state.window.connect_destroy(weak_cb!(&g, |g, _w| g.close()));
    }
}
pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    body! {
        let Some(g) = gutter_of(state) else { return };
        let doc = editor.document();
        let renderer: GitGutterRenderer = glib::Object::new();
        renderer.imp().doc.replace(Rc::downgrade(doc));
        let t = Rc::new(Tracked { editor: Rc::downgrade(editor), doc: Rc::downgrade(doc), path: doc.path().to_path_buf(), renderer, view: editor.view().downgrade(), diff_timer: Debouncer::new(), st: RefCell::default() });
        let id = doc.connect_lines_changed(weak_cb!(&t, |t, f, rem, add| {
            t.lines_changed(f, rem, add);
            if rem != add { t.renderer.imp().marks.borrow_mut().shift(f, rem, add); }
            t.schedule_diff();
        }));
        t.st.borrow_mut().observers.push(id);
        g.files.borrow_mut().push(t.clone());
        if g.enabled() {
            if t.path.parent().and_then(|d| g.dirs.borrow().get(d).cloned()).flatten().is_some() { t.set_renderer(true); }
            g.locate(&t);
        }
    }
}
pub fn detach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    body! {
        let Some(g) = gutter_of(state) else { return };
        let t = {
            let mut fs = g.files.borrow_mut();
            fs.iter().position(|t| std::ptr::eq(t.editor.as_ptr(), Rc::as_ptr(editor))).map(|i| fs.remove(i))
        };
        if let Some(t) = t { t.release(editor.document()); g.prune_repos(); }
    }
}
pub fn status(editor: &Editor) -> Option<Status> {
    body! {
        let (g, t) = tracked_of(editor)?;
        if !g.enabled() { return Some(Status::Off); }
        let st = t.st.borrow();
        if st.flags.1 { return Some(Status::OutsideRepository); }
        Some(match &st.base {
            None => Status::Pending,
            Some((_, Base::Untracked)) => Status::Untracked,
            Some((_, Base::Added)) => Status::Tracked { in_head: false },
            Some((_, Base::Text(_))) => Status::Tracked { in_head: true },
        })
    }
}
pub fn is_idle(state: &WindowState) -> bool {
    body! {
        let Some(g) = gutter_of(state) else { return true };
        let en = g.enabled();
        let fs = g.files.borrow().iter().all(|t| {
            let s = t.st.borrow();
            !s.flags.2 && !s.flags.4 && !t.diff_timer.is_pending() && (s.flags.1 || s.base.is_some() || !en)
        });
        let rs = g.repos.borrow().values().all(|r| !r.2.borrow().refreshing && !r.1.is_pending());
        g.discovering.get() == 0 && fs && rs
    }
}

impl Gutter {
    one_liners! {
        fn enabled(&self) -> bool { !self.git_missing.get() && self.state.upgrade().is_some_and(|s| s.config.git.gutter) }
        fn no_git(&self) { if !self.git_missing.replace(true) { tracing::info!("git gutter: git is not available; the gutter is off"); } let files = self.files.borrow().clone(); files.iter().for_each(|t| t.set_renderer(false)); }
        fn saved(self: &Rc<Self>, path: &Path) { let repo = self.files.borrow().iter().find(|t| t.path == path).and_then(|t| t.st.borrow().repo.clone()); if let Some(r) = repo { self.schedule_refresh(&r); } }
    }

    fn locate(self: &Rc<Self>, tracked: &Rc<Tracked>) {
        body! {
            let Some(dir) = tracked.path.parent().map(Path::to_path_buf) else { return };
            let cached = self.dirs.borrow().get(&dir).cloned();
            if let Some(info) = cached { return self.located(tracked, info); }
            self.discovering.set(self.discovering.get() + 1);
            let (w, tw) = (Rc::downgrade(self), Rc::downgrade(tracked));
            glib::spawn_future_local(async move {
                let probe = dir.clone();
                let found = bg(move || discover(&probe)).await.unwrap_or(Ok(None));
                let Some(g) = w.upgrade() else { return };
                g.discovering.set(g.discovering.get().saturating_sub(1));
                let Ok(info) = found else { return g.no_git() };
                g.dirs.borrow_mut().insert(dir, info.clone());
                if let Some(t) = tw.upgrade().filter(|t| g.enabled() && !t.is_detached()) { g.located(&t, info); }
            });
        }
    }

    fn located(self: &Rc<Self>, t: &Rc<Tracked>, info: Option<RepoInfo>) {
        body! {
            let rel = info.as_ref().and_then(|i| t.path.strip_prefix(&i.0).ok()?.to_str().map(git_path));
            let (Some(info), Some(rel)) = (info, rel) else {
                t.st.borrow_mut().flags.1 = true;
                t.set_renderer(false);
                return t.renderer.set_marks(Marks::default());
            };
            let repo = self.repo(info);
            { let mut st = t.st.borrow_mut(); (st.rel, st.repo) = (Some(rel), Some(repo.clone())); }
            let has_head = repo.2.borrow().head.is_some();
            if has_head { self.load_base(t, &repo); } else { self.refresh_repo(&repo); }
        }
    }

    fn repo(self: &Rc<Self>, info: RepoInfo) -> Rc<Repo> {
        body! {
            if let Some(r) = self.repos.borrow().get(&info.0) { return r.clone(); }
            let repo = Rc::new(Repo(info.clone(), Debouncer::new(), RefCell::default()));
            let (a, b) = (&info.1, &info.2);
            let mut dirs = vec![a.clone(), b.join("refs/heads"), a.join("logs")];
            if b != a { dirs.push(b.clone()); }
            let fl = gio::FileMonitorFlags::WATCH_MOVES;
            for dir in dirs {
                let Ok(mon) = gio::File::for_path(&dir).monitor_directory(fl, gio::Cancellable::NONE) else { continue };
                let in_refs = dir.ends_with("refs/heads");
                let (w, rw) = (Rc::downgrade(self), Rc::downgrade(&repo));
                mon.connect_changed(move |_, file, other, _| {
                    let rel = |f: &gio::File| f.basename().is_some_and(|n| {
                        let s = n.to_string_lossy();
                        !s.ends_with(".lock") && (in_refs || matches!(&*s, "HEAD" | "index" | "packed-refs"))
                    });
                    if (rel(file) || other.is_some_and(rel)) && let (Some(g), Some(r)) = (w.upgrade(), rw.upgrade()) {
                        g.schedule_refresh(&r);
                    }
                });
                repo.2.borrow_mut().monitors.push(mon);
            }
            self.repos.borrow_mut().insert(info.0, repo.clone());
            repo
        }
    }

    fn prune_repos(&self) {
        body! {
            let used: Vec<_> = self.files.borrow().iter().filter_map(|t| Some(t.st.borrow().repo.as_ref()?.0.0.clone())).collect();
            let mut gone = Vec::new();
            self.repos.borrow_mut().retain(|k, r| { let keep = used.contains(k); if !keep { gone.push(r.clone()); } keep });
            gone.iter().for_each(|r| r.stop());
        }
    }

    fn schedule_refresh(self: &Rc<Self>, repo: &Rc<Repo>) {
        if self.enabled() {
            let (w, rw) = (Rc::downgrade(self), Rc::downgrade(repo));
            repo.1.trigger(REFRESH_DELAY, move || {
                if let (Some(g), Some(r)) = (w.upgrade(), rw.upgrade()) {
                    g.refresh_repo(&r);
                }
            });
        }
    }

    fn refresh_repo(self: &Rc<Self>, repo: &Rc<Repo>) {
        body! {
            if !self.enabled() { return; }
            { let mut st = repo.2.borrow_mut(); if st.refreshing { st.again = true; return; } st.refreshing = true; }
            let (w, rw, top) = (Rc::downgrade(self), Rc::downgrade(repo), repo.0.0.clone());
            glib::spawn_future_local(async move {
                let head = bg(move || resolve_head(&top)).await.unwrap_or(Err(NoAnswer::Missing));
                let (Some(g), Some(r)) = (w.upgrade(), rw.upgrade()) else { return };
                r.2.borrow_mut().refreshing = false;
                let fs: Vec<_> = g.files.borrow().iter().filter(|t| t.in_repo(&r)).cloned().collect();
                match head {
                    Err(NoAnswer::Missing) => g.no_git(),
                    Err(NoAnswer::TimedOut) => for t in fs {
                        if t.st.borrow().base.is_none() { t.set_base(None, Base::Untracked, g.enabled()); }
                    },
                    Ok(head) => {
                        let moved = { let mut st = r.2.borrow_mut(); let m = st.head.as_ref() != Some(&head); st.head = Some(head); m };
                        for t in fs {
                            let has_text = matches!(t.st.borrow().base, Some((_, Base::Text(_))));
                            if moved || !has_text { g.load_base(&t, &r); }
                        }
                    }
                }
                if std::mem::take(&mut r.2.borrow_mut().again) { g.refresh_repo(&r); }
            });
        }
    }

    fn load_base(self: &Rc<Self>, tracked: &Rc<Tracked>, repo: &Rc<Repo>) {
        body! {
            let Some(head) = repo.2.borrow().head.clone() else { return };
            let rel = {
                let mut st = tracked.st.borrow_mut();
                let Some(rel) = st.rel.clone() else { return };
                if st.flags.2 { st.flags.3 = true; return; }
                st.flags.2 = true;
                rel
            };
            let cs = tracked.doc.upgrade().and_then(|d| d.charset());
            let (top, wanted, w, tw) = (repo.0.0.clone(), head.clone(), Rc::downgrade(self), Rc::downgrade(tracked));
            glib::spawn_future_local(async move {
                let base = bg(move || read_base(&top, &rel, head.as_deref(), cs.as_deref())).await.unwrap_or(Base::Untracked);
                let (Some(g), Some(t)) = (w.upgrade(), tw.upgrade()) else { return };
                let (again, repo_now) = { let mut st = t.st.borrow_mut(); st.flags.2 = false; (std::mem::take(&mut st.flags.3), st.repo.clone()) };
                if t.is_detached() { return; }
                let cur = repo_now.as_ref().and_then(|r| r.2.borrow().head.clone());
                if again || cur.as_ref() != Some(&wanted) {
                    if let Some(r) = repo_now { g.load_base(&t, &r); }
                    return;
                }
                t.set_base(wanted, base, g.enabled());
            });
        }
    }

    fn config_changed(self: &Rc<Self>) {
        body! {
            let files = self.files.borrow().clone();
            if !self.enabled() { return files.iter().for_each(|t| t.set_renderer(false)); }
            for t in files {
                let (ins, trk, out, repo) = {
                    let st = t.st.borrow();
                    (st.flags.0, matches!(st.base, Some((_, Base::Added | Base::Text(_)))), st.flags.1, st.repo.clone())
                };
                if ins { continue; }
                if trk { t.set_renderer(true); }
                match repo {
                    Some(r) => self.schedule_refresh(&r),
                    None if !out => self.locate(&t),
                    None => {}
                }
                t.diff_now();
            }
        }
    }

    fn close(&self) {
        body! {
            if let Some(h) = self.saved_hook.take() { crate::saver::disconnect_saved(h); }
            let fs: Vec<_> = self.files.borrow_mut().drain(..).collect();
            for t in fs { if let Some(d) = t.doc.upgrade() { t.release(&d); } }
            let rs: Vec<_> = self.repos.borrow_mut().drain().map(|(_, r)| r).collect();
            rs.iter().for_each(|r| r.stop());
            GUTTERS.with_borrow_mut(|l| l.retain(|g| !std::ptr::eq(Rc::as_ptr(g), self)));
        }
    }
}

impl Repo {
    fn stop(&self) {
        self.1.cancel();
        let mons = std::mem::take(&mut self.2.borrow_mut().monitors);
        mons.into_iter().for_each(|m| {
            m.cancel();
        });
    }
}

impl Tracked {
    one_liners! {
        fn in_repo(&self, r: &Rc<Repo>) -> bool { self.st.borrow().repo.as_ref().is_some_and(|x| Rc::ptr_eq(x, r)) }
        fn is_detached(&self) -> bool { self.view.upgrade().is_none() || self.editor.upgrade().is_none() }
        fn release(&self, doc: &Document) { self.set_renderer(false); self.diff_timer.cancel(); let obs = std::mem::take(&mut *self.st.borrow_mut()).observers; obs.into_iter().for_each(|id| doc.disconnect(id)); self.renderer.imp().marks.replace(Marks::default()); }
        fn schedule_diff(self: &Rc<Self>) { let ok = { let st = self.st.borrow(); st.base.is_some() && st.flags.0 }; if ok { self.diff_timer.trigger(DIFF_DELAY, weak_cb!(self, |t| t.diff_now())); } }
    }

    fn set_renderer(&self, on: bool) {
        body! {
            if self.st.borrow().flags.0 == on { return; }
            let Some(v) = self.view.upgrade() else { self.st.borrow_mut().flags.0 = false; return; };
            let g = SvViewExt::gutter(&v, gtk::TextWindowType::Left);
            if on { g.insert(&self.renderer, POSITION); } else { g.remove(&self.renderer); }
            self.st.borrow_mut().flags.0 = on;
        }
    }

    fn set_base(self: &Rc<Self>, head: Option<String>, base: Base, enabled: bool) {
        body! {
            let tracked = matches!(base, Base::Added | Base::Text(_));
            {
                let mut st = self.st.borrow_mut();
                (st.base, st.generation) = (Some((head, base)), st.generation + 1);
                if enabled && !tracked { (st.hashes, st.dirty) = (None, None); }
            }
            if enabled {
                self.set_renderer(tracked);
                if tracked { self.diff_now(); } else { self.renderer.set_marks(Marks::default()); }
            }
        }
    }

    /// Defers line hashing out of the synchronous keystroke callback by recording only the dirty range.
    fn lines_changed(&self, first: u32, removed: u32, added: u32) {
        body! {
            let mut st = self.st.borrow_mut();
            let Some(lines) = st.hashes.as_mut() else { return };
            let (f, rem, add) = (first as usize, removed as usize, added as usize);
            if f + rem > lines.len() || added > REHASH_LINES { (st.hashes, st.dirty) = (None, None); return; }
            if rem != add { lines.splice(f..f + rem, std::iter::repeat_n(0u64, add)); }
            let end = first + removed;
            let mv = |l: u32| if l >= end { (l + added).saturating_sub(removed) } else if l > first { first } else { l };
            let next = match &st.dirty {
                Some(d) => mv(d.start).min(first)..mv(d.end).max(first + added),
                None => first..first + added,
            };
            if next.end.saturating_sub(next.start) > REHASH_LINES { (st.hashes, st.dirty) = (None, None); } else { st.dirty = Some(next); }
        }
    }

    fn current_hashes(&self, doc: &Document) -> Vec<u64> {
        body! {
            let count = doc.line_index().line_count() as usize;
            let mut st = self.st.borrow_mut();
            if st.hashes.as_ref().is_none_or(|h| h.len() != count) {
                (st.hashes, st.dirty) = (Some(doc.with_text(line_hashes)), None);
            } else if let Some(r) = st.dirty.take() && let Some(lines) = st.hashes.as_mut() {
                for l in r.start..r.end.min(lines.len() as u32) { lines[l as usize] = doc.line_text(l).map_or(0, |t| line_hash(&t)); }
            }
            st.hashes.clone().unwrap_or_default()
        }
    }

    fn diff_now(self: &Rc<Self>) {
        body! {
            self.diff_timer.cancel();
            let Some(doc) = self.doc.upgrade() else { return };
            let (base, g) = {
                let mut st = self.st.borrow_mut();
                if !st.flags.0 { return; }
                let base = match &st.base {
                    None => return,
                    Some((_, Base::Untracked)) => { drop(st); return self.renderer.set_marks(Marks::default()); }
                    Some((_, Base::Added)) => None,
                    Some((_, Base::Text(lines))) => Some(lines.clone()),
                };
                if st.flags.4 { st.flags.5 = true; return; }
                st.flags.4 = true;
                (base, st.generation)
            };
            let (t0, lines) = (Instant::now(), self.current_hashes(&doc));
            let base = base.unwrap_or_else(|| { let e = line_hash(""); Arc::from(if lines.last() == Some(&e) { vec![e] } else { Vec::new() }) });
            let (ver, main_t, w) = (doc.version(), t0.elapsed(), Rc::downgrade(self));
            glib::spawn_future_local(async move {
                let res = bg(move || { let t = Instant::now(); (diff_hashes(&base, &lines), t.elapsed()) }).await;
                let Some(t) = w.upgrade() else { return };
                let cur = t.doc.upgrade().is_some_and(|d| d.version() == ver);
                let (apply, again) = {
                    let mut st = t.st.borrow_mut();
                    st.flags.4 = false;
                    let m = res.map(|(m, jobs)| { st.cost = Some((main_t, jobs)); m });
                    let apply = (cur && st.generation == g && st.flags.0).then_some(m).flatten();
                    if !cur { st.flags.5 = true; }
                    (apply, std::mem::take(&mut st.flags.5))
                };
                if let Some(m) = apply { t.renderer.set_marks(m); }
                if again && !t.diff_timer.is_pending() { t.diff_now(); }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(m: &Marks, lines: u32) -> String {
        (0..=lines)
            .map(|l| {
                format!(
                    "{}{}",
                    if m.deleted_before(l) { "^" } else { "" },
                    match m.kind_of(l) {
                        Some(MarkKind::Added) => 'A',
                        Some(MarkKind::Changed) => 'C',
                        None => '.',
                    }
                )
            })
            .collect()
    }

    #[test]
    fn marks_paths_line_ends_and_shift() {
        body! {
            assert_eq!(git_path("ch/a.tex"), "ch/a.tex");
            #[cfg(windows)]
            assert_eq!(git_path(r"ch\sub\a.tex"), "ch/sub/a.tex");
            let old = "a\nb\nc\nd\ne\n";
            assert!(compute_marks(old, old).is_empty());
            for (new, n, exp) in [("a\nB\nnew\nc\ne\n", 5, ".CA.^.."), ("a\nBC\nd\ne\n", 4, ".C^..."), ("a\nb\nx\ny\nc\nd\ne\n", 7, "..AA...."), ("a\nb\ne\n", 3, "..^..")] {
                assert_eq!(kinds(&compute_marks(old, new), n), exp);
            }
            assert!(compute_marks(old, "b\nc\nd\ne\n").deleted_before(0) && compute_marks("a\nb", "a").deleted_before(1));
            assert_eq!(kinds(&compute_marks("", "x\ny\n"), 2), "AA.");
            assert!(compute_marks("a\nb\n", "a\r\nb\r\n").is_empty());
            assert_eq!(compute_marks("a\r\nb\r\n", "a\r\nB\r\n").lines, &[(1..2, MarkKind::Changed)]);
            let mut m = Marks { lines: vec![(2..4, MarkKind::Changed), (8..9, MarkKind::Added)], deleted: vec![6, 10] };
            m.shift(0, 1, 3);
            assert_eq!((&m.lines[..], &m.deleted[..]), (&[(4..6, MarkKind::Changed), (10..11, MarkKind::Added)][..], &[8, 12][..]));
            m.shift(9, 3, 1);
            assert_eq!((&m.lines[..], &m.deleted[..]), (&[(4..6, MarkKind::Changed), (9..10, MarkKind::Added)][..], &[8, 10][..]));
            m.shift(20, 1, 2);
            assert_eq!(m.lines[0], (4..6, MarkKind::Changed));
        }
    }

    #[cfg(unix)]
    #[test]
    fn hung_commands_are_killed_with_their_children() {
        body! {
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("child.pid");
            let mut hung = Command::new("sh");
            hung.args(["-c", &format!("sleep 600 & echo $! > '{}'; wait", pid_file.display())]);
            let t0 = Instant::now();
            assert!(output_within(&mut hung, Duration::from_millis(300)).unwrap().is_none() && t0.elapsed() < Duration::from_secs(5));
            let child: libc::pid_t = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
            let dl = Instant::now() + Duration::from_secs(5);
            let gone = || !std::fs::read_to_string(format!("/proc/{child}/stat")).is_ok_and(|s| !s.contains(") Z "));
            while !gone() && Instant::now() < dl { std::thread::sleep(Duration::from_millis(10)); }
            if cfg!(target_os = "linux") { assert!(gone(), "the hung command's child still runs"); }
            let mut big = Command::new("sh");
            big.args(["-c", "head -c 1000000 /dev/zero; exit 3"]);
            let (st, bytes) = output_within(&mut big, Duration::from_secs(20)).unwrap().unwrap();
            assert_eq!((st.code(), bytes.len()), (Some(3), 1_000_000));
            assert!(output_within(&mut Command::new("/nonexistent/git"), Duration::from_secs(1)).is_err());
        }
    }

    #[test]
    fn large_rewrites_end_within_the_deadline() {
        body! {
            let old: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
            let new: String = (0..20_000).map(|i| format!("other {}\n", i * 7)).collect();
            let t0 = Instant::now();
            assert!(!compute_marks(&old, &new).is_empty() && t0.elapsed() < DIFF_DEADLINE * 4);
        }
    }
}
