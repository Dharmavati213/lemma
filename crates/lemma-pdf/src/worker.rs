//! PDF coordinator thread + multi-worker Poppler render pool + dedicated SyncTeX helper thread.

use crate::links::{self, Rotation};
use crate::math_index::{self, MathIndex, MathItem};
use crate::render::{self, tile_grid};
use crate::text::{self, PdfMetadata};
use crate::{CropReq, PageKey, PdfCmd, PdfEvent, RenderReq, Rendered, ThumbReq, search};
use lemma_synctex::Scanner;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::{collections::VecDeque, panic, path::*, sync::*, thread::JoinHandle, time::*};

const MAX_AUTO_TILES: usize = 256;
const RECENT_SYNC: Duration = Duration::from_secs(300);
const SIZES_PER_UNIT: usize = 32;
const MATH_INDEX_UNIT: usize = 16;
const EAGER_SIZE_PAGES: usize = 16;
const MAX_PENDING_CROPS: usize = 4;
const MARGIN_SAMPLES: usize = 12;
const MARGIN_PAD_BP: f64 = 8.0;
const DROP_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const CANCELLED: u64 = u64::MAX;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

crate::pub_structs! {
    /// Sends commands to the PDF worker; dropping the last handle stops and joins all threads.
    #[derive(Clone, Debug)]
    pub struct PdfHandle { shared: Arc<Shared> }
    #[derive(Debug)]
    struct Shared { tx: mpsc::Sender<Msg>, rseq: Arc<AtomicU64>, stkt: Arc<AtomicU64>, thr: Mutex<Option<(JoinHandle<()>, mpsc::Receiver<()>)>> }
    struct RenderPool { sh: Arc<PoolShared>, threads: Vec<JoinHandle<()>>, size: usize }
    struct SyncThread { tx: Option<mpsc::Sender<SyncReq>>, thr: Option<JoinHandle<()>>, latest: Arc<AtomicU64> }
    struct Doc { id: u64, gn: u64, pdf: PathBuf, bytes: glib::Bytes, doc: poppler::Document, sizes: Vec<(f64, f64)>, rots: Vec<Option<Rotation>>, unread: Vec<bool>, left: usize, next: usize, resized: bool }
    #[derive(Default)]
    struct Jobs {
        last_open: Option<OpenedBytes>, doc_id: u64, queue: VecDeque<RenderReq>, crops: VecDeque<CropReq>,
        thumbs: VecDeque<ThumbReq>, search: Option<SearchJob>, labels: Option<PageLabelsJob>,
        math: Option<MathIndexJob>, bg_turn: usize, waiting: VecDeque<SyncQuery>, last_sync: Option<Instant>,
        synced_open: bool, parses: u64, bid: u64, buseq: u64,
    }
    struct State { j: Jobs, pool: RenderPool, sync: SyncThread }
    #[derive(Default)]
    struct Batch { slot: usize, emit: usize, inflight: usize, ready: Vec<(usize, Option<Rendered>)>, unacked: bool }
    struct Worker<'a> {
        evs: &'a async_channel::Sender<PdfEvent>, tx: &'a mpsc::Sender<Msg>, s: &'a mut State,
        doc: Option<Doc>, sync: Option<(SyncKey, Option<Scanner>)>, parsing: Option<(u64, SyncKey)>, b: Batch,
    }
}
crate::pub_enums! {
    enum Msg { Cmd(PdfCmd, u64), Parsed(u64, SyncKey, Option<Scanner>), Rendered(u64, usize, Option<Rendered>) }
    enum PoolTask { Render(u64, u64, usize, u64, glib::Bytes, PageKey), MathSlice(u64, glib::Bytes, u32, u32, bool, mpsc::Sender<(Vec<MathItem>, bool)>) }
    enum SyncReq { Parse(u64, SyncKey), Free(Scanner), Shutdown }
    enum SyncQuery { Forward(PathBuf, u32), Inverse(Vec<(u32, f64, f64)>) }
}

type PoolShared = (Mutex<(VecDeque<PoolTask>, bool)>, Condvar, Arc<AtomicU64>);
type SyncKey = (PathBuf, Option<(SystemTime, u64)>);
type SearchJob = (u64, u64, search::Query, u32, u32, u32);
type PageLabelsJob = (u64, u32, Vec<String>);
type MathIndexJob = (u64, u32, u32, bool, Vec<MathItem>);
type OpenedBytes = (u64, u64, PathBuf, glib::Bytes, Option<Vec<(f64, f64)>>);

fn new_state(rs: Arc<AtomicU64>, latest: Arc<AtomicU64>) -> State {
    State {
        j: Jobs::default(),
        pool: RenderPool::new(rs),
        sync: SyncThread {
            tx: None,
            thr: None,
            latest,
        },
    }
}

/// Spawns the PDF worker thread (with lazy multi-worker render pool and SyncTeX thread).
pub fn spawn(evs: async_channel::Sender<PdfEvent>) -> PdfHandle {
    let ((tx, rx), (dtx, done)) = (mpsc::channel(), mpsc::sync_channel::<()>(0));
    let (rseq, stkt) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let (tx2, r2, s2) = (tx.clone(), Arc::clone(&rseq), Arc::clone(&stkt));
    let thr = std::thread::Builder::new()
        .name("pdf".into())
        .spawn(move || {
            run(rx, tx2, evs, r2, s2);
            drop(dtx);
        })
        .map_err(|e| tracing::error!("cannot spawn pdf thread: {e}"))
        .ok()
        .map(|j| (j, done));
    PdfHandle {
        shared: Arc::new(Shared {
            tx,
            rseq,
            stkt,
            thr: Mutex::new(thr),
        }),
    }
}

impl PdfHandle {
    pub fn send(&self, cmd: PdfCmd) {
        let seq = if matches!(cmd, PdfCmd::Want(_)) {
            let s = self
                .shared
                .rseq
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            if s == CANCELLED || s == 0 {
                self.shared.rseq.store(1, Ordering::Release);
                1
            } else {
                s
            }
        } else {
            0
        };
        let _ = self.shared.tx.send(Msg::Cmd(cmd, seq));
    }
    pub fn shutdown_and_join(&self, timeout: Duration) -> bool {
        self.shared.stop(timeout)
    }
}

impl Shared {
    fn stop(&self, timeout: Duration) -> bool {
        self.rseq.store(CANCELLED, Ordering::Release);
        self.stkt.store(CANCELLED, Ordering::Release);
        let _ = self.tx.send(Msg::Cmd(PdfCmd::Shutdown, 0));
        let mut g = lock(&self.thr);
        let Some((_, done)) = g.as_ref() else {
            return true;
        };
        if matches!(done.recv_timeout(timeout), Err(RecvTimeoutError::Timeout)) {
            return false;
        }
        if let Some((j, _)) = g.take()
            && j.join().is_err()
        {
            tracing::error!("pdf thread panicked while stopping");
        }
        true
    }
}
impl Drop for Shared {
    fn drop(&mut self) {
        if !self.stop(DROP_JOIN_TIMEOUT) {
            tracing::warn!("pdf thread did not stop within {DROP_JOIN_TIMEOUT:?}");
        }
    }
}

