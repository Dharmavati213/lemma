//! The "pdf" thread: owns the poppler document (which is !Send) and the SyncTeX scanner, renders pages
//! on demand and answers sync and link queries, searches and outline requests.
//!
//! Queries (links, outline) are answered as soon as they are read, and sync queries
//! as soon as the SyncTeX file is parsed (below). The longer work comes in units of one page each
//! (of a few pages for their sizes or labels), taken in turn from the render queue
//! ([`PdfCmd::Want`]), the search in progress ([`PdfCmd::Search`]), the thumbnail queue
//! ([`PdfCmd::WantThumbnails`]) and, once the render queue is empty, the pages whose sizes a
//! [`PdfCmd::Reload`] took from the previous generation and any pending [`PdfCmd::PageLabels`]
//! scan, so none of them waits for the others to finish; new commands are read between units.
//!
//! **SyncTeX.** Parsing a SyncTeX file takes about 0.25 ms per page (130 ms for 500 pages, more
//! under load), so it runs on a helper thread and pages are rendered meanwhile. A Forward or
//! Inverse that finds no scanner for the file as it is now waits for the parse, and so do the
//! queries after it; they are answered in order when it ends. The scanner a parse replaces is
//! freed on the helper thread before the parse starts, so memory never holds two (about 85 KiB
//! per page). After an Open whose SyncTeX file changed (a rebuild), the file is parsed right away
//! only when SyncTeX was used since the previous Open or in the last [`RECENT_SYNC`]; otherwise
//! the old scanner is only freed, and nobody who does not sync pays for a parse. A parse holds
//! libsynctex's lock (see `lemma_synctex`), so the label preview's PDF thread (another instance of
//! this one) waits for it with its own queries. [`PdfCmd::Trim`] frees the scanner and forgets
//! the recent use.

use std::any::Any;
use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use lemma_synctex::{Scanner, SyncBox};

use crate::math_index::{self, MathIndex, MathItem};
use crate::render::{self, RenderError, tile_grid};
use crate::rotation::{self, Rotation};
use crate::text::{self, PageText, PdfMetadata};
use crate::{
    CropReq, PageKey, PdfCmd, PdfEvent, RenderReq, SearchOptions, ThumbReq, links, outline, search,
};

/// An untiled request for a page that must be tiled is split into its tiles only when the grid has at
/// most this many tiles; otherwise it is dropped and the view has to ask for the visible tiles.
const MAX_AUTO_TILES: usize = 256;

/// After an Open whose SyncTeX file changed, the file is parsed right away when a sync query
/// came this recently (or since the previous Open).
const RECENT_SYNC: Duration = Duration::from_secs(5 * 60);

/// How many of the pages a Reload has not read yet one unit of work reads: about 0.03–0.1 ms
/// each (more under load), so a new command waits a few milliseconds for them at most.
const SIZES_PER_UNIT: usize = 32;

/// How many pages one background [`Unit::MathIndex`] chunk scans before yielding to new commands.
const MATH_INDEX_PAGES_PER_UNIT: usize = 16;

/// Maximum pending high-priority [`CropReq`]s kept in the queue (older superseded hover crops are
/// dropped so rapid hovering stays instant).
const MAX_PENDING_CROPS: usize = 4;

/// Maximum number of evenly spaced pages sampled by [`PdfCmd::ContentMargins`].
const CONTENT_MARGIN_SAMPLES: usize = 12;

/// Padding (bp) added around each sampled page's content bounding box for margin cropping.
const CONTENT_MARGIN_PAD_BP: f64 = 8.0;

/// In unit tests, rendering at this scale panics, to exercise the restart path.
#[cfg(test)]
pub(crate) const PANIC_SCALE_Q: u16 = 7777;

/// How long dropping the last [`PdfHandle`] waits for the PDF thread to stop.
const DROP_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Sends commands to the PDF thread. Cloning gives another sender to the same thread; the thread stops
/// on [`PdfCmd::Shutdown`], which dropping the last handle sends.
///
/// Dropping the last handle stops the thread and waits for it to finish (at most a few seconds), and
/// [`PdfHandle::shutdown_and_join`] does so explicitly: poppler tears down its global state when the
/// thread frees its last document, which crashes if the process exits at the same moment.
#[derive(Clone, Debug)]
pub struct PdfHandle {
    shared: Arc<Shared>,
}

/// What the clones of a [`PdfHandle`] share; dropped with the last of them.
#[derive(Debug)]
struct Shared {
    tx: mpsc::Sender<Msg>,
    sync_mailbox: Arc<SyncMailbox>,
    /// The thread until it has been joined (`None` also when it could not be spawned).
    thread: Mutex<Option<Thread>>,
}

#[derive(Debug)]
struct Thread {
    join: JoinHandle<()>,
    /// Disconnects once the thread body has returned, after it dropped the document.
    done: mpsc::Receiver<()>,
}

/// What the PDF thread reads from its channel.
enum Msg {
    /// A command from a [`PdfHandle`].
    Cmd(PdfCmd),
    /// A SyncTeX file parsed on a helper thread.
    Parsed(Parsed),
}

/// Spawns the "pdf" thread. Loop: drain all pending commands (keep only the last Want; Open/Links/Outline
/// are handled immediately, Forward/Inverse once the SyncTeX file is parsed), do one unit of work, repeat;
/// block on recv when idle. Panics are caught and the thread restarted with the last Open.
///
/// The thread also stops when `events` is closed. It never waits on anything but its commands and
/// `send_blocking` on `events`, so a bounded `events` channel must be drained (or closed) while a handle
/// waits for the thread to stop. If the thread cannot be spawned, the error is logged and the returned
/// handle ignores every command.
pub fn spawn(events: async_channel::Sender<PdfEvent>) -> PdfHandle {
    let (tx, rx) = mpsc::channel();
    let (done_tx, done) = mpsc::sync_channel::<()>(0);
    let sync_mailbox = Arc::new(SyncMailbox::default());
    // The dedicated "synctex" thread hands its scanners back on the same channel.
    let parsed = tx.clone();
    let worker_sync_mailbox = Arc::clone(&sync_mailbox);
    let thread = std::thread::Builder::new()
        .name("pdf".into())
        .spawn(move || {
            run(rx, parsed, events, worker_sync_mailbox);
            drop(done_tx);
        });
    let thread = match thread {
        Ok(join) => Some(Thread { join, done }),
        Err(e) => {
            tracing::error!("cannot spawn the pdf thread: {e}");
            None
        }
    };
    PdfHandle {
        shared: Arc::new(Shared {
            tx,
            sync_mailbox,
            thread: Mutex::new(thread),
        }),
    }
}

impl PdfHandle {
    /// Queues `cmd` for the PDF thread. Ignored once the thread has stopped.
    pub fn send(&self, cmd: PdfCmd) {
        // A send error only means the thread has stopped, which the caller cannot act on.
        let _ = self.shared.tx.send(Msg::Cmd(cmd));
    }

    /// Sends [`PdfCmd::Shutdown`] and waits up to `timeout` for the thread (and its dedicated
    /// `"synctex"` thread, if started) to finish (the page being rendered completes first;
    /// pending requests are dropped). Returns true once the threads have ended, so the document
    /// and SyncTeX scanner are freed; false if still running after `timeout`. Every handle
    /// ignores commands afterwards.
    pub fn shutdown_and_join(&self, timeout: Duration) -> bool {
        self.shared.sync_mailbox.signal_shutdown();
        self.send(PdfCmd::Shutdown);
        self.shared.join(timeout)
    }
}

impl Shared {
    /// Waits up to `timeout` for the thread to end, then joins it; true if it has ended.
    fn join(&self, timeout: Duration) -> bool {
        let mut thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(running) = thread.as_ref() else {
            return true;
        };
        if let Err(RecvTimeoutError::Timeout) = running.done.recv_timeout(timeout) {
            return false;
        }
        if let Some(ended) = thread.take()
            && ended.join.join().is_err()
        {
            tracing::error!("the pdf thread panicked while stopping");
        }
        true
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.sync_mailbox.signal_shutdown();
        let _ = self.tx.send(Msg::Cmd(PdfCmd::Shutdown));
        if !self.join(DROP_JOIN_TIMEOUT) {
            tracing::warn!("the pdf thread did not stop within {DROP_JOIN_TIMEOUT:?}");
        }
    }
}

/// State that survives a panic of the worker body.
#[derive(Default)]
struct Persistent {
    /// The current document's source bytes; a restarted worker reopens exactly the same document.
    last_open: Option<OpenedBytes>,
    /// Pending render requests, most urgent first.
    queue: VecDeque<RenderReq>,
    /// Pending high-priority region crop requests (bounded to [`MAX_PENDING_CROPS`]).
    crops: VecDeque<CropReq>,
    /// Pending thumbnail requests, most urgent first.
    thumbs: VecDeque<ThumbReq>,
    /// The search in progress. Its next page is advanced before the page is searched, so a
    /// page that panics is skipped after the restart.
    search: Option<SearchJob>,
    /// The page-label scan in progress, run in chunks once no page waits to be rendered.
    page_labels: Option<PageLabelsJob>,
    /// The math-index scan in progress, run in chunks once no page waits to be rendered.
    math_index: Option<MathIndexJob>,
    /// The kind of work unit done last (see [`Unit`]).
    last_unit: Option<Unit>,
    /// Forward and Inverse queries waiting for the SyncTeX file to be parsed, oldest first.
    sync_waiting: VecDeque<SyncQuery>,
    /// When the last sync query came (see [`RECENT_SYNC`]).
    last_sync: Option<Instant>,
    /// A sync query came since the last Open.
    synced_since_open: bool,
    /// The number of the last SyncTeX parse started (see [`Parsing::ticket`]). It survives
    /// restarts, so a parse that a panic left running is never taken for a newer one.
    parses: u64,
    /// Single dedicated `"synctex"` worker thread per `PdfHandle` (spawned lazily on first use).
    synctex: SyncWorker,
}

impl Persistent {
    fn with_sync_mailbox(mailbox: Arc<SyncMailbox>) -> Self {
        Self {
            synctex: SyncWorker::with_mailbox(mailbox),
            ..Self::default()
        }
    }
}

/// The kinds of work done one page (or a few pages' sizes/labels/index) at a time, in turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Render,
    Search,
    Thumbnail,
    /// The sizes of the pages a Reload has not read yet, when no page waits to be rendered.
    Sizes,
    /// The page labels of the current document, when no page waits to be rendered.
    PageLabels,
    /// The math theorem/equation/citation index of the current document, when no page waits to be
    /// rendered.
    MathIndex,
}

impl Unit {
    /// Every kind, in the order they take turns.
    const ALL: [Unit; 6] = [
        Unit::Render,
        Unit::Search,
        Unit::Thumbnail,
        Unit::Sizes,
        Unit::PageLabels,
        Unit::MathIndex,
    ];

    /// The kinds in the order they take turns, starting after `last`.
    fn order_after(last: Option<Unit>) -> [Unit; 6] {
        let start = last
            .and_then(|last| Self::ALL.iter().position(|&unit| unit == last))
            .map_or(0, |i| i + 1);
        std::array::from_fn(|i| Self::ALL[(start + i) % Self::ALL.len()])
    }
}

/// A search in progress over the document of `generation`.
struct SearchJob {
    id: u64,
    generation: u64,
    query: search::Query,
    /// The page searched first.
    start: u32,
    /// How many pages have been searched (or are being searched).
    searched: u32,
    pages: u32,
}

