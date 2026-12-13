//! Searching a project on a thread of its own, streaming the results ([`Searcher`]).

use crate::query::Matcher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Extensions of the files found by walking the project directory (the project graph's files
/// and the live documents are searched whatever their extension).
const EXTENSIONS: &[&str] = &["tex", "bib", "sty", "cls", "md"];

/// Batches the channel holds before the search thread waits for the receiver.
const CHANNEL_CAPACITY: usize = 4;

/// What a search looks through, in this order: `files`, then the files under `root` with one
/// of the searched extensions (`.tex`, `.bib`, `.sty`, `.cls`, `.md`), then the remaining `live`
/// documents. Each file is searched once.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    /// The directory to walk (breadth first, each directory in name order), skipping hidden
    /// files and directories (`.git`, `.build`), symbolic links and `skip_dirs`. `None`: no walk.
    pub root: Option<PathBuf>,
    /// Files searched first, in this order: the project graph in include order.
    pub files: Vec<PathBuf>,
    /// The text of open documents: searched instead of their file on disk.
    pub live: Vec<(PathBuf, Arc<str>)>,
    /// Directories the walk leaves out (absolute), such as the build output directory.
    pub skip_dirs: Vec<PathBuf>,
}

/// Bounds of one search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The search stops at the line where the count of matches reaches this
    /// ([`Summary::capped`], [`FileMatches::complete`]).
    pub max_matches: usize,
    /// Larger files on disk are skipped ([`Summary::skipped_large`]).
    pub max_file_bytes: u64,
    /// The walk stops after considering this many directory entries or directories
    /// ([`Summary::walk_truncated`]).
    pub max_walk_entries: usize,
    pub max_walk_dirs: usize,
    /// A batch is sent once it holds this many lines with matches…
    pub batch_lines: usize,
    /// …or this long after the previous one (the first file with matches goes at once).
    pub batch_interval: Duration,
    /// Longer lines are shortened to about this many bytes around their first match
    /// ([`LineMatch::text`]).
    pub line_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_matches: 20_000,
            max_file_bytes: 8 << 20,
            max_walk_entries: 50_000,
            max_walk_dirs: 4_000,
            batch_lines: 256,
            batch_interval: Duration::from_millis(30),
            line_bytes: 1024,
        }
    }
}

/// The matches in one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMatches {
    pub path: PathBuf,
    /// The text searched was a live document's ([`Scope::live`]), not the file on disk.
    pub live: bool,
    /// The lines with matches, in order.
    pub lines: Vec<LineMatch>,
    /// The matches in `lines`.
    pub matches: usize,
    /// False when [`Limits::max_matches`] was reached in this file: its later lines were not
    /// searched.
    pub complete: bool,
}

/// One line with matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineMatch {
    /// 0-based line number.
    pub line: u32,
    /// Byte offset of the line's start in the text searched.
    pub offset: usize,
    /// The line, without its line terminator (`\r\n` or `\n`); a line longer than
    /// [`Limits::line_bytes`] is cut to about that around its first match.
    pub text: String,
    /// Byte offset of `text` in the line (0 unless the line was cut before it).
    pub text_start: usize,
    /// `text` stops before the end of the line.
    pub cut_end: bool,
    /// The matches within `text`, as byte ranges of `text`.
    pub ranges: Vec<Range<usize>>,
    /// The matches in the whole line (`ranges` may leave out some of a cut line).
    pub matches: usize,
    /// The first match, as a byte range of the line (always within `text`).
    pub first: Range<usize>,
}

/// What a finished search saw.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub files_searched: usize,
    pub files_with_matches: usize,
    pub lines: usize,
    pub matches: usize,
    /// Files on disk skipped because they hold a NUL byte.
    pub skipped_binary: usize,
    /// Files on disk skipped because they are larger than [`Limits::max_file_bytes`].
    pub skipped_large: usize,
    /// Files that could not be read.
    pub unreadable: usize,
    /// [`Limits::max_matches`] was reached: later lines and files were not searched.
    pub capped: bool,
    /// The walk stopped at [`Limits::max_walk_entries`] or [`Limits::max_walk_dirs`].
    pub walk_truncated: bool,
    pub elapsed: Duration,
}