impl RenderPool {
    fn new(rs: Arc<AtomicU64>) -> Self {
        let size = std::thread::available_parallelism()
            .map_or(2, |n| n.get().min(4))
            .max(1);
        let sh = Arc::new((Mutex::new((VecDeque::new(), false)), Condvar::new(), rs));
        Self {
            sh,
            threads: Vec::new(),
            size,
        }
    }
    fn push(&mut self, task: PoolTask, tx: &mpsc::Sender<Msg>) {
        if self.threads.is_empty() {
            for i in 0..self.size {
                let (sh, tx) = (Arc::clone(&self.sh), tx.clone());
                let b = std::thread::Builder::new().name(format!("pdf-render-{i}"));
                if let Ok(h) = b.spawn(move || render_worker(sh, tx)) {
                    self.threads.push(h);
                }
            }
        }
        lock(&self.sh.0).0.push_back(task);
        self.sh.1.notify_one();
    }
    fn seq(&self) -> u64 {
        self.sh.2.load(Ordering::Acquire)
    }
    fn clear_renders(&self) {
        lock(&self.sh.0)
            .0
            .retain(|t| !matches!(t, PoolTask::Render(..)));
    }
    fn shutdown(&mut self) {
        {
            let mut q = lock(&self.sh.0);
            q.1 = true;
            q.0.clear();
        }
        self.sh.1.notify_all();
        self.threads.drain(..).for_each(|h| {
            let _ = h.join();
        });
    }
}
impl Drop for RenderPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn pool_doc<'a>(
    c: &'a mut Option<(u64, poppler::Document)>,
    id: u64,
    b: &glib::Bytes,
) -> Option<&'a poppler::Document> {
    if c.as_ref().is_none_or(|(cid, _)| *cid != id) {
        *c = None;
        *c = Some((id, poppler::Document::from_bytes(b, None).ok()?));
    }
    c.as_ref().map(|(_, d)| d)
}