/// A chunked page-label scan in progress over the document of `generation`.
struct PageLabelsJob {
    generation: u64,
    pages: u32,
    labels: Vec<String>,
}

/// A chunked math-index scan in progress over the document of `generation`.
struct MathIndexJob {
    generation: u64,
    next_page: u32,
    pages: u32,
    in_bib: bool,
    items: Vec<MathItem>,
}

struct OpenedBytes {
    generation: u64,
    pdf: PathBuf,
    bytes: glib::Bytes,
    /// [`PdfEvent::Opened`] reported the previous generation's page sizes (a Reload): a
    /// restarted worker, which reads every page, reports the sizes again.
    reused_sizes: bool,
}

/// The thread body: serves commands, restarting the worker after a panic.
fn run(
    rx: mpsc::Receiver<Msg>,
    tx: mpsc::Sender<Msg>,
    events: async_channel::Sender<PdfEvent>,
    sync_mailbox: Arc<SyncMailbox>,
) {
    let mut state = Persistent::with_sync_mailbox(sync_mailbox);
    loop {
        let served = panic::catch_unwind(AssertUnwindSafe(|| {
            Worker::restore(&events, &tx, &mut state).serve(&rx)
        }));
        match served {
            Ok(()) => {
                state.synctex.shutdown_and_join();
                return;
            }
            Err(payload) => tracing::error!(
                "pdf worker panicked ({}); restarting",
                panic_message(payload.as_ref())
            ),
        }
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string payload")
}

/// The open document of one generation.
struct Doc {
    generation: u64,
    pdf: PathBuf,
    doc: poppler::Document,
    /// Page sizes in bp, as reported in [`PdfEvent::Opened`] (as displayed, so turned by `/Rotate`)
    /// and in [`PdfEvent::PageSizes`].
    sizes: Vec<(f64, f64)>,
    /// How each page is turned for display; `None` for a quarter-turned page whose direction has not
    /// been needed yet (see [`Doc::rotation`]).
    rotations: Vec<Option<Rotation>>,
    /// The pages whose size and rotation are still the previous generation's (a
    /// [`PdfCmd::Reload`]), by index; empty once every page has been read (see [`Doc::read`]).
    unread: Vec<bool>,
    /// How many pages `unread` marks.
    unread_left: usize,
    /// Where the next pass over `unread` starts: every page before it has been read.
    next_unread: usize,
    /// A page read had another size than the one reported, and no [`PdfEvent::PageSizes`] has
    /// said so yet.
    resized: bool,
}

/// The size of the 0-based page `i` of `doc` as displayed, and its rotation unless it is a
/// quarter turn, whose direction is read from its text when it is needed (see [`Doc::rotation`]).
fn read_page(doc: &poppler::Document, i: i32) -> ((f64, f64), Option<Rotation>) {
    match doc.page(i) {
        Some(page) => {
            let size = page.size();
            let turned = rotation::is_quarter_turned(&page, size);
            (size, (!turned).then_some(Rotation::Upright))
        }
        None => ((0.0, 0.0), Some(Rotation::Upright)),
    }
}

impl Doc {
    /// The document with every page's size read (about 0.1 ms a page: 60 ms for 600 pages).
    fn new(generation: u64, pdf: PathBuf, doc: poppler::Document) -> Self {
        let (sizes, rotations) = (0..doc.n_pages()).map(|i| read_page(&doc, i)).unzip();
        Self {
            generation,
            pdf,
            doc,
            sizes,
            rotations,
            unread: Vec::new(),
            unread_left: 0,
            next_unread: 0,
            resized: false,
        }
    }

    /// A new generation of `old`'s file with as many pages, which takes `old`'s sizes and
    /// rotations until its own pages are read (see [`Doc::read`]).
    fn reusing(generation: u64, pdf: PathBuf, doc: poppler::Document, old: &Doc) -> Self {
        let pages = old.sizes.len();
        Self {
            generation,
            pdf,
            doc,
            sizes: old.sizes.clone(),
            rotations: old.rotations.clone(),
            unread: if pages > 0 {
                vec![true; pages]
            } else {
                Vec::new()
            },
            unread_left: pages,
            next_unread: 0,
            resized: false,
        }
    }

    /// True while some page's size is still the previous generation's.
    fn has_unread(&self) -> bool {
        self.unread_left > 0
    }

    /// Reads the size and rotation of the 0-based `page` when they are still the previous
    /// generation's. Every use of a page's size reads it first.
    fn read(&mut self, page: u32) {
        let i = page as usize;
        if !self.unread.get(i).copied().unwrap_or(false) {
            return;
        }
        let (size, rotation) = read_page(&self.doc, page as i32);
        self.resized |= size != self.sizes[i];
        self.sizes[i] = size;
        self.rotations[i] = rotation;
        self.unread[i] = false;
        self.unread_left -= 1;
        if self.unread_left == 0 {
            self.unread = Vec::new();
        }
    }

    /// Reads the next `count` pages whose sizes are still the previous generation's.
    fn read_some(&mut self, count: usize) {
        let mut read = 0;
        // Some page at or after `next_unread` is unread while `unread_left` is not 0.
        while read < count && self.has_unread() {
            if self.unread[self.next_unread] {
                self.read(self.next_unread as u32);
                read += 1;
            }
            self.next_unread += 1;
        }
    }

    /// The page sizes, when a page read had another size than the one reported since they were
    /// last taken.
    fn take_resized(&mut self) -> Option<Vec<(f64, f64)>> {
        std::mem::take(&mut self.resized).then(|| self.sizes.clone())
    }

    /// How the 0-based `page` is turned for display (upright for pages that do not exist).
    fn rotation(&mut self, page: u32) -> Rotation {
        self.read(page);
        let i = page as usize;
        match self.rotations.get(i) {
            None => Rotation::Upright,
            Some(Some(rotation)) => *rotation,
            Some(None) => {
                let rotation = self
                    .page(page)
                    .map_or(Rotation::Quarter, |p| rotation::quarter_turn(&p));
                self.rotations[i] = Some(rotation);
                rotation
            }
        }
    }

    /// The size of the 0-based `page` as displayed and how it is turned, for the destinations of
    /// links and bookmarks ([`links::PageTurn`]).
    fn turn(&mut self, page: u32) -> ((f64, f64), Rotation) {
        self.read(page);
        let size = self.sizes.get(page as usize).copied().unwrap_or_default();
        (size, self.rotation(page))
    }

    /// A SyncTeX box (TeX's page space) on its page as displayed.
    fn box_to_display(&mut self, b: SyncBox) -> SyncBox {
        let page = b.page.saturating_sub(1);
        self.read(page);
        match self.sizes.get(page as usize) {
            Some(&size) => self.rotation(page).box_to_display(b, size),
            None => b,
        }
    }

    /// A point of the 0-based `page` as displayed, in TeX's page space.
    fn point_from_display(&mut self, page: u32, point: (f64, f64)) -> (f64, f64) {
        self.read(page);
        match self.sizes.get(page as usize) {
            Some(&size) => self.rotation(page).point_from_display(point, size),
            None => point,
        }
    }

    /// The 0-based `page`, or `None` if the document has no such page.
    fn page(&self, page: u32) -> Option<poppler::Page> {
        if (page as usize) < self.sizes.len() {
            self.doc.page(page as i32)
        } else {
            None
        }
    }
}

/// Identifies one version of a `.synctex(.gz)` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    len: u64,
}

/// The SyncTeX file next to `pdf`: `<stem>.synctex.gz`, else `<stem>.synctex`.
fn synctex_stamp(pdf: &Path) -> Option<FileStamp> {
    ["synctex.gz", "synctex"].into_iter().find_map(|ext| {
        let meta = std::fs::metadata(pdf.with_extension(ext)).ok()?;
        Some(FileStamp {
            modified: meta.modified().ok()?,
            len: meta.len(),
        })
    })
}

/// A scanner for one PDF and one version of its SyncTeX file; `scanner` is `None` if it failed to
/// open (or there is no such file).
struct SyncState {
    pdf: PathBuf,
    stamp: Option<FileStamp>,
    scanner: Option<Scanner>,
}

/// A SyncTeX parse running on a helper thread whose scanner is wanted.
struct Parsing {
    /// The parse's number, in its [`Parsed`] too: the scanner of a parse no longer wanted (one
    /// that a newer Open or a trim replaced) is freed when it comes.
    ticket: u64,
    pdf: PathBuf,
    stamp: Option<FileStamp>,
}

/// A SyncTeX parse that ended on a helper thread.
struct Parsed {
    ticket: u64,
    pdf: PathBuf,
    /// The file's stamp when the parse started.
    stamp: Option<FileStamp>,
    scanner: Option<Scanner>,
}

/// A sync query waiting for the SyncTeX file to be parsed.
enum SyncQuery {
    Forward { file: PathBuf, line: u32 },
    Inverse { page: u32, x_bp: f64, y_bp: f64 },
    InversePoints { points: Vec<(u32, f64, f64)> },
}

/// A SyncTeX parse request queued for the dedicated `"synctex"` thread.
struct ParseReq {
    ticket: u64,
    pdf: PathBuf,
    stamp: Option<FileStamp>,
}

/// Shared state between the PDF thread (and [`PdfHandle`]) and the dedicated `"synctex"` thread.
#[derive(Default)]
struct SyncMailbox {
    state: Mutex<SyncMailboxState>,
    wake: Condvar,
}

impl std::fmt::Debug for SyncMailbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncMailbox").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct SyncMailboxState {
    /// Latest parse request; a newer request overwrites (supersedes) an unstarted older one.
    pending_parse: Option<ParseReq>,
    /// Discarded scanners to drop on the `"synctex"` thread so the PDF thread never waits on
    /// libsynctex's lock.
    to_free: Vec<Scanner>,
    /// True once the `"synctex"` thread should exit after finishing any in-progress parse.
    shutdown: bool,
}

impl SyncMailbox {
    fn signal_shutdown(&self) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.shutdown = true;
        st.pending_parse = None;
        drop(st);
        self.wake.notify_one();
    }
}

/// Owns the single dedicated `"synctex"` worker thread for one [`PdfHandle`].
#[derive(Default)]
struct SyncWorker {
    mailbox: Arc<SyncMailbox>,
    thread: Option<JoinHandle<()>>,
}

impl SyncWorker {
    fn with_mailbox(mailbox: Arc<SyncMailbox>) -> Self {
        Self {
            mailbox,
            thread: None,
        }
    }

    /// Schedules `req` on the `"synctex"` thread (superseding any unstarted older parse), freeing
    /// `old` before the parse begins. Spawns the thread lazily on first use.
    fn schedule_parse(
        &mut self,
        req: ParseReq,
        old: Option<Scanner>,
        tx: &mpsc::Sender<Msg>,
    ) -> std::io::Result<()> {
        if self.thread.is_none() {
            let mailbox = Arc::clone(&self.mailbox);
            let tx = tx.clone();
            match std::thread::Builder::new()
                .name("synctex".into())
                .spawn(move || run_synctex(&mailbox, &tx))
            {
                Ok(handle) => self.thread = Some(handle),
                Err(e) => {
                    drop(old);
                    return Err(e);
                }
            }
        }
        let mut st = self
            .mailbox
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(scanner) = old {
            st.to_free.push(scanner);
        }
        st.pending_parse = Some(req);
        drop(st);
        self.mailbox.wake.notify_one();
        Ok(())
    }