/// What a search sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Files with matches, in search order.
    Files(Vec<FileMatches>),
    /// The search finished (the last event).
    Done(Summary),
}

/// Shared synchronization state between [`Searcher`]/[`Search`] handles and the worker thread.
struct Core {
    generation: AtomicU64,
    state: Mutex<WorkerState>,
    wake: Condvar,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct WorkerState {
    /// Latest queued job waiting for the worker thread (latest wins).
    pending: Option<Job>,
    /// Sender of the job currently executing on the worker thread so cancellation can close it
    /// immediately to wake a blocked `send_blocking`.
    running_tx: Option<async_channel::Sender<Event>>,
    shutdown: bool,
}

/// Owns the persistent `"lemma-search"` worker thread for one [`Searcher`] (shared across clones
/// and live [`Search`] handles so temporary `Searcher::new().start(...).wait()` keeps the worker
/// alive until the search finishes, then joins it on `Drop`).
#[derive(Debug)]
struct Shared {
    core: Arc<Core>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            core: Arc::new(Core {
                generation: AtomicU64::new(0),
                state: Mutex::new(WorkerState::default()),
                wake: Condvar::new(),
            }),
            thread: Mutex::new(None),
        }
    }

    /// Lazily spawns the single persistent `"lemma-search"` worker thread.
    fn ensure_thread(&self) -> bool {
        let mut slot = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return true;
        }
        let core = Arc::clone(&self.core);
        match std::thread::Builder::new()
            .name("lemma-search".into())
            .spawn(move || worker_loop(core))
        {
            Ok(handle) => {
                *slot = Some(handle);
                true
            }
            Err(_) => false,
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.core.generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut st = self
                .core
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.shutdown = true;
            if let Some(pending) = st.pending.take() {
                pending.tx.close();
            }
            if let Some(tx) = st.running_tx.take() {
                tx.close();
            }
        }
        self.core.wake.notify_one();
        if let Some(handle) = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }
}

/// Starts searches; the latest one wins. Cloning shares the same persistent worker thread and
/// "latest" generation (one `Searcher` per search box).
#[derive(Clone, Debug)]
pub struct Searcher {
    shared: Arc<Shared>,
}

impl Default for Searcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Searcher {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared::new()),
        }
    }

    /// Starts searching `scope` with `matcher` on this searcher's persistent worker thread,
    /// cancelling the search this searcher started before. The results stream through
    /// [`Search::events`].
    pub fn start(&self, matcher: Matcher, scope: Scope, limits: Limits) -> Search {
        let id = self.shared.core.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = async_channel::bounded(CHANNEL_CAPACITY);
        if self.shared.ensure_thread() {
            let job = Job {
                id,
                core: Arc::clone(&self.shared.core),
                matcher,
                scope,
                limits,
                tx,
            };
            let mut st = self
                .shared
                .core
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(old) = st.pending.replace(job) {
                old.tx.close();
            }
            if let Some(running_tx) = st.running_tx.take() {
                running_tx.close();
            }
            drop(st);
            self.shared.core.wake.notify_one();
        }
        // If the worker thread could not start, `tx` is dropped here and `rx` closes without `Done`.
        Search {
            id,
            events: rx,
            shared: Arc::clone(&self.shared),
        }
    }

    /// Cancels the running search, if any.
    pub fn cancel(&self) {
        self.shared.core.generation.fetch_add(1, Ordering::SeqCst);
        let mut st = self
            .shared
            .core
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(old) = st.pending.take() {
            old.tx.close();
        }
        if let Some(running_tx) = st.running_tx.take() {
            running_tx.close();
        }
    }
}

/// A running search (see [`Searcher::start`]).
#[derive(Debug)]
pub struct Search {
    id: u64,
    /// Declared before `shared` so dropping a `Search` closes its channel before `Shared::drop`
    /// joins the worker thread.
    events: async_channel::Receiver<Event>,
    shared: Arc<Shared>,
}