fn render_worker(sh: Arc<PoolShared>, tx: mpsc::Sender<Msg>) {
    let mut cached = None;
    loop {
        let task = {
            let mut q = lock(&sh.0);
            while q.0.is_empty() && !q.1 {
                q = sh.1.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
            if q.1 {
                return;
            }
            let Some(t) = q.0.pop_front() else { continue };
            t
        };
        match task {
            PoolTask::Render(u, bid, slot, id, bytes, key) if sh.2.load(Ordering::Acquire) == u => {
                let res = pool_doc(&mut cached, id, &bytes)
                    .and_then(|d| d.page(key.page as i32))
                    .and_then(|p| {
                        render::render(&p, key)
                            .map_err(|e| tracing::warn!("rendering {key:?} failed: {e}"))
                            .ok()
                            .flatten()
                    });
                if sh.2.load(Ordering::Acquire) == u {
                    let _ = tx.send(Msg::Rendered(bid, slot, res));
                }
            }
            PoolTask::Render(..) => {}
            PoolTask::MathSlice(id, bytes, s, e, mut bib, reply) => {
                let mut items = Vec::new();
                if let Some(doc) = pool_doc(&mut cached, id, &bytes) {
                    for p in s..e {
                        if let Some(pg) = doc.page(p as i32) {
                            let (mut f, nb) = math_index::scan_poppler_page(&pg, p, bib);
                            items.append(&mut f);
                            bib = nb;
                        }
                    }
                }
                let _ = reply.send((items, bib));
            }
        }
    }
}

impl SyncThread {
    fn schedule(
        &mut self,
        ticket: u64,
        key: SyncKey,
        old: Option<Scanner>,
        mtx: &mpsc::Sender<Msg>,
    ) -> std::io::Result<()> {
        if self.thr.is_none() {
            let ((tx, rx), mtx, lat) = (mpsc::channel(), mtx.clone(), Arc::clone(&self.latest));
            let h = std::thread::Builder::new()
                .name("synctex".into())
                .spawn(move || {
                    while let Ok(req) = rx.recv() {
                        match req {
                            SyncReq::Free(s) => drop(s),
                            SyncReq::Shutdown => break,
                            SyncReq::Parse(t, k) if lat.load(Ordering::Acquire) == t => {
                                let _ = mtx.send(Msg::Parsed(t, k.clone(), Scanner::open(&k.0)));
                            }
                            SyncReq::Parse(..) => {}
                        }
                    }
                })?;
            (self.tx, self.thr) = (Some(tx), Some(h));
        }
        self.latest.store(ticket, Ordering::Release);
        if let Some(tx) = &self.tx {
            if let Some(s) = old {
                let _ = tx.send(SyncReq::Free(s));
            }
            let _ = tx.send(SyncReq::Parse(ticket, key));
        }
        Ok(())
    }
    fn free(&self, s: Option<Scanner>) {
        if let (Some(s), Some(tx)) = (s, &self.tx) {
            let _ = tx.send(SyncReq::Free(s));
        }
    }
    fn shutdown(&mut self) {
        self.latest.store(CANCELLED, Ordering::Release);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(SyncReq::Shutdown);
        }
        if let Some(h) = self.thr.take()
            && h.join().is_err()
        {
            tracing::error!("synctex thread panicked");
        }
    }
}
impl Drop for SyncThread {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn synctex_stamp(pdf: &Path) -> Option<(SystemTime, u64)> {
    ["synctex.gz", "synctex"].into_iter().find_map(|ext| {
        let m = std::fs::metadata(pdf.with_extension(ext)).ok()?;
        Some((m.modified().ok()?, m.len()))
    })
}

fn run(
    rx: mpsc::Receiver<Msg>,
    tx: mpsc::Sender<Msg>,
    evs: async_channel::Sender<PdfEvent>,
    rs: Arc<AtomicU64>,
    st: Arc<AtomicU64>,
) {
    let mut state = new_state(rs, st);
    loop {
        let f = panic::AssertUnwindSafe(|| {
            let _ = Worker::restore(&evs, &tx, &mut state).serve(&rx);
        });
        match panic::catch_unwind(f) {
            Ok(()) => {
                state.pool.shutdown();
                state.sync.shutdown();
                return;
            }
            Err(p) => {
                state.j.bid = state.j.bid.wrapping_add(1);
                state.pool.clear_renders();
                tracing::error!(
                    "pdf worker panicked ({}); restarting",
                    lemma_core::panic_message(&*p)
                );
            }
        }
    }
}

fn read_page(doc: &poppler::Document, i: i32) -> ((f64, f64), Option<Rotation>) {
    doc.page(i)
        .map_or(((0., 0.), Some(Rotation::Upright)), |p| {
            let s = p.size();
            (
                s,
                (!links::is_quarter_turned(&p, s)).then_some(Rotation::Upright),
            )
        })
}

impl Doc {
    fn open(
        id: u64,
        gn: u64,
        pdf: PathBuf,
        bytes: glib::Bytes,
        doc: poppler::Document,
        old: Option<&Doc>,
        eager: bool,
    ) -> Self {
        let n = usize::try_from(doc.n_pages()).unwrap_or(0);
        let (sizes, rots, unread, left, next) = if let Some(o) = old {
            (o.sizes.clone(), o.rots.clone(), vec![true; n], n, 0)
        } else if eager || n <= EAGER_SIZE_PAGES {
            let (s, r) = (0..n as i32).map(|i| read_page(&doc, i)).unzip();
            (s, r, Vec::new(), 0, 0)
        } else {
            let ((s0, r0), mut u) = (read_page(&doc, 0), vec![true; n]);
            u[0] = false;
            (vec![s0; n], vec![r0; n], u, n - 1, 1)
        };
        Self {
            id,
            gn,
            pdf,
            bytes,
            doc,
            sizes,
            rots,
            unread,
            left,
            next,
            resized: false,
        }
    }
    fn read(&mut self, page: u32) {
        let i = page as usize;
        if !self.unread.get(i).copied().unwrap_or(false) {
            return;
        }
        let (sz, rot) = read_page(&self.doc, page as i32);
        self.resized |= sz != self.sizes[i];
        (self.sizes[i], self.rots[i], self.unread[i], self.left) = (sz, rot, false, self.left - 1);
        if self.left == 0 {
            self.unread = Vec::new();
        }
    }
    fn read_some(&mut self, count: usize) {
        let mut n = 0;
        while n < count && self.left > 0 {
            if self.unread[self.next] {
                self.read(self.next as u32);
                n += 1;
            }
            self.next += 1;
        }
    }
    fn turn(&mut self, p: u32) -> ((f64, f64), Rotation) {
        self.read(p);
        let rot = match self.rots.get(p as usize) {
            None => Rotation::Upright,
            Some(Some(r)) => *r,
            Some(None) => {
                let r = self
                    .page(p)
                    .map_or(Rotation::Quarter, |pg| links::quarter_turn(&pg));
                self.rots[p as usize] = Some(r);
                r
            }
        };
        (self.sizes.get(p as usize).copied().unwrap_or_default(), rot)
    }
    fn page(&self, p: u32) -> Option<poppler::Page> {
        ((p as usize) < self.sizes.len())
            .then(|| self.doc.page(p as i32))
            .flatten()
    }
}

impl<'a> Worker<'a> {
    fn restore(
        evs: &'a async_channel::Sender<PdfEvent>,
        tx: &'a mpsc::Sender<Msg>,
        s: &'a mut State,
    ) -> Self {
        let last = s.j.last_open.take();
        let doc = last.as_ref().and_then(|(id, g, pdf, b, _)| {
            let d = poppler::Document::from_bytes(b, None).ok()?;
            Some(Doc::open(*id, *g, pdf.clone(), b.clone(), d, None, true))
        });
        if doc.is_some() {
            s.j.last_open = last;
        }
        Self {
            evs,
            tx,
            s,
            doc,
            sync: None,
            parsing: None,
            b: Batch::default(),
        }
    }
    fn resume(&mut self) -> Option<()> {
        if let Some(prev) = self.s.j.last_open.as_mut().and_then(|l| l.4.take())
            && let Some(d) = &self.doc
            && d.sizes != prev
        {
            let (generation, page_sizes) = (d.gn, d.sizes.clone());
            self.emit(PdfEvent::PageSizes {
                generation,
                page_sizes,
            })?;
        }
        if self.s.j.waiting.is_empty() {
            Some(())
        } else {
            self.ensure_parse()
        }
    }
    fn serve(mut self, rx: &mpsc::Receiver<Msg>) -> Option<()> {
        self.resume()?;
        loop {
            self.flush_ready()?;
            let j = &self.s.j;
            let bg = !j.thumbs.is_empty()
                || j.search.is_some()
                || j.labels.is_some()
                || j.math.is_some()
                || self.doc.as_ref().is_some_and(|d| d.left > 0);
            let work = !j.crops.is_empty()
                || (!j.queue.is_empty() && self.b.inflight < self.s.pool.size)
                || (self.b.inflight == 0 && self.b.ready.is_empty() && bg);
            if !work {
                let msg = if self.b.ready.iter().any(|(sl, _)| *sl == self.b.emit) {
                    match rx.recv_timeout(Duration::from_micros(100)) {
                        Ok(m) => Some(m),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return None,
                    }
                } else {
                    Some(rx.recv().ok()?)
                };
                if let Some(m) = msg {
                    self.receive(m)?;
                }
            }
            loop {
                match rx.try_recv() {
                    Ok(m) => self.receive(m)?,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return None,
                }
            }
            self.flush_ready()?;
            self.work_next()?;
        }
    }
    fn receive(&mut self, msg: Msg) -> Option<()> {
        match msg {
            Msg::Cmd(c, s) => self.handle_cmd(c, s),
            Msg::Parsed(t, k, s) => self.parsed(t, k, s),
            Msg::Rendered(bid, sl, r) => {
                if bid != self.s.j.bid || self.s.pool.seq() != self.s.j.buseq {
                    return Some(());
                }
                self.b.inflight = self.b.inflight.saturating_sub(1);
                self.b.ready.push((sl, r));
                self.flush_ready()
            }
        }
    }
    fn reset_batch(&mut self, useq: u64) {
        (self.s.j.bid, self.s.j.buseq) = (self.s.j.bid.wrapping_add(1), useq);
        self.s.pool.clear_renders();
        self.b = Batch::default();
    }
    fn flush_ready(&mut self) -> Option<()> {
        if self.s.pool.seq() != self.s.j.buseq {
            self.b.ready.clear();
            return Some(());
        }
        if self.evs.is_empty() {
            self.b.unacked = false;
        }
        while !self.b.unacked
            && let Some(pos) = self.b.ready.iter().position(|(s, _)| *s == self.b.emit)
        {
            let (_, item) = self.b.ready.swap_remove(pos);
            self.b.emit += 1;
            if let Some(r) = item {
                self.emit(PdfEvent::Rendered(r))?;
                self.b.unacked = true;
            }
        }
        Some(())
    }
    fn work_next(&mut self) -> Option<()> {
        if !self.s.j.crops.is_empty() {
            return self.crop_next();
        }
        if !self.s.j.queue.is_empty() && self.b.inflight < self.s.pool.size {
            return self.dispatch_renders();
        }
        if self.b.inflight > 0 || !self.b.ready.is_empty() {
            return Some(());
        }
        for step in 0..5 {
            let sl = (self.s.j.bg_turn + step) % 5;
            let res = match sl {
                0 if self.s.j.search.is_some() => self.search_next(),
                1 if !self.s.j.thumbs.is_empty() => self.thumb_next(),
                2 if self.doc.as_ref().is_some_and(|d| d.left > 0) => {
                    self.doc.as_mut().unwrap().read_some(SIZES_PER_UNIT);
                    self.report_sizes()
                }
                3 if self.s.j.labels.is_some() => self.labels_next(),
                4 if self.s.j.math.is_some() => self.math_next(),
                _ => continue,
            };
            self.s.j.bg_turn = (sl + 1) % 5;
            return res;
        }
        Some(())
    }
    fn handle_cmd(&mut self, cmd: PdfCmd, seq: u64) -> Option<()> {
        let generation = self.doc.as_ref().map_or(0, |d| d.gn);
        match cmd {
            PdfCmd::Open { generation, pdf } => self.open(generation, pdf, false),
            PdfCmd::Reload { generation, pdf } => self.open(generation, pdf, true),
            PdfCmd::Want(reqs) => {
                let u = if seq != 0 { seq } else { self.s.pool.seq() };
                self.reset_batch(u);
                self.s.j.queue = if self.s.pool.seq() == u {
                    reqs.into()
                } else {
                    VecDeque::new()
                };
                Some(())
            }
            PdfCmd::Forward { file, line } => self.sync_query(SyncQuery::Forward(file, line)),
            PdfCmd::Inverse { page, x_bp, y_bp } => {
                self.sync_query(SyncQuery::Inverse(vec![(page, x_bp, y_bp)]))
            }
            PdfCmd::InversePoints { points } => self.sync_query(SyncQuery::Inverse(points)),
            PdfCmd::Links { page } => {
                let links = self
                    .doc
                    .as_mut()
                    .and_then(|d| {
                        let pdf = d.doc.clone();
                        d.page(page)
                            .map(|p| links::page_links(&pdf, &p, &mut |i| d.turn(i)))
                    })
                    .unwrap_or_default();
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
            } => {
                let Some(d) = &self.doc else {
                    self.s.j.search = None;
                    return self.emit(PdfEvent::SearchDone { id, generation: 0 });
                };
                let n = d.sizes.len() as u32;
                let st = if n == 0 { 0 } else { start.min(n - 1) };
                self.s.j.search = Some((id, d.gn, search::Query::new(query, options), st, 0, n));
                self.finish_search()
            }
            PdfCmd::CancelSearch => {
                self.s.j.search = None;
                Some(())
            }
            PdfCmd::WantThumbnails(reqs) => {
                self.s.j.thumbs = reqs.into();
                Some(())
            }
            PdfCmd::Outline => {
                let items = self.doc.as_mut().map_or(Vec::new(), |d| {
                    let pdf = d.doc.clone();
                    links::outline(&pdf, &mut |i| d.turn(i))
                });
                self.emit(PdfEvent::Outline { generation, items })
            }
            PdfCmd::PageLabels => match &self.doc {
                Some(d) if !d.sizes.is_empty() => {
                    self.s.j.labels = Some((
                        d.gn,
                        d.sizes.len() as u32,
                        Vec::with_capacity(d.sizes.len()),
                    ));
                    Some(())
                }
                _ => {
                    self.s.j.labels = None;
                    self.emit(PdfEvent::PageLabels {
                        generation,
                        labels: Vec::new(),
                    })
                }
            },
            PdfCmd::PageText { page } => {
                let text = self
                    .doc
                    .as_ref()
                    .and_then(|d| d.page(page))
                    .map(|p| text::extract_page_text(&p))
                    .unwrap_or_default();
                self.emit(PdfEvent::PageText {
                    generation,
                    page,
                    text,
                })
            }
            PdfCmd::RenderCrop(req) => {
                self.s.j.crops.retain(|c| c.id != req.id);
                while self.s.j.crops.len() >= MAX_PENDING_CROPS {
                    self.s.j.crops.pop_front();
                }
                self.s.j.crops.push_back(req);
                Some(())
            }
            PdfCmd::MathIndex => match &self.doc {
                Some(d) if !d.sizes.is_empty() => {
                    self.s.j.math = Some((d.gn, 0, d.sizes.len() as u32, false, Vec::new()));
                    Some(())
                }
                _ => {
                    self.s.j.math = None;
                    let index = Arc::new(MathIndex::default());
                    self.emit(PdfEvent::MathIndex { generation, index })
                }
            },
            PdfCmd::ContentMargins => self.content_margins(),
            PdfCmd::Metadata => {
                let info = self
                    .doc
                    .as_ref()
                    .map_or_else(PdfMetadata::default, |d| text::extract_metadata(&d.doc));
                self.emit(PdfEvent::Metadata { generation, info })
            }
            PdfCmd::Trim => {
                self.sync = None;
                if self.s.j.waiting.is_empty() {
                    self.parsing = None;
                    self.s.sync.latest.store(0, Ordering::Release);
                }
                (self.s.j.last_sync, self.s.j.synced_open) = (None, false);
                render::clear_surface_pool();
                lemma_core::heap::trim();
                Some(())
            }
            PdfCmd::Shutdown => None,
        }
    }
    fn dispatch_renders(&mut self) -> Option<()> {
        if self.doc.is_none() {
            self.s.j.queue.clear();
            return Some(());
        }
        while self.b.inflight < self.s.pool.size {
            let Some(req) = self.s.j.queue.pop_front() else {
                break;
            };
            let key = req.key;
            let (id, bytes) = {
                let d = self.doc.as_mut().unwrap();
                if key.generation != d.gn || key.page as usize >= d.sizes.len() {
                    continue;
                }
                d.read(key.page);
                if key.tile.is_none()
                    && let Some(g) = tile_grid(d.sizes[key.page as usize], key.scale_q)
                {
                    push_tiles(&mut self.s.j.queue, req, g);
                    continue;
                }
                (d.id, d.bytes.clone())
            };
            #[cfg(test)]
            if key.scale_q == tests::PANIC_SCALE_Q {
                panic!("test-triggered pdf worker panic");
            }
            self.report_sizes()?;
            let sl = self.b.slot;
            (self.b.slot, self.b.inflight) = (sl + 1, self.b.inflight + 1);
            let task = PoolTask::Render(self.s.j.buseq, self.s.j.bid, sl, id, bytes, key);
            self.s.pool.push(task, self.tx);
        }
        self.report_sizes()
    }
    fn search_next(&mut self) -> Option<()> {
        let Some(j) = &mut self.s.j.search else {
            return Some(());
        };
        if self.doc.as_ref().map(|d| d.gn) != Some(j.1) {
            self.s.j.search = None;
            return Some(());
        }
        if j.4 >= j.5 {
            return self.finish_search();
        }
        let (page, id, generation) = ((j.3 + j.4) % j.5, j.0, j.1);
        j.4 += 1;
        let matches = if j.2.is_empty() {
            Vec::new()
        } else {
            self.doc
                .as_ref()
                .and_then(|d| Some((d.page(page)?, d.page(page + 1))))
                .map(|(p, n)| j.2.find(&p, n.as_ref()))
                .unwrap_or_default()
        };
        if !matches.is_empty() {
            self.emit(PdfEvent::SearchPage {
                id,
                generation,
                page,
                matches,
            })?;
        }
        self.finish_search()
    }
    fn finish_search(&mut self) -> Option<()> {
        if self
            .s
            .j
            .search
            .as_ref()
            .is_some_and(|j| j.4 >= j.5 || j.2.is_empty())
            && let Some((id, generation, ..)) = self.s.j.search.take()
        {
            return self.emit(PdfEvent::SearchDone { id, generation });
        }
        Some(())
    }
    fn labels_next(&mut self) -> Option<()> {
        let Some(j) = &mut self.s.j.labels else {
            return Some(());
        };
        let Some(d) = self.doc.as_ref().filter(|d| d.gn == j.0) else {
            self.s.j.labels = None;
            return Some(());
        };
        let end = (j.2.len() + SIZES_PER_UNIT).min(j.1 as usize);
        (j.2.len()..end).for_each(|i| j.2.push(links::page_label(&d.doc, i as i32)));
        if j.2.len() < j.1 as usize {
            return Some(());
        }
        let (generation, _, labels) = self.s.j.labels.take().unwrap();
        self.emit(PdfEvent::PageLabels { generation, labels })
    }
    fn math_next(&mut self) -> Option<()> {
        let Some(j) = &mut self.s.j.math else {
            return Some(());
        };
        let Some(d) = self.doc.as_ref().filter(|d| d.gn == j.0) else {
            self.s.j.math = None;
            return Some(());
        };
        let (start, end) = (
            j.1,
            (j.1 as usize + MATH_INDEX_UNIT).min(j.2 as usize) as u32,
        );
        let scan_seq = |s: u32, e: u32, items: &mut Vec<MathItem>, bib: &mut bool| {
            for p in s..e {
                if let Some(pg) = d.page(p) {
                    let (mut f, nb) = math_index::scan_poppler_page(&pg, p, *bib);
                    items.append(&mut f);
                    *bib = nb;
                }
            }
        };
        let workers = self.s.pool.size.min((end - start) as usize);
        j.1 = end;
        if workers >= 2 && end - start >= 4 {
            let (chunk, ib, mut rxs, mut s) = (
                (end - start).div_ceil(workers as u32),
                j.3,
                Vec::with_capacity(workers),
                start,
            );
            while s < end {
                let (e, (rep, rx)) = ((s + chunk).min(end), mpsc::channel());
                self.s.pool.push(
                    PoolTask::MathSlice(d.id, d.bytes.clone(), s, e, ib, rep),
                    self.tx,
                );
                rxs.push((s, e, rx));
                s = e;
            }
            for (s, e, rx) in rxs {
                if let Ok((mut found, nb)) = rx.recv() {
                    if j.3 == ib {
                        j.4.append(&mut found);
                        j.3 = nb;
                    } else {
                        scan_seq(s, e, &mut j.4, &mut j.3);
                    }
                }
            }
        } else {
            scan_seq(start, end, &mut j.4, &mut j.3);
        }
        if j.1 < j.2 {
            return Some(());
        }
        let (generation, _, _, _, items) = self.s.j.math.take().unwrap();
        let index = Arc::new(MathIndex::build(items));
        self.emit(PdfEvent::MathIndex { generation, index })
    }
    fn content_margins(&mut self) -> Option<()> {
        let Some(d) = &self.doc else {
            return self.emit(PdfEvent::ContentMargins {
                generation: 0,
                crop: None,
            });
        };
        let (generation, n) = (d.gn, d.sizes.len());
        let boxes: Vec<_> = (0..n.min(MARGIN_SAMPLES))
            .filter_map(|k| {
                let p = if n <= MARGIN_SAMPLES {
                    k
                } else {
                    k * (n - 1) / (MARGIN_SAMPLES - 1)
                } as u32;
                let pg = d.page(p)?;
                let (pw, ph) = pg.size();
                let (x1, y1, x2, y2) = (pw > 0. && ph > 0.)
                    .then(|| text::extract_page_text(&pg).content_bbox((pw, ph)))??;
                let cl = |v: f64, den: f64| (v / den).clamp(0., 1.);
                let (l, t, r, b) = (
                    cl(x1 - MARGIN_PAD_BP, pw),
                    cl(y1 - MARGIN_PAD_BP, ph),
                    cl(x2 + MARGIN_PAD_BP, pw),
                    cl(y2 + MARGIN_PAD_BP, ph),
                );
                (r > l && b > t).then_some((l, t, r, b))
            })
            .collect();
        let crop = text::compute_content_margins(&boxes);
        self.emit(PdfEvent::ContentMargins { generation, crop })
    }
    fn crop_next(&mut self) -> Option<()> {
        let Some(d) = &mut self.doc else {
            self.s.j.crops.clear();
            return Some(());
        };
        while let Some(req) = self.s.j.crops.pop_front() {
            let Some(pg) = (req.generation == d.gn).then(|| d.page(req.page)).flatten() else {
                continue;
            };
            d.read(req.page);
            match render::render_crop(&pg, req) {
                Ok(Some(c)) => {
                    self.report_sizes()?;
                    return self.emit(PdfEvent::RenderedCrop(c));
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("rendering crop {req:?} failed: {e}"),
            }
        }
        self.report_sizes()
    }
    fn thumb_next(&mut self) -> Option<()> {
        let Some(d) = &mut self.doc else {
            self.s.j.thumbs.clear();
            return Some(());
        };
        while let Some(req) = self.s.j.thumbs.pop_front() {
            let Some(pg) = (req.generation == d.gn && req.width > 0)
                .then(|| d.page(req.page))
                .flatten()
            else {
                continue;
            };
            d.read(req.page);
            match render::render_thumbnail(&pg, req) {
                Ok(t) => {
                    self.report_sizes()?;
                    return self.emit(PdfEvent::Thumbnail(t));
                }
                Err(e) => tracing::warn!("rendering thumbnail {req:?} failed: {e}"),
            }
        }
        self.report_sizes()
    }
    fn open(&mut self, generation: u64, pdf: PathBuf, reload: bool) -> Option<()> {
        let err = |e: &dyn std::fmt::Display| format!("{}: {e}", pdf.display());
        let res = std::fs::read(&pdf).map_err(|e| err(&e)).and_then(|d| {
            let b = glib::Bytes::from_owned(d);
            poppler::Document::from_bytes(&b, None)
                .map(|doc| (b, doc))
                .map_err(|e| err(&e))
        });
        let (bytes, document) = match res {
            Ok(v) => v,
            Err(error) => return self.emit(PdfEvent::OpenFailed { generation, error }),
        };
        self.s.j.doc_id += 1;
        let (id, pages) = (
            self.s.j.doc_id,
            usize::try_from(document.n_pages()).unwrap_or(0),
        );
        let old = self
            .doc
            .as_ref()
            .filter(|o| reload && o.pdf == pdf && o.sizes.len() == pages);
        let doc = Doc::open(
            id,
            generation,
            pdf.clone(),
            bytes.clone(),
            document,
            old,
            false,
        );
        let (rep, page_sizes) = ((doc.left > 0).then(|| doc.sizes.clone()), doc.sizes.clone());
        self.doc = Some(doc);
        self.reset_batch(self.s.pool.seq());
        self.s.j.queue.clear();
        self.s.j.crops.clear();
        (self.s.j.labels, self.s.j.math) = (None, None);
        self.s.j.last_open = Some((id, generation, pdf, bytes, rep));
        self.emit(PdfEvent::Opened {
            generation,
            page_sizes,
        })?;
        self.sync_after_open()
    }
    fn report_sizes(&mut self) -> Option<()> {
        if let Some(d) = &mut self.doc
            && std::mem::take(&mut d.resized)
        {
            let (generation, page_sizes) = (d.gn, d.sizes.clone());
            return self.emit(PdfEvent::PageSizes {
                generation,
                page_sizes,
            });
        }
        Some(())
    }
    fn sync_key(&self) -> Option<SyncKey> {
        let p = self.doc.as_ref()?.pdf.clone();
        let st = synctex_stamp(&p);
        Some((p, st))
    }
    fn sync_query(&mut self, q: SyncQuery) -> Option<()> {
        (self.s.j.last_sync, self.s.j.synced_open) = (Some(Instant::now()), true);
        self.s.j.waiting.push_back(q);
        self.ensure_parse()
    }
    fn drop_sync(&mut self, repl: Option<(SyncKey, Option<Scanner>)>) {
        self.parsing = None;
        self.s.sync.latest.store(0, Ordering::Release);
        let old = match repl {
            Some(v) => self.sync.replace(v),
            None => self.sync.take(),
        };
        self.s.sync.free(old.and_then(|(_, s)| s));
    }
    fn ensure_parse(&mut self) -> Option<()> {
        let Some(key) = self.sync_key() else {
            return self.answer_waiting();
        };
        if self.sync.as_ref().is_some_and(|(k, _)| *k == key) {
            return self.answer_waiting();
        }
        if key.1.is_none() {
            self.drop_sync(Some((key, None)));
            return self.answer_waiting();
        }
        if self.parsing.as_ref().is_some_and(|(_, k)| *k == key) {
            return Some(());
        }
        self.s.j.parses += 1;
        let (ticket, old) = (self.s.j.parses, self.sync.take().and_then(|(_, s)| s));
        match self.s.sync.schedule(ticket, key.clone(), old, self.tx) {
            Ok(()) => {
                self.parsing = Some((ticket, key));
                Some(())
            }
            Err(e) => {
                tracing::warn!("cannot start synctex thread: {e}");
                let sc = Scanner::open(&key.0);
                (self.parsing, self.sync) = (None, Some((key, sc)));
                self.answer_waiting()
            }
        }
    }
    fn parsed(&mut self, ticket: u64, key: SyncKey, scanner: Option<Scanner>) -> Option<()> {
        if self.parsing.as_ref().is_none_or(|(t, _)| *t != ticket) {
            self.s.sync.free(scanner);
            return Some(());
        }
        self.parsing = None;
        if !(self.doc.as_ref().is_some_and(|d| d.pdf == key.0) && synctex_stamp(&key.0) == key.1) {
            self.s.sync.free(scanner);
            return if self.s.j.waiting.is_empty() {
                Some(())
            } else {
                self.ensure_parse()
            };
        }
        self.sync = Some((key, scanner));
        self.answer_waiting()
    }
    fn sync_after_open(&mut self) -> Option<()> {
        let recent = std::mem::take(&mut self.s.j.synced_open)
            || self
                .s
                .j
                .last_sync
                .is_some_and(|t| t.elapsed() < RECENT_SYNC);
        let Some(key) = self.sync_key() else {
            return Some(());
        };
        if self.sync.as_ref().is_some_and(|(k, _)| *k == key)
            || self.parsing.as_ref().is_some_and(|(_, k)| *k == key)
        {
            return Some(());
        }
        self.parsing = None;
        if recent || !self.s.j.waiting.is_empty() {
            return self.ensure_parse();
        }
        self.drop_sync(None);
        Some(())
    }
    fn answer_waiting(&mut self) -> Option<()> {
        while let Some(q) = self.s.j.waiting.pop_front() {
            match q {
                SyncQuery::Forward(file, line) => {
                    let generation = self.doc.as_ref().map_or(0, |d| d.gn);
                    let mut boxes = self
                        .scanner()
                        .map(|s| s.forward(&file, line))
                        .unwrap_or_default();
                    if let Some(d) = &mut self.doc {
                        for b in &mut boxes {
                            let p = b.page.saturating_sub(1);
                            let (sz, rot) = d.turn(p);
                            if (p as usize) < d.sizes.len() {
                                *b = rot.box_to_display(*b, sz);
                            }
                        }
                    }
                    self.report_sizes()?;
                    self.emit(PdfEvent::Forward {
                        generation,
                        file,
                        line,
                        boxes,
                    })?;
                }
                SyncQuery::Inverse(pts) => {
                    let mapped: Vec<_> = pts
                        .into_iter()
                        .filter_map(|(p, x, y)| {
                            let (x, y) = match &mut self.doc {
                                Some(d) if (p as usize) < d.sizes.len() => {
                                    let (sz, rot) = d.turn(p);
                                    rot.point_from_display((x, y), sz)
                                }
                                _ => (x, y),
                            };
                            Some((p.checked_add(1)?, x as f32, y as f32))
                        })
                        .collect();
                    let target = self.scanner().and_then(|s| s.inverse_first_of(&mapped));
                    self.report_sizes()?;
                    self.emit(PdfEvent::Inverse { target })?;
                }
            }
        }
        Some(())
    }
    fn scanner(&mut self) -> Option<&mut Scanner> {
        let pdf = &self.doc.as_ref()?.pdf;
        self.sync
            .as_mut()
            .filter(|((p, _), _)| p == pdf)?
            .1
            .as_mut()
    }
    fn emit(&self, ev: PdfEvent) -> Option<()> {
        self.evs.send_blocking(ev).ok()
    }
}

fn push_tiles(queue: &mut VecDeque<RenderReq>, req: RenderReq, (cols, rows): (u16, u16)) {
    if usize::from(cols) * usize::from(rows) > MAX_AUTO_TILES {
        tracing::warn!(
            "page {} at scale_q {} needs {cols}x{rows} tiles",
            req.key.page,
            req.key.scale_q
        );
        return;
    }
    for r in (0..rows).rev() {
        for c in (0..cols).rev() {
            let key = PageKey {
                tile: Some((c, r)),
                ..req.key
            };
            queue.push_front(RenderReq { key });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SCALE_STEPS;

    pub(crate) const PANIC_SCALE_Q: u16 = 7777;
    const LETTER: (f64, f64) = (612.0, 792.0);
    fn fix(n: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(n)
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
    fn drain(rx: &async_channel::Receiver<PdfEvent>) -> Vec<PdfEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn next(rx: &async_channel::Receiver<PdfEvent>) -> PdfEvent {
        let dl = Instant::now() + Duration::from_secs(10);
        loop {
            match rx.try_recv() {
                Ok(e) => return e,
                Err(async_channel::TryRecvError::Empty) if Instant::now() < dl => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(e) => panic!("no event: {e:?}"),
            }
        }
    }
    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tmp(n: &str) -> Tmp {
        let d = std::env::temp_dir().join(format!("lemma-pdf-w-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Tmp(lemma_core::canonicalize(&d).unwrap())
    }
    fn write_pdf(path: &Path, sizes: &[(f64, f64)], info: Option<&str>) {
        use std::fmt::Write;
        let kids = (0..sizes.len())
            .map(|p| format!("{} 0 R", p + 3))
            .collect::<Vec<_>>()
            .join(" ");
        let mut objs = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", sizes.len()),
        ];
        sizes.iter().for_each(|(w, h)| {
            objs.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Resources << >> >>"
            ))
        });
        let ir = info.map_or(String::new(), |i| {
            objs.push(i.into());
            format!(" /Info {} 0 R", objs.len())
        });
        let (mut s, mut offs) = (String::from("%PDF-1.4\n"), Vec::new());
        for (i, b) in objs.iter().enumerate() {
            offs.push(s.len());
            let _ = write!(s, "{} 0 obj\n{b}\nendobj\n", i + 1);
        }
        let xref = s.len();
        let _ = writeln!(s, "xref\n0 {}\n0000000000 65535 f ", objs.len() + 1);
        offs.iter().for_each(|o| {
            let _ = writeln!(s, "{o:010} 00000 n ");
        });
        let _ = write!(
            s,
            "trailer\n<< /Size {} /Root 1 0 R{ir} >>\nstartxref\n{xref}\n%%EOF\n",
            objs.len() + 1
        );
        std::fs::write(path, s).unwrap();
    }
    fn mk_state() -> State {
        new_state(Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)))
    }
    fn pump(w: &mut Worker, rx: &mpsc::Receiver<Msg>) {
        assert!(
            w.receive(rx.recv_timeout(Duration::from_secs(20)).unwrap())
                .is_some()
        );
    }

    #[test]
    fn worker_restart_synctex_reload_priority_and_metadata() {
        let (tx, rx) = async_channel::unbounded();
        let pdf = spawn(tx);
        pdf.send(PdfCmd::Open {
            generation: 3,
            pdf: fix("pdf/stress.pdf"),
        });
        assert!(matches!(next(&rx), PdfEvent::Opened { generation: 3, .. }));
        pdf.send(PdfCmd::Want(vec![
            req(3, 0, PANIC_SCALE_Q),
            req(3, 4, SCALE_STEPS),
        ]));
        assert!(matches!(next(&rx), PdfEvent::Rendered(r) if r.key == req(3, 4, SCALE_STEPS).key));
        pdf.send(PdfCmd::Want(vec![req(3, 5, SCALE_STEPS)]));
        assert!(matches!(next(&rx), PdfEvent::Rendered(r) if r.key == req(3, 5, SCALE_STEPS).key));
        assert!(pdf.shutdown_and_join(Duration::from_secs(10)));
        let mut q = VecDeque::from([req(1, 2, SCALE_STEPS)]);
        push_tiles(&mut q, req(1, 0, 5 * SCALE_STEPS), (2, 2));
        let tiles: Vec<_> = q.iter().map(|r| r.key.tile).collect();
        assert_eq!(
            tiles,
            [Some((0, 0)), Some((1, 0)), Some((0, 1)), Some((1, 1)), None]
        );
        push_tiles(&mut q, req(1, 0, 5 * SCALE_STEPS), (100, 100));
        let len = std::fs::metadata(fix("proj/main.synctex.gz"))
            .unwrap()
            .len();
        assert_eq!(
            (
                q.len(),
                synctex_stamp(&fix("pdf/stress.pdf")),
                synctex_stamp(&fix("proj/main.pdf")).unwrap().1
            ),
            (5, None, len)
        );

        let d = tmp("sync");
        std::fs::create_dir_all(d.0.join("chapters")).unwrap();
        for f in [
            "main.tex",
            "chapters/yoneda.tex",
            "main.pdf",
            "main.synctex.gz",
        ] {
            std::fs::copy(fix(&format!("proj/{f}")), d.0.join(f)).unwrap();
        }
        let pdf = d.0.join("main.pdf");
        let fwd = || PdfCmd::Forward {
            file: pdf.with_file_name("main.tex"),
            line: 66,
        };
        let open = |generation, p: &Path| PdfCmd::Open {
            generation,
            pdf: p.to_path_buf(),
        };
        let touch = |n: u64| {
            let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + n);
            std::fs::File::options()
                .write(true)
                .open(pdf.with_extension("synctex.gz"))
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        let ((evs, recv), (tx, rx), mut st) =
            (async_channel::unbounded(), mpsc::channel(), mk_state());
        let mut w = Worker::restore(&evs, &tx, &mut st);
        assert!(
            w.handle_cmd(open(1, &pdf), 0).is_some() && w.parsing.is_none() && w.sync.is_none()
        );
        for c in [
            fwd(),
            PdfCmd::Inverse {
                page: 1,
                x_bp: 200.,
                y_bp: 420.,
            },
            PdfCmd::Want(vec![req(1, 0, SCALE_STEPS)]),
        ] {
            let _ = w.handle_cmd(c, 0);
        }
        assert!(w.dispatch_renders().is_some());
        while w.b.inflight > 0 || w.parsing.is_some() {
            pump(&mut w, &rx);
        }
        let out = drain(&recv);
        assert!(out.iter().any(|e| matches!(e, PdfEvent::Rendered(_))));
        assert!(out.iter().any(|e| matches!(e, PdfEvent::Forward { generation: 1, boxes, .. } if boxes.first().map(|b| b.page) == Some(2))));
        assert!(
            out.iter()
                .any(|e| matches!(e, PdfEvent::Inverse { target: Some(t) } if t.line == 66))
        );
        let tid = w.s.sync.thr.as_ref().unwrap().thread().id();
        for n in 1..=3 {
            touch(n);
            assert!(w.handle_cmd(open(1 + n, &pdf), 0).is_some());
        }
        assert_eq!(w.s.sync.thr.as_ref().unwrap().thread().id(), tid);
        while w.parsing.is_some() {
            pump(&mut w, &rx);
        }
        assert!(w.sync.as_ref().is_some_and(|(_, s)| s.is_some()));
        assert!(
            w.handle_cmd(PdfCmd::Trim, 0).is_some()
                && w.sync.is_none()
                && w.s.j.last_sync.is_none()
        );
        touch(4);
        assert!(w.handle_cmd(open(5, &pdf), 0).is_some() && w.parsing.is_none());
        let _ = w.handle_cmd(fwd(), 0);
        let t1 = w.parsing.as_ref().unwrap().0;
        touch(5);
        pump(&mut w, &rx);
        assert!(w.parsing.as_ref().is_some_and(|(t, _)| *t != t1));
        while w.parsing.is_some() {
            pump(&mut w, &rx);
        }
        assert!(drain(&recv).iter().any(
            |e| matches!(e, PdfEvent::Forward { generation: 5, boxes, .. } if !boxes.is_empty())
        ));
        touch(6);
        w.handle_cmd(open(6, &pdf), 0);
        w.handle_cmd(fwd(), 0);
        drop(w);
        let mut w = Worker::restore(&evs, &tx, &mut st);
        assert!(w.resume().is_some());
        while w.parsing.is_some() {
            pump(&mut w, &rx);
        }
        assert!(drain(&recv).iter().any(
            |e| matches!(e, PdfEvent::Forward { generation: 6, boxes, .. } if !boxes.is_empty())
        ));
        drop(w);

        let dir = tmp("all");
        let pdf = dir.0.join("doc.pdf");
        write_pdf(&pdf, &[LETTER; 10], None);
        let ((evs, recv), (tx, rx), mut st) =
            (async_channel::unbounded(), mpsc::channel(), mk_state());
        let mut w = Worker::restore(&evs, &tx, &mut st);
        for c in [
            PdfCmd::PageText { page: 0 },
            PdfCmd::MathIndex,
            PdfCmd::ContentMargins,
            PdfCmd::Metadata,
        ] {
            assert!(w.handle_cmd(c, 0).is_some());
        }
        assert_eq!(drain(&recv).len(), 4);
        assert!(w.handle_cmd(open(1, &pdf), 0).is_some() && w.doc.as_ref().unwrap().left == 0);
        let mut rs = [LETTER; 10];
        rs[7] = (300., 400.);
        write_pdf(&pdf, &rs, None);
        w.handle_cmd(
            PdfCmd::Reload {
                generation: 2,
                pdf: pdf.clone(),
            },
            0,
        );
        w.handle_cmd(PdfCmd::Want(vec![req(2, 7, SCALE_STEPS)]), 0);
        assert!(w.dispatch_renders().is_some());
        while w.b.inflight > 0 {
            pump(&mut w, &rx);
        }
        assert!(
            matches!(&drain(&recv)[..], [PdfEvent::Opened { generation: 1, .. }, PdfEvent::Opened { generation: 2, .. }, PdfEvent::PageSizes { generation: 2, page_sizes }, PdfEvent::Rendered(p)] if page_sizes[7] == (300., 400.) && (p.width, p.height) == (300, 400))
        );

        let pages = SIZES_PER_UNIT + 8;
        write_pdf(&pdf, &vec![LETTER; pages], None);
        w.handle_cmd(open(3, &pdf), 0);
        assert_eq!(w.doc.as_ref().unwrap().left, pages - 1);
        let _ = drain(&recv);
        let cr = CropReq {
            id: 7,
            generation: 3,
            page: 0,
            region_bp: (50., 50., 200., 100.),
            scale: 1.5,
            dark: false,
        };
        for c in [
            PdfCmd::PageLabels,
            PdfCmd::MathIndex,
            PdfCmd::Want(vec![req(3, 0, SCALE_STEPS)]),
            PdfCmd::RenderCrop(cr),
        ] {
            w.handle_cmd(c, 0);
        }
        assert!(
            w.work_next().is_some()
                && matches!(&drain(&recv)[..], [PdfEvent::RenderedCrop(c)] if (c.width, c.height) == (300, 150))
        );
        assert!(w.work_next().is_some());
        while w.b.inflight > 0 {
            pump(&mut w, &rx);
        }
        assert!(matches!(&drain(&recv)[..], [PdfEvent::Rendered(_)]));
        while w.s.j.labels.is_some() || w.s.j.math.is_some() {
            assert!(w.work_next().is_some());
        }
        let out = drain(&recv);
        assert!(out.iter().any(
            |e| matches!(e, PdfEvent::PageLabels { generation: 3, labels } if labels.len() == pages)
        ));
        assert!(
            out.iter()
                .any(|e| matches!(e, PdfEvent::MathIndex { generation: 3, .. }))
        );
        (0..10u64).for_each(|id| {
            w.handle_cmd(PdfCmd::RenderCrop(CropReq { id, ..cr }), 0);
        });
        assert_eq!(
            (
                w.s.j.crops.len(),
                w.s.j.crops.front().unwrap().id,
                w.s.j.crops.back().unwrap().id
            ),
            (MAX_PENDING_CROPS, 6, 9)
        );

        w.handle_cmd(open(4, &fix("proj/main.pdf")), 0);
        drain(&recv);
        w.handle_cmd(PdfCmd::PageText { page: 0 }, 0);
        assert!(
            matches!(drain(&recv).pop(), Some(PdfEvent::PageText { generation: 4, text, .. }) if text.has_boxes())
        );
        w.handle_cmd(PdfCmd::ContentMargins, 0);
        assert!(
            matches!(drain(&recv).pop(), Some(PdfEvent::ContentMargins { crop: Some((l, t, r, b)), .. }) if l > 0.05 && r > 0.65 && t > 0.02 && b > 0.65)
        );
        w.handle_cmd(PdfCmd::MathIndex, 0);
        while w.s.j.math.is_some() {
            assert!(w.work_next().is_some());
        }
        let Some(PdfEvent::MathIndex { index, .. }) = drain(&recv).pop() else {
            panic!()
        };
        use math_index::MathItemKind as K;
        for k in [
            K::Theorem,
            K::Lemma,
            K::Definition,
            K::Proposition,
            K::Equation,
            K::BibEntry,
        ] {
            assert!(index.items().iter().any(|i| i.kind == k));
        }
        assert!(
            index
                .items()
                .iter()
                .any(|i| i.name.as_deref() == Some("fpqc descent"))
        );

        write_pdf(
            &pdf,
            &[LETTER],
            Some(
                "<< /Title (Sheaves and Descent) /Author (A. Mathematician) /Subject (arXiv:2301.01234v2 doi:10.1007/BF02684778) >>",
            ),
        );
        w.handle_cmd(open(5, &pdf), 0);
        drain(&recv);
        w.handle_cmd(PdfCmd::Metadata, 0);
        assert!(
            matches!(drain(&recv).pop(), Some(PdfEvent::Metadata { generation: 5, info }) if info.title.as_deref() == Some("Sheaves and Descent") && info.identifiers == ["arXiv:2301.01234v2", "10.1007/BF02684778"])
        );
    }
}