    /// Frees a scanner nothing wants any more on the `"synctex"` thread so the PDF thread never
    /// waits on libsynctex's lock.
    fn free(&mut self, scanner: Option<Scanner>) {
        let Some(scanner) = scanner else {
            return;
        };
        if self.thread.is_none() {
            drop(scanner);
            return;
        }
        let mut st = self
            .mailbox
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        st.to_free.push(scanner);
        drop(st);
        self.mailbox.wake.notify_one();
    }

    /// Cancels any unstarted parse request queued in the mailbox.
    fn cancel_pending(&self) {
        let mut st = self
            .mailbox
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        st.pending_parse = None;
    }

    /// Stops the `"synctex"` thread (if started) and joins it.
    fn shutdown_and_join(&mut self) {
        self.mailbox.signal_shutdown();
        if let Some(handle) = self.thread.take()
            && handle.join().is_err()
        {
            tracing::error!("the synctex thread panicked while stopping");
        }
    }
}

impl Drop for SyncWorker {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

/// Body of the dedicated `"synctex"` worker thread.
fn run_synctex(mailbox: &SyncMailbox, tx: &mpsc::Sender<Msg>) {
    loop {
        let (to_free, req) = {
            let mut st = mailbox.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if !st.to_free.is_empty() || st.pending_parse.is_some() || st.shutdown {
                    break;
                }
                st = mailbox
                    .wake
                    .wait(st)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            let to_free = std::mem::take(&mut st.to_free);
            if st.shutdown {
                st.pending_parse = None;
                drop(st);
                drop(to_free);
                return;
            }
            let req = st.pending_parse.take();
            (to_free, req)
        };
        // Free replaced scanners before parsing so memory never holds two.
        drop(to_free);
        if let Some(req) = req {
            let scanner = Scanner::open(&req.pdf);
            // Fails only once the PDF thread has stopped; the scanner is freed here then.
            let _ = tx.send(Msg::Parsed(Parsed {
                ticket: req.ticket,
                pdf: req.pdf,
                stamp: req.stamp,
                scanner,
            }));
        }
    }
}

struct Worker<'a> {
    events: &'a async_channel::Sender<PdfEvent>,
    /// The thread's own channel, on which the helper threads hand back their SyncTeX parses.
    tx: &'a mpsc::Sender<Msg>,
    state: &'a mut Persistent,
    doc: Option<Doc>,
    /// The scanner of the SyncTeX file parsed last.
    sync: Option<SyncState>,
    /// The parse running on a helper thread whose scanner is wanted. While one runs there is no
    /// `sync`, so this thread never waits for the library lock the parse holds.
    parsing: Option<Parsing>,
}

impl<'a> Worker<'a> {
    /// A worker with the last opened document, if any. The SyncTeX scanner is reopened lazily.
    fn restore(
        events: &'a async_channel::Sender<PdfEvent>,
        tx: &'a mpsc::Sender<Msg>,
        state: &'a mut Persistent,
    ) -> Self {
        // Taken out first: if reopening panics, the next restart begins without a document.
        let last = state.last_open.take();
        let doc = last.as_ref().and_then(|l| {
            poppler::Document::from_bytes(&l.bytes, None)
                .ok()
                .map(|d| Doc::new(l.generation, l.pdf.clone(), d))
        });
        if doc.is_some() {
            state.last_open = last;
        }
        Self {
            events,
            tx,
            state,
            doc,
            sync: None,
            parsing: None,
        }
    }

    /// After a restart: page sizes that a Reload took from the previous generation are reported
    /// as read now, and the sync queries that were waiting get a parse of their own.
    fn resume(&mut self) -> ControlFlow<()> {
        let reused = self
            .state
            .last_open
            .as_mut()
            .is_some_and(|last| std::mem::take(&mut last.reused_sizes));
        if reused && let Some(doc) = &self.doc {
            let (generation, page_sizes) = (doc.generation, doc.sizes.clone());
            self.emit(PdfEvent::PageSizes {
                generation,
                page_sizes,
            })?;
        }
        if self.state.sync_waiting.is_empty() {
            ControlFlow::Continue(())
        } else {
            self.ensure_parse()
        }
    }

    /// True while a unit of work is pending (see the module docs).
    fn busy(&self) -> bool {
        !self.state.crops.is_empty()
            || !self.state.queue.is_empty()
            || !self.state.thumbs.is_empty()
            || self.state.search.is_some()
            || self.state.page_labels.is_some()
            || self.state.math_index.is_some()
            || self.doc.as_ref().is_some_and(Doc::has_unread)
    }