impl Search {
    /// The results: [`Event::Files`] batches, then [`Event::Done`], then the channel closes. A
    /// cancelled search (or one whose thread could not start) closes it without `Done`.
    /// Dropping the receiver stops the search too.
    pub fn events(&self) -> &async_channel::Receiver<Event> {
        &self.events
    }

    /// True while no later search of the same [`Searcher`] started and it was not cancelled.
    pub fn is_current(&self) -> bool {
        self.shared.core.generation.load(Ordering::SeqCst) == self.id
    }

    /// Cancels this search (if it is still the current one).
    pub fn cancel(&self) {
        if self
            .shared
            .core
            .generation
            .compare_exchange(self.id, self.id + 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.events.close();
        }
    }

    /// Waits for the whole result (blocking): the files in order, and the summary unless the
    /// search was cancelled.
    pub fn wait(self) -> (Vec<FileMatches>, Option<Summary>) {
        let mut files = Vec::new();
        let mut summary = None;
        while let Ok(event) = self.events.recv_blocking() {
            match event {
                Event::Files(batch) => files.extend(batch),
                Event::Done(s) => summary = Some(s),
            }
        }
        (files, summary)
    }
}

fn worker_loop(core: Arc<Core>) {
    loop {
        let job = {
            let mut st = core.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.running_tx = None;
            loop {
                if let Some(job) = st.pending.take() {
                    st.running_tx = Some(job.tx.clone());
                    break job;
                }
                if st.shutdown {
                    return;
                }
                st = core.wake.wait(st).unwrap_or_else(PoisonError::into_inner);
            }
        };
        let tx = job.tx.clone();
        job.run();
        tx.close();
    }
}

struct Job {
    id: u64,
    core: Arc<Core>,
    matcher: Matcher,
    scope: Scope,
    limits: Limits,
    tx: async_channel::Sender<Event>,
}

/// The search thread's state while it runs.
struct Run<'a> {
    job: &'a Job,
    live: HashMap<&'a Path, &'a Arc<str>>,
    seen: HashSet<PathBuf>,
    batch: Vec<FileMatches>,
    batch_lines: usize,
    last_sent: Option<Instant>,
    summary: Summary,
}

impl Job {
    fn cancelled(&self) -> bool {
        self.core.generation.load(Ordering::Relaxed) != self.id
    }

    /// Sends `event`, blocking while the channel is full (the receiver is behind). Wakes
    /// immediately and returns `false` when the receiver drops/closes or the search is cancelled.
    fn send(&self, event: Event) -> bool {
        if self.cancelled() {
            return false;
        }
        self.tx.send_blocking(event).is_ok()
    }

    fn run(self) {
        let started = Instant::now();
        let mut run = Run {
            job: &self,
            live: self
                .scope
                .live
                .iter()
                .map(|(p, t)| (p.as_path(), t))
                .collect(),
            seen: HashSet::new(),
            batch: Vec::new(),
            batch_lines: 0,
            last_sent: None,
            summary: Summary::default(),
        };
        let finished = run.all().is_continue() || run.summary.capped;
        if !finished || self.cancelled() {
            return;
        }
        if !run.batch.is_empty() {
            let batch = std::mem::take(&mut run.batch);
            if !self.send(Event::Files(batch)) {
                return;
            }
        }
        let mut summary = run.summary;
        summary.elapsed = started.elapsed();
        self.send(Event::Done(summary));
    }
}

impl Run<'_> {
    /// Visits every file in scope order; `Break` when cancelled, capped or disconnected.
    fn all(&mut self) -> ControlFlow<()> {
        let job = self.job;
        for path in &job.scope.files {
            self.visit(path)?;
        }
        if let Some(root) = &job.scope.root {
            self.walk(root)?;
        }
        for (path, _) in &job.scope.live {
            self.visit(path)?;
        }
        ControlFlow::Continue(())
    }

    fn walk(&mut self, root: &Path) -> ControlFlow<()> {
        let limits = &self.job.limits;
        let skip = &self.job.scope.skip_dirs;
        let mut queue = VecDeque::from([root.to_path_buf()]);
        let (mut dirs, mut entries_seen) = (0usize, 0usize);
        while let Some(dir) = queue.pop_front() {
            if dirs >= limits.max_walk_dirs {
                self.summary.walk_truncated = true;
                break;
            }
            dirs += 1;
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                entries_seen += 1;
                if entries_seen > limits.max_walk_entries {
                    self.summary.walk_truncated = true;
                    return ControlFlow::Continue(());
                }
                if entry.file_name().as_encoded_bytes().starts_with(b".") {
                    continue;
                }
                // `file_type` does not follow symbolic links, which could leave the project.
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() {
                    if !skip.contains(&path) {
                        queue.push_back(path);
                    }
                } else if kind.is_file() && has_search_extension(&path) {
                    self.visit(&path)?;
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn visit(&mut self, path: &Path) -> ControlFlow<()> {
        let job = self.job;
        if job.cancelled() {
            return ControlFlow::Break(());
        }
        if !self.seen.insert(path.to_path_buf()) {
            return ControlFlow::Continue(());
        }
        let (text, live) = match self.live.get(path) {
            Some(text) => (std::borrow::Cow::Borrowed(&***text), true),
            None => match read(path, job.limits.max_file_bytes) {
                Ok(text) => (std::borrow::Cow::Owned(text), false),
                Err(Skip::Large) => {
                    self.summary.skipped_large += 1;
                    return ControlFlow::Continue(());
                }
                Err(Skip::Binary) => {
                    self.summary.skipped_binary += 1;
                    return ControlFlow::Continue(());
                }
                Err(Skip::Unreadable) => {
                    self.summary.unreadable += 1;
                    return ControlFlow::Continue(());
                }
            },
        };
        self.summary.files_searched += 1;
        let mut lines = Vec::new();
        let mut matches = 0;
        let mut checked = 0u32;
        let room = job.limits.max_matches.saturating_sub(self.summary.matches);
        let flow = job.matcher.for_each_line(&text, |hits| {
            checked += 1;
            if checked.is_multiple_of(512) && job.cancelled() {
                return ControlFlow::Break(());
            }
            matches += hits.ranges.len();
            lines.push(line_match(&text, &hits, job.limits.line_bytes));
            if matches >= room {
                // The cap: this file's lines so far are the last results.
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        let complete = matches < room;
        if flow.is_break() && complete {
            return ControlFlow::Break(());
        }
        if lines.is_empty() {
            return ControlFlow::Continue(());
        }
        self.summary.files_with_matches += 1;
        self.summary.lines += lines.len();
        self.summary.matches += matches;
        self.batch_lines += lines.len();
        self.batch.push(FileMatches {
            path: path.to_path_buf(),
            live,
            lines,
            matches,
            complete,
        });
        let due = match self.last_sent {
            None => true,
            Some(at) => {
                self.batch_lines >= job.limits.batch_lines
                    || at.elapsed() >= job.limits.batch_interval
            }
        };
        if due {
            let batch = std::mem::take(&mut self.batch);
            self.batch_lines = 0;
            self.last_sent = Some(Instant::now());
            if !job.send(Event::Files(batch)) {
                return ControlFlow::Break(());
            }
        }
        if self.summary.matches >= job.limits.max_matches {
            self.summary.capped = true;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

/// True when `path` has one of the [`EXTENSIONS`] (any case).
fn has_search_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Why a file is not searched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Skip {
    Large,
    Binary,
    Unreadable,
}

/// A file's text: UTF-8 when valid, else ISO-8859-15 (what Lemma's editor reads it as).
fn read(path: &Path, max_bytes: u64) -> Result<String, Skip> {
    let size = std::fs::metadata(path).map_err(|_| Skip::Unreadable)?.len();
    if size > max_bytes {
        return Err(Skip::Large);
    }
    let bytes = std::fs::read(path).map_err(|_| Skip::Unreadable)?;
    if bytes.len() as u64 > max_bytes {
        return Err(Skip::Large);
    }
    if memchr::memchr(0, &bytes).is_some() {
        return Err(Skip::Binary);
    }
    Ok(decode(bytes))
}

/// `bytes` as text: UTF-8 when valid, else ISO-8859-15.
fn decode(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => e.into_bytes().iter().map(|&b| latin9(b)).collect(),
    }
}

/// The ISO-8859-15 character of byte `b` (Latin-1 except for eight positions).
fn latin9(b: u8) -> char {
    match b {
        0xA4 => '€',
        0xA6 => 'Š',
        0xA8 => 'š',
        0xB4 => 'Ž',
        0xB8 => 'ž',
        0xBC => 'Œ',
        0xBD => 'œ',
        0xBE => 'Ÿ',
        _ => char::from(b),
    }
}

/// The [`LineMatch`] of `hits` in `text`.
fn line_match(text: &str, hits: &crate::query::LineHits, line_bytes: usize) -> LineMatch {
    let full = &text[hits.span.clone()];
    let line = full.strip_suffix('\r').unwrap_or(full);
    let first = hits.ranges[0].start.min(line.len())..hits.ranges[0].end.min(line.len());
    let (start, end) = if line.len() <= line_bytes {
        (0, line.len())
    } else {
        // Some context before the first match, then as much as fits.
        let start = line.floor_char_boundary(first.start.saturating_sub(line_bytes / 8));
        let end = line.ceil_char_boundary((start + line_bytes).max(first.end));
        (start, end)
    };
    let ranges = hits
        .ranges
        .iter()
        // Clipped to the text shown (a match of the `\r` of a CRLF line becomes empty).
        .filter(|r| r.start <= end && r.end >= start)
        .map(|r| r.start.clamp(start, end) - start..r.end.clamp(start, end) - start)
        .collect();
    LineMatch {
        line: hits.line,
        offset: hits.span.start,
        text: line[start..end].to_owned(),
        text_start: start,
        cut_end: end < line.len(),
        ranges,
        matches: hits.ranges.len(),
        first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Query;

    #[test]
    fn persistent_worker_reuses_one_thread_and_wakes_on_cancel_while_full() {
        let searcher = Searcher::new();
        // Lazy spawn: no worker thread exists before the first search.
        assert!(searcher.shared.thread.lock().unwrap().is_none());

        let matcher = Query::plain("needle").matcher().unwrap();
        let make_scope = |n: usize| Scope {
            live: (0..n)
                .map(|i| {
                    (
                        PathBuf::from(format!("/mem/f{i}.tex")),
                        Arc::from("needle\n"),
                    )
                })
                .collect(),
            ..Scope::default()
        };
        let limits = Limits {
            batch_lines: 1,
            ..Limits::default()
        };

        // First search spawns the worker thread.
        let (files, summary) = searcher
            .start(matcher.clone(), make_scope(2), limits.clone())
            .wait();
        assert_eq!(files.len(), 2);
        assert!(summary.is_some());
        let thread_id = searcher
            .shared
            .thread
            .lock()
            .unwrap()
            .as_ref()
            .expect("worker spawned")
            .thread()
            .id();

        // Start a search that produces far more batches than CHANNEL_CAPACITY and leave it unread
        // so the worker blocks on `tx.send_blocking(event)`.
        let blocked = searcher.start(matcher.clone(), make_scope(32), limits.clone());
        // Wait until the bounded channel is full.
        let deadline = Instant::now() + Duration::from_secs(5);
        while blocked.events().len() < CHANNEL_CAPACITY && Instant::now() < deadline {
            std::thread::yield_now();
        }
        // Superseding with a new search must close the old channel and wake `send_blocking`
        // immediately, even while `blocked` is still alive and unread.
        let (files, summary) = searcher.start(matcher, make_scope(1), limits).wait();
        assert_eq!(files.len(), 1);
        assert!(summary.is_some());
        assert_eq!(
            searcher
                .shared
                .thread
                .lock()
                .unwrap()
                .as_ref()
                .expect("same worker")
                .thread()
                .id(),
            thread_id
        );
        drop(blocked);
        // Dropping `searcher` signals shutdown and joins the worker thread cleanly.
        drop(searcher);
    }
}