    fn serve(mut self, rx: &mpsc::Receiver<Msg>) {
        if self.resume().is_break() {
            return;
        }
        loop {
            if !self.busy() {
                let Ok(msg) = rx.recv() else { return };
                if self.receive(msg).is_break() {
                    return;
                }
            }
            loop {
                match rx.try_recv() {
                    Ok(msg) => {
                        if self.receive(msg).is_break() {
                            return;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            if self.work_next().is_break() {
                return;
            }
        }
    }

    fn receive(&mut self, msg: Msg) -> ControlFlow<()> {
        match msg {
            Msg::Cmd(cmd) => self.handle(cmd),
            Msg::Parsed(parsed) => self.parsed(parsed),
        }
    }

    /// Does one unit of the next kind of pending work, in turn (see [`Unit`]).
    fn work_next(&mut self) -> ControlFlow<()> {
        // High-priority region crops (hover previews) always run ahead of background units.
        if !self.state.crops.is_empty() {
            return self.crop_next();
        }
        for unit in Unit::order_after(self.state.last_unit) {
            let pending = match unit {
                Unit::Render => !self.state.queue.is_empty(),
                Unit::Search => self.state.search.is_some(),
                Unit::Thumbnail => !self.state.thumbs.is_empty(),
                // After the pages asked for, which read their own sizes.
                Unit::Sizes => {
                    self.state.queue.is_empty() && self.doc.as_ref().is_some_and(Doc::has_unread)
                }
                // After the pages asked for, so reading labels never delays renders or Reload.
                Unit::PageLabels => self.state.queue.is_empty() && self.state.page_labels.is_some(),
                // After the pages asked for, so indexing never delays visible page renders.
                Unit::MathIndex => self.state.queue.is_empty() && self.state.math_index.is_some(),
            };
            if !pending {
                continue;
            }
            self.state.last_unit = Some(unit);
            return match unit {
                Unit::Render => self.render_next(),
                Unit::Search => self.search_next(),
                Unit::Thumbnail => self.thumbnail_next(),
                Unit::Sizes => self.read_sizes_next(),
                Unit::PageLabels => self.page_labels_next(),
                Unit::MathIndex => self.math_index_next(),
            };
        }
        ControlFlow::Continue(())
    }

    fn handle(&mut self, cmd: PdfCmd) -> ControlFlow<()> {
        match cmd {
            PdfCmd::Open { generation, pdf } => self.open(generation, pdf, false),
            PdfCmd::Reload { generation, pdf } => self.open(generation, pdf, true),
            PdfCmd::Want(reqs) => {
                self.state.queue = reqs.into();
                ControlFlow::Continue(())
            }
            PdfCmd::Forward { file, line } => self.sync_query(SyncQuery::Forward { file, line }),
            PdfCmd::Inverse { page, x_bp, y_bp } => {
                self.sync_query(SyncQuery::Inverse { page, x_bp, y_bp })
            }
            PdfCmd::InversePoints { points } => {
                self.sync_query(SyncQuery::InversePoints { points })
            }
            PdfCmd::Links { page } => {
                let (generation, links) = self.doc.as_mut().map_or((0, Vec::new()), |doc| {
                    let pdf = doc.doc.clone();
                    // poppler logs a critical warning for out-of-range pages, so check first.
                    let links = doc
                        .page(page)
                        .map(|p| links::page_links(&pdf, &p, &mut |i| doc.turn(i)))
                        .unwrap_or_default();
                    (doc.generation, links)
                });
                self.emit(PdfEvent::Links {
                    generation,
                    page,
                    links,
                })
            }
            PdfCmd::Search {
                id,
                query,
                options,
                start,
            } => self.start_search(id, query, options, start),
            PdfCmd::CancelSearch => {
                self.state.search = None;
                ControlFlow::Continue(())
            }
            PdfCmd::WantThumbnails(reqs) => {
                self.state.thumbs = reqs.into();
                ControlFlow::Continue(())
            }
            PdfCmd::Outline => {
                let (generation, items) = self.doc.as_mut().map_or((0, Vec::new()), |d| {
                    let pdf = d.doc.clone();
                    (d.generation, outline::outline(&pdf, &mut |i| d.turn(i)))
                });
                self.emit(PdfEvent::Outline { generation, items })
            }
            PdfCmd::PageLabels => self.start_page_labels(),
            PdfCmd::PageText { page } => {
                let (generation, text) = self.doc.as_ref().map_or((0, PageText::default()), |d| {
                    let text = d
                        .page(page)
                        .map(|p| text::extract_page_text(&p))
                        .unwrap_or_default();
                    (d.generation, text)
                });
                self.emit(PdfEvent::PageText {
                    generation,
                    page,
                    text,
                })
            }
            PdfCmd::RenderCrop(req) => {
                self.state.crops.retain(|existing| existing.id != req.id);
                while self.state.crops.len() >= MAX_PENDING_CROPS {
                    self.state.crops.pop_front();
                }
                self.state.crops.push_back(req);
                ControlFlow::Continue(())
            }
            PdfCmd::MathIndex => self.start_math_index(),
            PdfCmd::ContentMargins => self.content_margins(),
            PdfCmd::Metadata => {
                let (generation, info) =
                    self.doc.as_ref().map_or((0, PdfMetadata::default()), |d| {
                        (d.generation, text::extract_metadata(&d.doc))
                    });
                self.emit(PdfEvent::Metadata { generation, info })
            }
            PdfCmd::Trim => self.trim(),
            PdfCmd::Shutdown => ControlFlow::Break(()),
        }
    }

    /// Replaces the search in progress with a search of the current document for `query`.
    fn start_search(
        &mut self,
        id: u64,
        query: String,
        options: SearchOptions,
        start: u32,
    ) -> ControlFlow<()> {
        let Some(doc) = &self.doc else {
            self.state.search = None;
            return self.emit(PdfEvent::SearchDone { id, generation: 0 });
        };
        let pages = doc.sizes.len() as u32;
        self.state.search = Some(SearchJob {
            id,
            generation: doc.generation,
            query: search::Query::new(query, options),
            start: if pages == 0 { 0 } else { start.min(pages - 1) },
            searched: 0,
            pages,
        });
        // An empty document (or query) is done at once.
        self.finish_search_if_done()
    }

    /// Searches the next page of the search in progress and reports its matches.
    fn search_next(&mut self) -> ControlFlow<()> {
        let Some(job) = &mut self.state.search else {
            return ControlFlow::Continue(());
        };
        let current = self.doc.as_ref().map(|d| d.generation);
        if current != Some(job.generation) {
            // Another document was opened meanwhile; the caller searches it anew.
            self.state.search = None;
            return ControlFlow::Continue(());
        }
        if job.searched >= job.pages {
            return self.finish_search_if_done();
        }
        let page_index = (job.start + job.searched) % job.pages;
        job.searched += 1;
        let (id, generation) = (job.id, job.generation);
        let matches = if job.query.is_empty() {
            Vec::new()
        } else {
            // The next page too, for a word hyphenated across the page break.
            self.doc
                .as_ref()
                .and_then(|d| Some((d.page(page_index)?, d.page(page_index + 1))))
                .map(|(page, next)| job.query.find(&page, next.as_ref()))
                .unwrap_or_default()
        };
        if !matches.is_empty() {
            self.emit(PdfEvent::SearchPage {
                id,
                generation,
                page: page_index,
                matches,
            })?;
        }
        self.finish_search_if_done()
    }

    /// Ends the search in progress with [`PdfEvent::SearchDone`] once every page is searched
    /// (at once for an empty query).
    fn finish_search_if_done(&mut self) -> ControlFlow<()> {
        let done = self
            .state
            .search
            .as_ref()
            .is_some_and(|j| j.searched >= j.pages || j.query.is_empty());
        if !done {
            return ControlFlow::Continue(());
        }
        let Some(job) = self.state.search.take() else {
            return ControlFlow::Continue(());
        };
        self.emit(PdfEvent::SearchDone {
            id: job.id,
            generation: job.generation,
        })
    }

    /// Starts (or replaces) a chunked page-label scan for the current document.
    fn start_page_labels(&mut self) -> ControlFlow<()> {
        let Some(doc) = &self.doc else {
            self.state.page_labels = None;
            return self.emit(PdfEvent::PageLabels {
                generation: 0,
                labels: Vec::new(),
            });
        };
        let pages = doc.sizes.len() as u32;
        if pages == 0 {
            self.state.page_labels = None;
            return self.emit(PdfEvent::PageLabels {
                generation: doc.generation,
                labels: Vec::new(),
            });
        }
        self.state.page_labels = Some(PageLabelsJob {
            generation: doc.generation,
            pages,
            labels: Vec::with_capacity(pages as usize),
        });
        ControlFlow::Continue(())
    }

    /// Reads the next chunk of page labels for the current document and emits
    /// [`PdfEvent::PageLabels`] once every page has been read.
    fn page_labels_next(&mut self) -> ControlFlow<()> {
        let Some(job) = &mut self.state.page_labels else {
            return ControlFlow::Continue(());
        };
        let Some(doc) = &self.doc else {
            self.state.page_labels = None;
            return ControlFlow::Continue(());
        };
        if doc.generation != job.generation {
            self.state.page_labels = None;
            return ControlFlow::Continue(());
        }
        let start = job.labels.len();
        let end = (start + SIZES_PER_UNIT).min(job.pages as usize);
        for i in start..end {
            // Advance before calling poppler so a page that panics falls back to its page number
            // after restart instead of looping on the same page.
            job.labels.push((i + 1).to_string());
            let label = outline::page_label(&doc.doc, i as i32);
            if let Some(slot) = job.labels.last_mut() {
                *slot = label;
            }
        }
        if job.labels.len() < job.pages as usize {
            return ControlFlow::Continue(());
        }
        let Some(job) = self.state.page_labels.take() else {
            return ControlFlow::Continue(());
        };
        self.emit(PdfEvent::PageLabels {
            generation: job.generation,
            labels: job.labels,
        })
    }

    /// Starts (or replaces) a chunked math-index scan for the current document.
    fn start_math_index(&mut self) -> ControlFlow<()> {
        let Some(doc) = &self.doc else {
            self.state.math_index = None;
            return self.emit(PdfEvent::MathIndex {
                generation: 0,
                index: Arc::new(MathIndex::default()),
            });
        };
        let pages = doc.sizes.len() as u32;
        if pages == 0 {
            self.state.math_index = None;
            return self.emit(PdfEvent::MathIndex {
                generation: doc.generation,
                index: Arc::new(MathIndex::default()),
            });
        }
        self.state.math_index = Some(MathIndexJob {
            generation: doc.generation,
            next_page: 0,
            pages,
            in_bib: false,
            items: Vec::new(),
        });
        ControlFlow::Continue(())
    }

    /// Scans the next chunk of pages for the math index and emits [`PdfEvent::MathIndex`] once
    /// every page has been scanned.
    fn math_index_next(&mut self) -> ControlFlow<()> {
        let Some(job) = &mut self.state.math_index else {
            return ControlFlow::Continue(());
        };
        let Some(doc) = &self.doc else {
            self.state.math_index = None;
            return ControlFlow::Continue(());
        };
        if doc.generation != job.generation {
            self.state.math_index = None;
            return ControlFlow::Continue(());
        }
        let end = (job.next_page as usize + MATH_INDEX_PAGES_PER_UNIT).min(job.pages as usize);
        while (job.next_page as usize) < end {
            let p = job.next_page;
            // Advance before calling poppler so a page that panics is skipped after restart.
            job.next_page += 1;
            if let Some(page) = doc.page(p) {
                let page_text = text::extract_page_text(&page);
                let (mut found, in_bib) =
                    math_index::scan_page_items(p, page.size(), &page_text, job.in_bib);
                job.items.append(&mut found);
                job.in_bib = in_bib;
            }
        }
        if job.next_page < job.pages {
            return ControlFlow::Continue(());
        }
        let Some(job) = self.state.math_index.take() else {
            return ControlFlow::Continue(());
        };
        self.emit(PdfEvent::MathIndex {
            generation: job.generation,
            index: Arc::new(MathIndex::build(job.items)),
        })
    }

    /// Samples up to [`CONTENT_MARGIN_SAMPLES`] evenly spaced pages across the current document
    /// and emits [`PdfEvent::ContentMargins`] with robust normalized content bounds.
    fn content_margins(&mut self) -> ControlFlow<()> {
        let Some(doc) = &self.doc else {
            return self.emit(PdfEvent::ContentMargins {
                generation: 0,
                crop: None,
            });
        };
        let generation = doc.generation;
        let n_pages = doc.sizes.len();
        if n_pages == 0 {
            return self.emit(PdfEvent::ContentMargins {
                generation,
                crop: None,
            });
        }
        let sample_pages: Vec<u32> = if n_pages <= CONTENT_MARGIN_SAMPLES {
            (0..n_pages as u32).collect()
        } else {
            (0..CONTENT_MARGIN_SAMPLES)
                .map(|k| ((k * (n_pages - 1)) / (CONTENT_MARGIN_SAMPLES - 1)) as u32)
                .collect()
        };
        let mut normalized_boxes = Vec::with_capacity(sample_pages.len());
        for p in sample_pages {
            let Some(page) = doc.page(p) else {
                continue;
            };
            let (pw, ph) = page.size();
            if pw <= 0.0 || ph <= 0.0 {
                continue;
            }
            let page_text = text::extract_page_text(&page);
            if let Some((x1, y1, x2, y2)) = page_text.content_bbox((pw, ph)) {
                let l = ((x1 - CONTENT_MARGIN_PAD_BP) / pw).clamp(0.0, 1.0);
                let t = ((y1 - CONTENT_MARGIN_PAD_BP) / ph).clamp(0.0, 1.0);
                let r = ((x2 + CONTENT_MARGIN_PAD_BP) / pw).clamp(0.0, 1.0);
                let b = ((y2 + CONTENT_MARGIN_PAD_BP) / ph).clamp(0.0, 1.0);
                if r > l && b > t {
                    normalized_boxes.push((l, t, r, b));
                }
            }
        }
        let crop = text::compute_content_margins(&normalized_boxes);
        self.emit(PdfEvent::ContentMargins { generation, crop })
    }

    /// Renders the first valid queued region crop request and emits it; stale or invalid requests
    /// are skipped.
    fn crop_next(&mut self) -> ControlFlow<()> {
        let Some(doc) = &mut self.doc else {
            self.state.crops.clear();
            return ControlFlow::Continue(());
        };
        while let Some(req) = self.state.crops.pop_front() {
            if req.generation != doc.generation {
                continue;
            }
            let Some(page) = doc.page(req.page) else {
                continue;
            };
            doc.read(req.page);
            match render::render_crop(&page, req) {
                Ok(crop) => {
                    self.report_sizes()?;
                    return self.emit(PdfEvent::RenderedCrop(crop));
                }
                Err(RenderError::EmptyTile) => {}
                Err(e) => tracing::warn!("rendering the crop {req:?} failed: {e}"),
            }
        }
        self.report_sizes()
    }

    /// Renders the first valid queued thumbnail request and emits it; stale or invalid requests
    /// are skipped.
    fn thumbnail_next(&mut self) -> ControlFlow<()> {
        let Some(doc) = &mut self.doc else {
            self.state.thumbs.clear();
            return ControlFlow::Continue(());
        };
        while let Some(req) = self.state.thumbs.pop_front() {
            if req.generation != doc.generation || req.width == 0 {
                continue;
            }
            let Some(page) = doc.page(req.page) else {
                continue;
            };
            // The strip sizes the row by the page before its thumbnail comes.
            doc.read(req.page);
            match render::render_thumbnail(&page, req) {
                Ok(thumbnail) => {
                    self.report_sizes()?;
                    return self.emit(PdfEvent::Thumbnail(thumbnail));
                }
                Err(e) => tracing::warn!("rendering the thumbnail {req:?} failed: {e}"),
            }
        }
        self.report_sizes()
    }

    /// Opens `pdf` as the document of `generation`; for a `reload` of the current document with as
    /// many pages, with the current document's page sizes (see [`PdfCmd::Reload`]).
    fn open(&mut self, generation: u64, pdf: PathBuf, reload: bool) -> ControlFlow<()> {
        let data = match std::fs::read(&pdf) {
            Ok(data) => data,
            Err(e) => {
                let error = format!("{}: {e}", pdf.display());
                return self.emit(PdfEvent::OpenFailed { generation, error });
            }
        };
        // poppler keeps a reference to the bytes, so latexmk may overwrite the file afterwards.
        let bytes = glib::Bytes::from_owned(data);
        match poppler::Document::from_bytes(&bytes, None) {
            Ok(document) => {
                let pages = usize::try_from(document.n_pages()).unwrap_or(0);
                let doc = match &self.doc {
                    Some(old) if reload && old.pdf == pdf && old.sizes.len() == pages => {
                        Doc::reusing(generation, pdf.clone(), document, old)
                    }
                    _ => Doc::new(generation, pdf.clone(), document),
                };
                let page_sizes = doc.sizes.clone();
                let reused_sizes = doc.has_unread();
                self.doc = Some(doc);
                // Cancel any background scans from the previous generation.
                self.state.page_labels = None;
                self.state.math_index = None;
                self.state.crops.clear();
                self.state.last_open = Some(OpenedBytes {
                    generation,
                    pdf,
                    bytes,
                    reused_sizes,
                });
                self.emit(PdfEvent::Opened {
                    generation,
                    page_sizes,
                })?;
                self.sync_after_open()
            }
            Err(e) => {
                let error = format!("{}: {e}", pdf.display());
                self.emit(PdfEvent::OpenFailed { generation, error })
            }
        }
    }

    /// Reads a few more of the pages a Reload took the sizes of from the previous generation, and
    /// reports the sizes when one of them differs.
    fn read_sizes_next(&mut self) -> ControlFlow<()> {
        if let Some(doc) = &mut self.doc {
            doc.read_some(SIZES_PER_UNIT);
        }
        self.report_sizes()
    }

    /// Sends [`PdfEvent::PageSizes`] when a page read had another size than the one reported.
    fn report_sizes(&mut self) -> ControlFlow<()> {
        let Some(doc) = &mut self.doc else {
            return ControlFlow::Continue(());
        };
        match doc.take_resized() {
            Some(page_sizes) => {
                let generation = doc.generation;
                self.emit(PdfEvent::PageSizes {
                    generation,
                    page_sizes,
                })
            }
            None => ControlFlow::Continue(()),
        }
    }

    // ----- SyncTeX -----

    /// A Forward or Inverse: answered now when the current document's SyncTeX file is parsed as
    /// it is now, otherwise once it is (after the queries before it).
    fn sync_query(&mut self, query: SyncQuery) -> ControlFlow<()> {
        self.state.last_sync = Some(Instant::now());
        self.state.synced_since_open = true;
        self.state.sync_waiting.push_back(query);
        self.ensure_parse()
    }

    /// Answers the waiting sync queries when the scanner is that of the current document's
    /// SyncTeX file as it is now (or there is no such file to parse); otherwise makes sure the file
    /// is being parsed.
    fn ensure_parse(&mut self) -> ControlFlow<()> {
        let Some(pdf) = self.doc.as_ref().map(|d| d.pdf.clone()) else {
            // No document: every query is answered without a result.
            return self.answer_waiting();
        };
        let stamp = synctex_stamp(&pdf);
        if matches!(&self.sync, Some(s) if s.pdf == pdf && s.stamp == stamp) {
            return self.answer_waiting();
        }
        if stamp.is_none() {
            // No SyncTeX file: nothing to parse, and no query finds anything.
            self.parsing = None;
            self.state.synctex.cancel_pending();
            let old = self.sync.replace(SyncState {
                pdf,
                stamp,
                scanner: None,
            });
            self.state.synctex.free(old.and_then(|s| s.scanner));
            return self.answer_waiting();
        }
        if self
            .parsing
            .as_ref()
            .is_some_and(|p| p.pdf == pdf && p.stamp == stamp)
        {
            // Answered when it ends.
            return ControlFlow::Continue(());
        }
        self.start_parse(pdf, stamp)
    }

    /// Parses the SyncTeX file of `pdf` (as of `stamp`) on the dedicated `"synctex"` thread,
    /// which frees the current scanner first; [`Worker::parsed`] takes the result.
    fn start_parse(&mut self, pdf: PathBuf, stamp: Option<FileStamp>) -> ControlFlow<()> {
        self.state.parses += 1;
        let ticket = self.state.parses;
        let old = self.sync.take().and_then(|s| s.scanner);
        let req = ParseReq {
            ticket,
            pdf: pdf.clone(),
            stamp,
        };
        match self.state.synctex.schedule_parse(req, old, self.tx) {
            Ok(()) => {
                self.parsing = Some(Parsing { ticket, pdf, stamp });
                ControlFlow::Continue(())
            }
            Err(e) => {
                tracing::warn!("cannot start the synctex thread: {e}");
                self.parsing = None;
                self.sync = Some(SyncState {
                    scanner: Scanner::open(&pdf),
                    pdf,
                    stamp,
                });
                self.answer_waiting()
            }
        }
    }

    /// A parse ended on the `"synctex"` thread. Its scanner becomes the current one when it is
    /// still wanted and the file has not changed again meanwhile; the waiting queries are answered
    /// with it, or get a parse of the file as it is now.
    fn parsed(&mut self, parsed: Parsed) -> ControlFlow<()> {
        let Parsed {
            ticket,
            pdf,
            stamp,
            scanner,
        } = parsed;
        if self.parsing.as_ref().is_none_or(|p| p.ticket != ticket) {
            self.state.synctex.free(scanner);
            return ControlFlow::Continue(());
        }
        self.parsing = None;
        let current =
            self.doc.as_ref().is_some_and(|d| d.pdf == pdf) && synctex_stamp(&pdf) == stamp;
        if !current {
            self.state.synctex.free(scanner);
            if self.state.sync_waiting.is_empty() {
                return ControlFlow::Continue(());
            }
            return self.ensure_parse();
        }
        self.sync = Some(SyncState {
            pdf,
            stamp,
            scanner,
        });
        self.answer_waiting()
    }

    /// After an Open: the scanner of another SyncTeX file than the new document's goes, and the
    /// new file is parsed right away when queries wait or SyncTeX was used since the previous Open
    /// or in the last [`RECENT_SYNC`].
    fn sync_after_open(&mut self) -> ControlFlow<()> {
        let recent = std::mem::take(&mut self.state.synced_since_open)
            || self
                .state
                .last_sync
                .is_some_and(|t| t.elapsed() < RECENT_SYNC);
        let Some(pdf) = self.doc.as_ref().map(|d| d.pdf.clone()) else {
            return ControlFlow::Continue(());
        };
        let stamp = synctex_stamp(&pdf);
        let current = matches!(&self.sync, Some(s) if s.pdf == pdf && s.stamp == stamp)
            || self
                .parsing
                .as_ref()
                .is_some_and(|p| p.pdf == pdf && p.stamp == stamp);
        if current {
            return ControlFlow::Continue(());
        }
        // A parse of the old file is not wanted any more.
        self.parsing = None;
        if recent || !self.state.sync_waiting.is_empty() {
            return self.ensure_parse();
        }
        self.state.synctex.cancel_pending();
        self.state
            .synctex
            .free(self.sync.take().and_then(|s| s.scanner));
        ControlFlow::Continue(())
    }

    /// Answers the waiting sync queries, oldest first, with the current scanner.
    fn answer_waiting(&mut self) -> ControlFlow<()> {
        while let Some(query) = self.state.sync_waiting.pop_front() {
            self.answer(query)?;
        }
        ControlFlow::Continue(())
    }

    fn answer(&mut self, query: SyncQuery) -> ControlFlow<()> {
        match query {
            SyncQuery::Forward { file, line } => {
                let generation = self.doc.as_ref().map_or(0, |d| d.generation);
                let mut boxes = self
                    .scanner()
                    .map(|s| s.forward(&file, line))
                    .unwrap_or_default();
                // SyncTeX boxes are in TeX's page space; the page sizes the view knows are as displayed.
                if let Some(doc) = &mut self.doc {
                    for b in &mut boxes {
                        *b = doc.box_to_display(*b);
                    }
                }
                // The view lays out the pages read for the boxes before it draws them.
                self.report_sizes()?;
                self.emit(PdfEvent::Forward {
                    generation,
                    file,
                    line,
                    boxes,
                })
            }
            SyncQuery::Inverse { page, x_bp, y_bp } => {
                let (x_bp, y_bp) = match &mut self.doc {
                    Some(doc) => doc.point_from_display(page, (x_bp, y_bp)),
                    None => (x_bp, y_bp),
                };
                let target = page.checked_add(1).and_then(|page| {
                    self.scanner()
                        .and_then(|s| s.inverse(page, x_bp as f32, y_bp as f32))
                });
                self.report_sizes()?;
                self.emit(PdfEvent::Inverse { target })
            }
            SyncQuery::InversePoints { points } => {
                let mapped: Vec<(u32, f32, f32)> = points
                    .into_iter()
                    .filter_map(|(page, x_bp, y_bp)| {
                        let (x_bp, y_bp) = match &mut self.doc {
                            Some(doc) => doc.point_from_display(page, (x_bp, y_bp)),
                            None => (x_bp, y_bp),
                        };
                        Some((page.checked_add(1)?, x_bp as f32, y_bp as f32))
                    })
                    .collect();
                let target = self.scanner().and_then(|s| s.inverse_first_of(&mapped));
                self.report_sizes()?;
                self.emit(PdfEvent::Inverse { target })
            }
        }
    }

    /// The scanner of the current document's SyncTeX file, once parsed (see
    /// [`Worker::ensure_parse`]).
    fn scanner(&mut self) -> Option<&mut Scanner> {
        let pdf = &self.doc.as_ref()?.pdf;
        self.sync
            .as_mut()
            .filter(|s| s.pdf == *pdf)?
            .scanner
            .as_mut()
    }

    /// [`PdfCmd::Trim`]: frees the scanner (and the result of a parse ahead that no query waits
    /// for), forgets that SyncTeX was used, and gives the heap's free pages back.
    fn trim(&mut self) -> ControlFlow<()> {
        self.sync = None;
        if self.state.sync_waiting.is_empty() {
            self.parsing = None;
            self.state.synctex.cancel_pending();
        }
        self.state.last_sync = None;
        self.state.synced_since_open = false;
        lemma_core::heap::trim();
        ControlFlow::Continue(())
    }

    // ----- rendering -----

    /// Renders the first valid queued request and emits it. Stale or invalid requests are skipped; an
    /// untiled request for a page that must be tiled is replaced by its tiles.
    fn render_next(&mut self) -> ControlFlow<()> {
        let Some(doc) = &mut self.doc else {
            self.state.queue.clear();
            return ControlFlow::Continue(());
        };
        while let Some(req) = self.state.queue.pop_front() {
            let key = req.key;
            if key.generation != doc.generation || key.page as usize >= doc.sizes.len() {
                continue;
            }
            // A page whose size a Reload took from the previous generation is tiled by its own.
            doc.read(key.page);
            let size = doc.sizes[key.page as usize];
            if key.tile.is_none()
                && let Some(grid) = tile_grid(size, key.scale_q)
            {
                push_tiles(&mut self.state.queue, req, grid);
                continue;
            }
            #[cfg(test)]
            if key.scale_q == PANIC_SCALE_Q {
                panic!("test-triggered pdf worker panic");
            }
            let Some(page) = doc.page(key.page) else {
                continue;
            };
            match render::render(&page, key) {
                Ok(rendered) => {
                    // The view lays the page out at its new size before its bitmap comes.
                    self.report_sizes()?;
                    return self.emit(PdfEvent::Rendered(rendered));
                }
                Err(RenderError::EmptyTile) => {}
                Err(e) => tracing::warn!("rendering {key:?} failed: {e}"),
            }
        }
        self.report_sizes()
    }

    /// Sends `event`; stops the worker if nobody listens any more.
    fn emit(&self, event: PdfEvent) -> ControlFlow<()> {
        match self.events.send_blocking(event) {
            Ok(()) => ControlFlow::Continue(()),
            Err(_) => ControlFlow::Break(()),
        }
    }
}

/// Puts the tiles of `req` at the front of `queue` in row-major order.
fn push_tiles(queue: &mut VecDeque<RenderReq>, req: RenderReq, (cols, rows): (u16, u16)) {
    if usize::from(cols) * usize::from(rows) > MAX_AUTO_TILES {
        tracing::warn!(
            "page {} at scale_q {} needs {cols}x{rows} tiles; request visible tiles instead",
            req.key.page,
            req.key.scale_q
        );
        return;
    }
    for row in (0..rows).rev() {
        for col in (0..cols).rev() {
            queue.push_front(RenderReq {
                key: PageKey {
                    tile: Some((col, row)),
                    ..req.key
                },
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SCALE_STEPS;
    use std::time::{Duration, Instant};

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(name)
    }

    fn next(rx: &async_channel::Receiver<PdfEvent>) -> PdfEvent {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match rx.try_recv() {
                Ok(ev) => return ev,
                Err(async_channel::TryRecvError::Empty) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("no event: {e:?}"),
            }
        }
    }

    fn req(generation: u64, page: u32, scale_q: u16) -> RenderReq {
        RenderReq {
            key: PageKey {
                generation,
                page,
                scale_q,
                tile: None,
                dark: false,
            },
        }
    }

    #[test]
    fn restarts_after_a_panic_with_the_same_document_and_queue() {
        let (tx, rx) = async_channel::unbounded();
        let pdf = spawn(tx);
        pdf.send(PdfCmd::Open {
            generation: 3,
            pdf: fixture("pdf/stress.pdf"),
        });
        assert!(matches!(next(&rx), PdfEvent::Opened { generation: 3, .. }));
        pdf.send(PdfCmd::Want(vec![
            req(3, 0, PANIC_SCALE_Q),
            req(3, 4, SCALE_STEPS),
        ]));
        // The panicking request is consumed; the rest of the queue survives the restart, and the
        // document is reopened silently under the same generation.
        match next(&rx) {
            PdfEvent::Rendered(r) => assert_eq!(r.key, req(3, 4, SCALE_STEPS).key),
            other => panic!("unexpected {other:?}"),
        }
        pdf.send(PdfCmd::Want(vec![req(3, 5, SCALE_STEPS)]));
        match next(&rx) {
            PdfEvent::Rendered(r) => assert_eq!(r.key, req(3, 5, SCALE_STEPS).key),
            other => panic!("unexpected {other:?}"),
        }
        assert!(pdf.shutdown_and_join(Duration::from_secs(10)));
    }

    #[test]
    fn untiled_requests_for_huge_pages_expand_in_row_major_order() {
        let mut queue = VecDeque::from([req(1, 2, SCALE_STEPS)]);
        let big = req(1, 0, 3 * SCALE_STEPS);
        push_tiles(&mut queue, big, (2, 2));
        let tiles: Vec<_> = queue.iter().map(|r| r.key.tile).collect();
        assert_eq!(
            tiles,
            [Some((0, 0)), Some((1, 0)), Some((0, 1)), Some((1, 1)), None]
        );
        assert!(
            queue
                .iter()
                .take(4)
                .all(|r| r.key.scale_q == 3 * SCALE_STEPS)
        );
        push_tiles(&mut queue, big, (100, 100));
        assert_eq!(queue.len(), 5);
    }

    #[test]
    fn synctex_stamp_prefers_the_gzipped_file() {
        let pdf = fixture("proj/main.pdf");
        let gz = std::fs::metadata(fixture("proj/main.synctex.gz")).unwrap();
        let stamp = synctex_stamp(&pdf).expect("fixture has a synctex file");
        assert_eq!(stamp.len, gz.len());
        assert_eq!(synctex_stamp(&fixture("pdf/stress.pdf")), None);
    }

    #[test]
    fn units_take_turns() {
        assert_eq!(Unit::order_after(None), Unit::ALL);
        assert_eq!(
            Unit::order_after(Some(Unit::Thumbnail)),
            [
                Unit::Sizes,
                Unit::PageLabels,
                Unit::MathIndex,
                Unit::Render,
                Unit::Search,
                Unit::Thumbnail,
            ]
        );
        assert_eq!(Unit::order_after(Some(Unit::MathIndex)), Unit::ALL);
    }

    /// A directory of one test, removed when the test ends (passed or failed). Unit tests have
    /// no `CARGO_TARGET_TMPDIR`, so it is in the system's temporary directory, where nothing
    /// else would remove it.
    struct TempDir(PathBuf);

    impl std::ops::Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A fresh directory for one test.
    fn temp_dir(name: &str) -> TempDir {
        let dir =
            std::env::temp_dir().join(format!("lemma-pdf-worker-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(lemma_core::canonicalize(&dir).unwrap())
    }

    /// A copy of `tests/fixtures/proj` with its PDF and SyncTeX file; returns its directory and
    /// the PDF.
    fn proj_copy(name: &str) -> (TempDir, PathBuf) {
        let dir = temp_dir(name);
        std::fs::create_dir_all(dir.join("chapters")).unwrap();
        for file in [
            "main.tex",
            "chapters/yoneda.tex",
            "main.pdf",
            "main.synctex.gz",
        ] {
            std::fs::copy(fixture(&format!("proj/{file}")), dir.join(file)).unwrap();
        }
        let pdf = dir.join("main.pdf");
        (dir, pdf)
    }

    /// Gives the SyncTeX file next to `pdf` another modification time, as a rebuild does.
    fn touch_synctex(pdf: &Path, n: u64) {
        std::fs::File::options()
            .write(true)
            .open(pdf.with_extension("synctex.gz"))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + n))
            .unwrap();
    }

    /// Hands `worker` the next SyncTeX parse that ends on a helper thread.
    fn take_parse(worker: &mut Worker, rx: &mpsc::Receiver<Msg>) {
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Msg::Parsed(parsed)) => assert!(worker.parsed(parsed).is_continue()),
            Ok(Msg::Cmd(cmd)) => panic!("unexpected {cmd:?}"),
            Err(e) => panic!("no parse ended: {e}"),
        }
    }

    /// The events sent so far.
    fn drain(received: &async_channel::Receiver<PdfEvent>) -> Vec<PdfEvent> {
        std::iter::from_fn(|| received.try_recv().ok()).collect()
    }

    fn forward(pdf: &Path) -> PdfCmd {
        PdfCmd::Forward {
            file: pdf.with_file_name("main.tex"),
            line: 66,
        }
    }

    fn open(worker: &mut Worker, generation: u64, pdf: &Path) {
        let cmd = PdfCmd::Open {
            generation,
            pdf: pdf.to_path_buf(),
        };
        assert!(worker.handle(cmd).is_continue());
    }

    #[test]
    fn sync_queries_wait_for_the_parse_while_pages_render() {
        let (_dir, pdf) = proj_copy("wait");
        let (events, received) = async_channel::unbounded();
        let (tx, rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        // SyncTeX was not used: nothing is parsed ahead.
        assert!(worker.parsing.is_none() && worker.sync.is_none());
        let _ = worker.handle(forward(&pdf));
        let _ = worker.handle(PdfCmd::Inverse {
            page: 1,
            x_bp: 200.0,
            y_bp: 420.0,
        });
        assert!(worker.parsing.is_some());
        assert_eq!(worker.state.sync_waiting.len(), 2);
        // Pages are rendered meanwhile.
        let _ = worker.handle(PdfCmd::Want(vec![req(1, 0, SCALE_STEPS)]));
        assert!(worker.render_next().is_continue());
        assert!(matches!(
            drain(&received)[..],
            [
                PdfEvent::Opened { generation: 1, .. },
                PdfEvent::Rendered(_)
            ]
        ));
        take_parse(&mut worker, &rx);
        match &drain(&received)[..] {
            [
                PdfEvent::Forward {
                    generation: 1,
                    boxes,
                    ..
                },
                PdfEvent::Inverse {
                    target: Some(target),
                },
            ] => {
                assert_eq!(boxes.first().map(|b| b.page), Some(2), "{boxes:?}");
                assert_eq!(target.line, 66);
            }
            other => panic!("{other:?}"),
        }
        // The scanner stays for the next queries, which are answered at once.
        let _ = worker.handle(forward(&pdf));
        assert!(matches!(drain(&received)[..], [PdfEvent::Forward { .. }]));
        assert!(worker.parsing.is_none());
    }

    #[test]
    fn a_rebuild_is_parsed_ahead_only_after_a_recent_sync() {
        let (_dir, pdf) = proj_copy("ahead");
        let (events, received) = async_channel::unbounded();
        let (tx, rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        touch_synctex(&pdf, 1);
        open(&mut worker, 2, &pdf);
        assert!(worker.parsing.is_none(), "never synced");
        let _ = worker.handle(forward(&pdf));
        take_parse(&mut worker, &rx);
        assert!(worker.sync.as_ref().is_some_and(|s| s.scanner.is_some()));
        // A sync since the last Open: the rebuild's file is parsed right away, and the old
        // scanner goes first.
        touch_synctex(&pdf, 2);
        open(&mut worker, 3, &pdf);
        assert!(worker.parsing.is_some() && worker.sync.is_none());
        take_parse(&mut worker, &rx);
        assert!(worker.sync.as_ref().is_some_and(|s| s.scanner.is_some()));
        // None since, but one a moment ago.
        touch_synctex(&pdf, 3);
        open(&mut worker, 4, &pdf);
        assert!(worker.parsing.is_some());
        take_parse(&mut worker, &rx);
        // Parsing ahead answers nothing: only the one query was.
        let events = drain(&received);
        let forwards = events
            .iter()
            .filter(|e| matches!(e, PdfEvent::Forward { .. }))
            .count();
        assert_eq!(forwards, 1, "{events:?}");
        // Long ago, and none since the last Open: only the old scanner goes.
        worker.state.last_sync = Instant::now().checked_sub(RECENT_SYNC + Duration::from_secs(1));
        touch_synctex(&pdf, 4);
        open(&mut worker, 5, &pdf);
        assert!(worker.parsing.is_none() && worker.sync.is_none());
        // An unchanged SyncTeX file keeps its scanner.
        let _ = worker.handle(forward(&pdf));
        take_parse(&mut worker, &rx);
        open(&mut worker, 6, &pdf);
        assert!(worker.parsing.is_none() && worker.sync.is_some());
    }

    #[test]
    fn a_parse_of_a_file_changed_meanwhile_is_dropped() {
        let (_dir, pdf) = proj_copy("changed");
        let (events, received) = async_channel::unbounded();
        let (tx, rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        let _ = worker.handle(forward(&pdf));
        let first = worker.parsing.as_ref().map(|p| p.ticket);
        touch_synctex(&pdf, 1);
        take_parse(&mut worker, &rx);
        // The file as it is now is parsed for the query.
        assert!(worker.sync.is_none());
        assert!(
            worker
                .parsing
                .as_ref()
                .is_some_and(|p| Some(p.ticket) != first)
        );
        assert!(matches!(drain(&received)[..], [PdfEvent::Opened { .. }]));
        take_parse(&mut worker, &rx);
        assert!(matches!(
            drain(&received)[..],
            [PdfEvent::Forward { generation: 1, ref boxes, .. }] if !boxes.is_empty()
        ));
    }

    #[test]
    fn a_new_open_detaches_the_running_parse() {
        let (_dir, pdf) = proj_copy("detach");
        let (events, received) = async_channel::unbounded();
        let (tx, rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        let _ = worker.handle(forward(&pdf));
        let first = worker.parsing.as_ref().map(|p| p.ticket);
        touch_synctex(&pdf, 1);
        open(&mut worker, 2, &pdf);
        assert!(
            worker
                .parsing
                .as_ref()
                .is_some_and(|p| Some(p.ticket) != first)
        );
        // The dedicated synctex thread either superseded the first parse or runs both; drain
        // until the current parse completes. Either way the query is answered once, by the new one.
        while worker.parsing.is_some() {
            take_parse(&mut worker, &rx);
        }
        match &drain(&received)[..] {
            [
                PdfEvent::Opened { generation: 1, .. },
                PdfEvent::Opened { generation: 2, .. },
                PdfEvent::Forward {
                    generation: 2,
                    boxes,
                    ..
                },
            ] => assert!(!boxes.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn trim_frees_the_scanner_and_forgets_the_recent_sync() {
        let (_dir, pdf) = proj_copy("trim");
        let (events, received) = async_channel::unbounded();
        let (tx, rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        let _ = worker.handle(forward(&pdf));
        take_parse(&mut worker, &rx);
        assert!(worker.sync.is_some());
        assert!(worker.handle(PdfCmd::Trim).is_continue());
        assert!(worker.sync.is_none());
        assert!(worker.state.last_sync.is_none() && !worker.state.synced_since_open);
        // The rebuild after a trim is not parsed ahead; the next query parses it.
        touch_synctex(&pdf, 1);
        open(&mut worker, 2, &pdf);
        assert!(worker.parsing.is_none());
        let _ = worker.handle(forward(&pdf));
        // A trim leaves the parse that a query waits for.
        let _ = worker.handle(PdfCmd::Trim);
        assert!(worker.parsing.is_some());
        take_parse(&mut worker, &rx);
        let forwards = drain(&received)
            .into_iter()
            .filter(|e| matches!(e, PdfEvent::Forward { boxes, .. } if !boxes.is_empty()))
            .count();
        assert_eq!(forwards, 2);
        // A parse ahead (after a sync) that nothing waits for goes with a trim.
        let _ = worker.handle(forward(&pdf));
        touch_synctex(&pdf, 2);
        open(&mut worker, 3, &pdf);
        assert!(worker.parsing.is_some());
        let _ = worker.handle(PdfCmd::Trim);
        assert!(worker.parsing.is_none());
        // Whether Trim cancelled the pending parse before it started or the parse was already in
        // flight, no scanner is retained.
        if let Ok(Msg::Parsed(parsed)) = rx.recv_timeout(Duration::from_millis(50)) {
            assert!(worker.parsed(parsed).is_continue());
        }
        assert!(worker.sync.is_none());
    }

    #[test]
    fn a_restart_answers_the_queries_that_waited() {
        let (_dir, pdf) = proj_copy("restart");
        let (events, received) = async_channel::unbounded();
        let (tx, rx) = mpsc::channel();
        let mut state = Persistent::default();
        {
            let mut worker = Worker::restore(&events, &tx, &mut state);
            open(&mut worker, 1, &pdf);
            let _ = worker.handle(forward(&pdf));
        }
        // The worker body panicked here; the query still waits.
        let mut worker = Worker::restore(&events, &tx, &mut state);
        assert!(worker.resume().is_continue());
        assert!(worker.parsing.as_ref().is_some_and(|p| p.ticket == 2));
        // The parse started before the restart is either superseded or ignored as stale.
        while worker.parsing.is_some() {
            take_parse(&mut worker, &rx);
        }
        match &drain(&received)[..] {
            [
                PdfEvent::Opened { generation: 1, .. },
                PdfEvent::Forward {
                    generation: 1,
                    boxes,
                    ..
                },
            ] => assert!(!boxes.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn synctex_worker_reuses_one_thread_and_supersedes_pending_parses() {
        let (_dir, pdf) = proj_copy("supersede");
        let (events, received) = async_channel::unbounded();
        let (tx, rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        let _ = worker.handle(forward(&pdf));
        let thread_id = worker
            .state
            .synctex
            .thread
            .as_ref()
            .expect("synctex thread spawned")
            .thread()
            .id();
        take_parse(&mut worker, &rx);
        assert!(matches!(
            &drain(&received)[..],
            [PdfEvent::Opened { .. }, PdfEvent::Forward { .. }]
        ));
        // Queue several updates back-to-back: the same thread serves them and supersedes older
        // unstarted parses.
        for n in 1..=5 {
            touch_synctex(&pdf, n);
            open(&mut worker, 1 + n, &pdf);
        }
        assert_eq!(
            worker
                .state
                .synctex
                .thread
                .as_ref()
                .expect("still running")
                .thread()
                .id(),
            thread_id
        );
        while worker.parsing.is_some() {
            take_parse(&mut worker, &rx);
        }
        assert!(worker.sync.as_ref().is_some_and(|s| s.scanner.is_some()));
    }

    /// Writes a PDF of blank pages of `sizes` (bp).
    fn write_pages(path: &Path, sizes: &[(f64, f64)]) {
        use std::fmt::Write;
        let kids: Vec<String> = (0..sizes.len()).map(|p| format!("{} 0 R", p + 3)).collect();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {} >>",
                kids.join(" "),
                sizes.len()
            ),
        ];
        for (w, h) in sizes {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Resources << >> >>"
            ));
        }
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            write!(pdf, "{} 0 obj\n{body}\nendobj\n", i + 1).unwrap();
        }
        let xref = pdf.len();
        writeln!(pdf, "xref\n0 {}\n0000000000 65535 f ", objects.len() + 1).unwrap();
        for offset in offsets {
            writeln!(pdf, "{offset:010} 00000 n ").unwrap();
        }
        write!(
            pdf,
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .unwrap();
        std::fs::write(path, pdf).unwrap();
    }

    const LETTER: (f64, f64) = (612.0, 792.0);

    fn reload(worker: &mut Worker, generation: u64, pdf: &Path) {
        let cmd = PdfCmd::Reload {
            generation,
            pdf: pdf.to_path_buf(),
        };
        assert!(worker.handle(cmd).is_continue());
    }

    /// Lets the worker read every page a Reload has not read yet.
    fn read_all_sizes(worker: &mut Worker) {
        while worker.doc.as_ref().is_some_and(Doc::has_unread) {
            assert!(worker.read_sizes_next().is_continue());
        }
    }

    #[test]
    fn a_reload_reads_a_page_before_it_renders_it() {
        let dir = temp_dir("reload");
        let pdf = dir.join("doc.pdf");
        write_pages(&pdf, &[LETTER; 10]);
        let (events, received) = async_channel::unbounded();
        let (tx, _rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        let mut resized = [LETTER; 10];
        resized[7] = (300.0, 400.0);
        write_pages(&pdf, &resized);
        reload(&mut worker, 2, &pdf);
        let _ = worker.handle(PdfCmd::Want(vec![req(2, 7, SCALE_STEPS)]));
        assert!(worker.render_next().is_continue());
        match &drain(&received)[..] {
            [
                PdfEvent::Opened { generation: 1, .. },
                PdfEvent::Opened {
                    generation: 2,
                    page_sizes: reported,
                },
                PdfEvent::PageSizes {
                    generation: 2,
                    page_sizes,
                },
                PdfEvent::Rendered(page),
            ] => {
                assert_eq!(reported[..], [LETTER; 10], "the sizes of generation 1");
                assert_eq!(page_sizes[..], resized);
                assert_eq!((page.width, page.height), (300, 400));
            }
            other => panic!("{other:?}"),
        }
        // The other pages are read a few at a time; their sizes are the same.
        read_all_sizes(&mut worker);
        assert!(drain(&received).is_empty());
        // A page changed elsewhere is reported once the pass reads it.
        write_pages(&pdf, &[LETTER; 10]);
        reload(&mut worker, 3, &pdf);
        read_all_sizes(&mut worker);
        match &drain(&received)[..] {
            [
                PdfEvent::Opened {
                    generation: 3,
                    page_sizes: reported,
                },
                PdfEvent::PageSizes {
                    generation: 3,
                    page_sizes,
                },
            ] => {
                assert_eq!(reported[..], resized);
                assert_eq!(page_sizes[..], [LETTER; 10]);
            }
            other => panic!("{other:?}"),
        }
        // A thumbnail's row is sized before it comes.
        let mut wide = [LETTER; 10];
        wide[2] = (792.0, 612.0);
        write_pages(&pdf, &wide);
        reload(&mut worker, 4, &pdf);
        let thumb = ThumbReq {
            generation: 4,
            page: 2,
            width: 66,
            dark: false,
        };
        let _ = worker.handle(PdfCmd::WantThumbnails(vec![thumb]));
        assert!(worker.thumbnail_next().is_continue());
        match &drain(&received)[..] {
            [
                PdfEvent::Opened { generation: 4, .. },
                PdfEvent::PageSizes {
                    generation: 4,
                    page_sizes,
                },
                PdfEvent::Thumbnail(thumbnail),
            ] => {
                assert_eq!(page_sizes[..], wide);
                assert_eq!((thumbnail.width, thumbnail.height), (66, 51));
            }
            other => panic!("{other:?}"),
        }
        // With another page count every page is read first, as by an Open.
        write_pages(&pdf, &[LETTER; 4]);
        reload(&mut worker, 5, &pdf);
        assert!(!worker.doc.as_ref().unwrap().has_unread());
        assert!(!worker.state.last_open.as_ref().unwrap().reused_sizes);
    }

    #[test]
    fn a_reload_reads_the_other_pages_once_none_waits_to_be_rendered() {
        let dir = temp_dir("reload-order");
        let pdf = dir.join("doc.pdf");
        write_pages(&pdf, &[LETTER; 40]);
        let (events, _received) = async_channel::unbounded();
        let (tx, _rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        reload(&mut worker, 2, &pdf);
        let _ = worker.handle(PdfCmd::Want(vec![
            req(2, 0, SCALE_STEPS),
            req(2, 1, SCALE_STEPS),
        ]));
        let unread = |worker: &Worker| worker.doc.as_ref().map_or(0, |d| d.unread_left);
        // The pages asked for first, each read as it is rendered.
        assert!(worker.work_next().is_continue());
        assert!(worker.work_next().is_continue());
        assert!(worker.state.queue.is_empty());
        assert_eq!(unread(&worker), 38);
        // Then the others, a unit at a time.
        assert!(worker.work_next().is_continue());
        assert_eq!(unread(&worker), 38 - SIZES_PER_UNIT);
    }

    #[test]
    fn a_restart_reports_the_sizes_a_reload_reused() {
        let dir = temp_dir("reload-restart");
        let pdf = dir.join("doc.pdf");
        write_pages(&pdf, &[LETTER; 3]);
        let (events, received) = async_channel::unbounded();
        let (tx, _rx) = mpsc::channel();
        let mut state = Persistent::default();
        {
            let mut worker = Worker::restore(&events, &tx, &mut state);
            open(&mut worker, 1, &pdf);
            write_pages(&pdf, &[LETTER, (100.0, 100.0), LETTER]);
            reload(&mut worker, 2, &pdf);
        }
        // The worker body panicked here, before the pages were read.
        let mut worker = Worker::restore(&events, &tx, &mut state);
        assert!(worker.resume().is_continue());
        match &drain(&received)[..] {
            [
                PdfEvent::Opened { generation: 1, .. },
                PdfEvent::Opened { generation: 2, .. },
                PdfEvent::PageSizes {
                    generation: 2,
                    page_sizes,
                },
            ] => assert_eq!(page_sizes[..], [LETTER, (100.0, 100.0), LETTER]),
            other => panic!("{other:?}"),
        }
        // Once.
        drop(worker);
        let mut worker = Worker::restore(&events, &tx, &mut state);
        assert!(worker.resume().is_continue());
        assert!(drain(&received).is_empty());
    }

    #[test]
    fn page_labels_run_chunked_after_renders_and_cancel_on_reload() {
        let dir = temp_dir("page-labels-chunked");
        let pdf = dir.join("doc.pdf");
        let pages = SIZES_PER_UNIT + 8;
        write_pages(&pdf, &vec![LETTER; pages]);
        let (events, received) = async_channel::unbounded();
        let (tx, _rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        let _ = drain(&received);

        // Request both page labels and a page render; the render must run first.
        assert!(worker.handle(PdfCmd::PageLabels).is_continue());
        assert!(
            worker
                .handle(PdfCmd::Want(vec![req(1, 0, SCALE_STEPS)]))
                .is_continue()
        );
        assert!(worker.work_next().is_continue());
        assert!(matches!(drain(&received)[..], [PdfEvent::Rendered(_)]));
        assert_eq!(
            worker.state.page_labels.as_ref().map(|j| j.labels.len()),
            Some(0),
            "page labels did not block the render"
        );

        // First chunk reads SIZES_PER_UNIT pages without emitting yet.
        assert!(worker.work_next().is_continue());
        assert!(drain(&received).is_empty());
        assert_eq!(
            worker.state.page_labels.as_ref().map(|j| j.labels.len()),
            Some(SIZES_PER_UNIT)
        );

        // Second chunk finishes and emits all labels.
        assert!(worker.work_next().is_continue());
        match &drain(&received)[..] {
            [
                PdfEvent::PageLabels {
                    generation: 1,
                    labels,
                },
            ] => {
                assert_eq!(labels.len(), pages);
                assert_eq!(labels[0], "1");
                assert_eq!(labels[pages - 1], pages.to_string());
            }
            other => panic!("expected PageLabels, got {other:?}"),
        }
        assert!(worker.state.page_labels.is_none());

        // A Reload cancels an in-progress page-label scan cleanly.
        assert!(worker.handle(PdfCmd::PageLabels).is_continue());
        assert!(worker.work_next().is_continue());
        assert!(worker.state.page_labels.is_some());
        reload(&mut worker, 2, &pdf);
        assert!(worker.state.page_labels.is_none());
        assert!(matches!(
            drain(&received)[..],
            [PdfEvent::Opened { generation: 2, .. }]
        ));
    }

    #[test]
    fn math_index_runs_chunked_after_renders_and_cancels_on_reload() {
        let dir = temp_dir("math-index-chunked");
        let pdf = dir.join("doc.pdf");
        let pages = MATH_INDEX_PAGES_PER_UNIT + 5;
        write_pages(&pdf, &vec![LETTER; pages]);
        let (events, received) = async_channel::unbounded();
        let (tx, _rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &pdf);
        let _ = drain(&received);

        // Request both MathIndex and a page render; the render runs first.
        assert!(worker.handle(PdfCmd::MathIndex).is_continue());
        assert!(
            worker
                .handle(PdfCmd::Want(vec![req(1, 0, SCALE_STEPS)]))
                .is_continue()
        );
        assert!(worker.work_next().is_continue());
        assert!(matches!(drain(&received)[..], [PdfEvent::Rendered(_)]));
        assert_eq!(
            worker.state.math_index.as_ref().map(|j| j.next_page),
            Some(0),
            "math index did not block the render"
        );

        // First chunk scans MATH_INDEX_PAGES_PER_UNIT pages without emitting yet.
        assert!(worker.work_next().is_continue());
        assert!(drain(&received).is_empty());
        assert_eq!(
            worker.state.math_index.as_ref().map(|j| j.next_page),
            Some(MATH_INDEX_PAGES_PER_UNIT as u32)
        );

        // Second chunk finishes and emits MathIndex.
        assert!(worker.work_next().is_continue());
        assert!(matches!(
            drain(&received)[..],
            [PdfEvent::MathIndex { generation: 1, .. }]
        ));
        assert!(worker.state.math_index.is_none());

        // Reload cancels an in-progress MathIndex cleanly.
        assert!(worker.handle(PdfCmd::MathIndex).is_continue());
        assert!(worker.work_next().is_continue());
        assert!(worker.state.math_index.is_some());
        reload(&mut worker, 2, &pdf);
        assert!(worker.state.math_index.is_none());
        assert!(matches!(
            drain(&received)[..],
            [PdfEvent::Opened { generation: 2, .. }]
        ));
    }

    #[test]
    fn crop_runs_ahead_of_renders_and_caps_queue() {
        let (events, received) = async_channel::unbounded();
        let (tx, _rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &fixture("proj/main.pdf"));
        let _ = drain(&received);

        // Enqueue a page render AND a crop: the crop must run before the page render.
        let _ = worker.handle(PdfCmd::Want(vec![req(1, 0, SCALE_STEPS)]));
        let crop_req = CropReq {
            id: 7,
            generation: 1,
            page: 0,
            region_bp: (50.0, 50.0, 200.0, 100.0),
            scale: 1.5,
            dark: false,
        };
        let _ = worker.handle(PdfCmd::RenderCrop(crop_req));
        assert!(worker.work_next().is_continue());
        match &drain(&received)[..] {
            [PdfEvent::RenderedCrop(c)] => {
                assert_eq!(c.req, crop_req);
                assert_eq!((c.width, c.height), (300, 150));
            }
            other => panic!("expected RenderedCrop first, got {other:?}"),
        }

        // Next unit runs the queued page render.
        assert!(worker.work_next().is_continue());
        assert!(matches!(drain(&received)[..], [PdfEvent::Rendered(_)]));

        // Sending more than MAX_PENDING_CROPS drops oldest entries.
        for id in 0..10u64 {
            let _ = worker.handle(PdfCmd::RenderCrop(CropReq { id, ..crop_req }));
        }
        assert_eq!(worker.state.crops.len(), MAX_PENDING_CROPS);
        assert_eq!(worker.state.crops.front().map(|c| c.id), Some(6));
        assert_eq!(worker.state.crops.back().map(|c| c.id), Some(9));
    }

    #[test]
    fn intelligence_pipeline_works_on_real_math_pdf() {
        let (events, received) = async_channel::unbounded();
        let (tx, _rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);
        open(&mut worker, 1, &fixture("proj/main.pdf"));
        let _ = drain(&received);

        // 1. PageText on page 0.
        assert!(worker.handle(PdfCmd::PageText { page: 0 }).is_continue());
        let page0 = match drain(&received).pop() {
            Some(PdfEvent::PageText {
                generation: 1,
                page: 0,
                text,
            }) => text,
            other => panic!("expected PageText, got {other:?}"),
        };
        assert!(!page0.chars.is_empty());
        assert!(page0.has_boxes());
        assert!(!page0.lines.is_empty());

        // 2. ContentMargins returns sensible non-trivial crop bounds.
        assert!(worker.handle(PdfCmd::ContentMargins).is_continue());
        match drain(&received).pop() {
            Some(PdfEvent::ContentMargins {
                generation: 1,
                crop: Some((l, t, r, b)),
            }) => {
                assert!(l > 0.05 && l < 0.35, "left={l}");
                assert!(r > 0.65 && r < 0.98, "right={r}");
                assert!(t > 0.02 && t < 0.35, "top={t}");
                assert!(b > 0.65 && b < 0.99, "bottom={b}");
            }
            other => panic!("expected ContentMargins, got {other:?}"),
        }

        // 3. MathIndex indexes the real amsart theorems, lemmas, definitions, equations & bib.
        assert!(worker.handle(PdfCmd::MathIndex).is_continue());
        while worker.state.math_index.is_some() {
            assert!(worker.work_next().is_continue());
        }
        let index = match drain(&received).pop() {
            Some(PdfEvent::MathIndex {
                generation: 1,
                index,
            }) => index,
            other => panic!("expected MathIndex, got {other:?}"),
        };
        assert!(
            index
                .items()
                .iter()
                .any(|i| i.kind == math_index::MathItemKind::Theorem
                    && i.name.as_deref() == Some("fpqc descent")),
            "expected fpqc descent theorem in {:?}",
            index.items().iter().map(|i| &i.title).collect::<Vec<_>>()
        );
        assert!(
            index
                .items()
                .iter()
                .any(|i| i.kind == math_index::MathItemKind::Lemma),
            "expected Yoneda lemma in {:?}",
            index.items().iter().map(|i| &i.title).collect::<Vec<_>>()
        );
        assert!(
            index
                .items()
                .iter()
                .any(|i| i.kind == math_index::MathItemKind::Definition),
            "expected Definition in {:?}",
            index.items().iter().map(|i| &i.title).collect::<Vec<_>>()
        );
        assert!(
            index
                .items()
                .iter()
                .any(|i| i.kind == math_index::MathItemKind::Proposition),
            "expected Proposition in {:?}",
            index.items().iter().map(|i| &i.title).collect::<Vec<_>>()
        );
        assert!(
            index
                .items()
                .iter()
                .any(|i| i.kind == math_index::MathItemKind::Equation),
            "expected Equations in {:?}",
            index.items().iter().map(|i| &i.title).collect::<Vec<_>>()
        );
        assert!(
            index
                .items()
                .iter()
                .any(|i| i.kind == math_index::MathItemKind::BibEntry),
            "expected BibEntry in {:?}",
            index.items().iter().map(|i| &i.title).collect::<Vec<_>>()
        );
    }

    #[test]
    fn metadata_and_no_doc_queries_work_cleanly() {
        let (events, received) = async_channel::unbounded();
        let (tx, _rx) = mpsc::channel();
        let mut state = Persistent::default();
        let mut worker = Worker::restore(&events, &tx, &mut state);

        // Queries without an open document return empty generation-0 answers cleanly.
        assert!(worker.handle(PdfCmd::PageText { page: 0 }).is_continue());
        assert!(worker.handle(PdfCmd::MathIndex).is_continue());
        assert!(worker.handle(PdfCmd::ContentMargins).is_continue());
        assert!(worker.handle(PdfCmd::Metadata).is_continue());
        match &drain(&received)[..] {
            [
                PdfEvent::PageText {
                    generation: 0,
                    page: 0,
                    text,
                },
                PdfEvent::MathIndex {
                    generation: 0,
                    index,
                },
                PdfEvent::ContentMargins {
                    generation: 0,
                    crop: None,
                },
                PdfEvent::Metadata {
                    generation: 0,
                    info,
                },
            ] => {
                assert!(text.chars.is_empty());
                assert!(index.items().is_empty());
                assert_eq!(*info, PdfMetadata::default());
            }
            other => panic!("unexpected no-doc events: {other:?}"),
        }

        // Write a minimal PDF with /Info metadata including an arXiv ID and DOI in /Subject.
        let dir = temp_dir("metadata");
        let pdf = dir.join("meta.pdf");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << >> >>",
            "<< /Title (Sheaves and Descent) /Author (A. Mathematician) \
             /Subject (arXiv:2301.01234v2 doi:10.1007/BF02684778) >>",
        ];
        let mut bytes = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(bytes.len());
            bytes.push_str(&format!("{} 0 obj\n{body}\nendobj\n", i + 1));
        }
        let xref = bytes.len();
        bytes.push_str(&format!(
            "xref\n0 {}\n0000000000 65535 f \n",
            objects.len() + 1
        ));
        for offset in offsets {
            bytes.push_str(&format!("{offset:010} 00000 n \n"));
        }
        bytes.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 4 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        ));
        std::fs::write(&pdf, bytes).unwrap();

        open(&mut worker, 1, &pdf);
        let _ = drain(&received);
        assert!(worker.handle(PdfCmd::Metadata).is_continue());
        match drain(&received).pop() {
            Some(PdfEvent::Metadata {
                generation: 1,
                info,
            }) => {
                assert_eq!(info.title.as_deref(), Some("Sheaves and Descent"));
                assert_eq!(info.author.as_deref(), Some("A. Mathematician"));
                assert_eq!(
                    info.identifiers,
                    vec!["arXiv:2301.01234v2", "10.1007/BF02684778"]
                );
            }
            other => panic!("expected Metadata, got {other:?}"),
        }
    }
}
