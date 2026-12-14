//! Background project search with batched streaming, cancellation, and parallel matching.
use crate::query::{LineHits, Matcher};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::{collections::*, io::Read as _, ops::*, path::*, sync::*, thread::JoinHandle, time::*};

const EXTENSIONS: &[&str] = &["tex", "bib", "sty", "cls", "md"];
const CHANNEL_CAPACITY: usize = 4;
const PARALLEL_THRESHOLD: usize = 8;
const SNIFF_BYTES: u64 = 8192;

crate::defs! {
    #[derive(Clone, Debug, Default)]
    pub struct Scope { pub root: Option<PathBuf>, pub files: Vec<PathBuf>, pub live: Vec<(PathBuf, Arc<str>)>, pub skip_dirs: Vec<PathBuf> }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Limits { pub max_matches: usize, pub max_file_bytes: u64, pub max_walk_entries: usize, pub max_walk_dirs: usize, pub batch_lines: usize, pub batch_interval: Duration, pub line_bytes: usize }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct FileMatches { pub path: PathBuf, pub live: bool, pub lines: Vec<LineMatch>, pub matches: usize, pub complete: bool }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct LineMatch { pub line: u32, pub offset: usize, pub text: String, pub text_start: usize, pub cut_end: bool, pub ranges: Vec<Range<usize>>, pub matches: usize, pub first: Range<usize> }
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Summary { pub files_searched: usize, pub files_with_matches: usize, pub lines: usize, pub matches: usize, pub skipped_binary: usize, pub skipped_large: usize, pub unreadable: usize, pub capped: bool, pub walk_truncated: bool, pub elapsed: Duration }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Event { Files(Vec<FileMatches>), Done(Summary) }
    #[derive(Debug)]
    struct Core { r#gen: AtomicU64, state: Mutex<WState>, wake: Condvar }
    #[derive(Debug)]
    struct Shared { core: Arc<Core>, thread: Mutex<Option<JoinHandle<()>>> }
    #[derive(Clone, Debug)]
    pub struct Searcher { shared: Arc<Shared> }
    #[derive(Debug)]
    pub struct Search { id: u64, events: async_channel::Receiver<Event>, shared: Arc<Shared> }
    enum Out { Hit(FileMatches), Empty, Large, Bin, Unread, Cancel }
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

type Job = (u64, Matcher, Scope, Limits, async_channel::Sender<Event>);
type WState = (Option<Job>, Option<async_channel::Sender<Event>>, bool);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
fn cancel_locked(st: &mut WState, repl: Option<Job>) {
    if let Some(old) = std::mem::replace(&mut st.0, repl) {
        old.4.close();
    }
    if let Some(tx) = st.1.take() {
        tx.close();
    }
}
impl Drop for Shared {
    fn drop(&mut self) {
        self.core.r#gen.fetch_add(1, Ordering::SeqCst);
        let mut st = lock(&self.core.state);
        st.2 = true;
        cancel_locked(&mut st, None);
        drop(st);
        self.core.wake.notify_one();
        if let Some(h) = lock(&self.thread).take() {
            let _ = h.join();
        }
    }
}

impl Default for Searcher {
    fn default() -> Self {
        Self::new()
    }
}
impl Searcher {
    pub fn new() -> Self {
        let core = Arc::new(Core {
            r#gen: AtomicU64::new(0),
            state: Mutex::default(),
            wake: Condvar::new(),
        });
        Self {
            shared: Arc::new(Shared {
                core,
                thread: Mutex::new(None),
            }),
        }
    }
    pub fn start(&self, matcher: Matcher, scope: Scope, limits: Limits) -> Search {
        let id = self.shared.core.r#gen.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, events) = async_channel::bounded(CHANNEL_CAPACITY);
        let mut slot = lock(&self.shared.thread);
        let ok = slot.is_some() || {
            let c = Arc::clone(&self.shared.core);
            std::thread::Builder::new()
                .name("lemma-search".into())
                .spawn(move || worker_loop(c))
                .map(|h| *slot = Some(h))
                .is_ok()
        };
        drop(slot);
        if ok {
            cancel_locked(
                &mut lock(&self.shared.core.state),
                Some((id, matcher, scope, limits, tx)),
            );
            self.shared.core.wake.notify_one();
        }
        Search {
            id,
            events,
            shared: Arc::clone(&self.shared),
        }
    }
    pub fn cancel(&self) {
        self.shared.core.r#gen.fetch_add(1, Ordering::SeqCst);
        cancel_locked(&mut lock(&self.shared.core.state), None);
    }
}

impl Search {
    pub fn events(&self) -> &async_channel::Receiver<Event> {
        &self.events
    }
    pub fn is_current(&self) -> bool {
        self.shared.core.r#gen.load(Ordering::SeqCst) == self.id
    }
    pub fn cancel(&self) {
        let g = &self.shared.core.r#gen;
        if g.compare_exchange(self.id, self.id + 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.events.close();
        }
    }
    pub fn wait(self) -> (Vec<FileMatches>, Option<Summary>) {
        let (mut files, mut sum) = (Vec::new(), None);
        while let Ok(ev) = self.events.recv_blocking() {
            match ev {
                Event::Files(b) => files.extend(b),
                Event::Done(s) => sum = Some(s),
            }
        }
        (files, sum)
    }
}

fn worker_loop(core: Arc<Core>) {
    loop {
        let job = {
            let mut st = lock(&core.state);
            st.1 = None;
            loop {
                if let Some(j) = st.0.take() {
                    st.1 = Some(j.4.clone());
                    break j;
                }
                if st.2 {
                    return;
                }
                st = core.wake.wait(st).unwrap_or_else(PoisonError::into_inner);
            }
        };
        let tx = job.4.clone();
        run_job(&core, job);
        tx.close();
    }
}

fn collect_paths(
    scope: &Scope,
    lim: &Limits,
    stop: impl Fn() -> bool,
) -> Option<(Vec<PathBuf>, bool)> {
    let (mut seen, mut paths, mut trunc) = (HashSet::new(), Vec::new(), false);
    let mut push = |p: PathBuf| {
        if seen.insert(p.clone()) {
            paths.push(p);
        }
    };
    for p in &scope.files {
        (!stop()).then_some(())?;
        push(p.clone());
    }
    if let Some(root) = &scope.root {
        let (mut q, mut dirs, mut ents) = (VecDeque::from([root.clone()]), 0, 0);
        'walk: while let Some(dir) = q.pop_front() {
            (!stop()).then_some(())?;
            if dirs >= lim.max_walk_dirs {
                trunc = true;
                break;
            }
            dirs += 1;
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut es: Vec<_> = rd.flatten().collect();
            es.sort_by_key(|e| e.file_name());
            for e in es {
                ents += 1;
                if ents > lim.max_walk_entries {
                    trunc = true;
                    break 'walk;
                }
                if e.file_name().as_encoded_bytes().starts_with(b".") {
                    continue;
                }
                let Ok(k) = e.file_type() else { continue };
                let p = e.path();
                if k.is_dir() && !scope.skip_dirs.contains(&p) {
                    q.push_back(p);
                } else if k.is_file()
                    && p.extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|x| EXTENSIONS.iter().any(|k| k.eq_ignore_ascii_case(x)))
                {
                    push(p);
                }
            }
        }
    }
    for (p, _) in &scope.live {
        (!stop()).then_some(())?;
        push(p.clone());
    }
    Some((paths, trunc))
}

fn run_job(core: &Core, (id, m, scope, lim, tx): Job) {
    let started = Instant::now();
    let stop = || core.r#gen.load(Ordering::Relaxed) != id;
    let send = |ev: Event| !stop() && tx.send_blocking(ev).is_ok();
    let Some((paths, walk_truncated)) = collect_paths(&scope, &lim, stop) else {
        return;
    };
    let live: HashMap<&Path, &Arc<str>> =
        scope.live.iter().map(|(p, t)| (p.as_path(), t)).collect();
    let (mut batch, mut blines, mut last_sent) = (Vec::new(), 0usize, None::<Instant>);
    let mut sum = Summary {
        walk_truncated,
        ..Summary::default()
    };

    let mut accept = |out: Out| -> ControlFlow<()> {
        if stop() {
            return ControlFlow::Break(());
        }
        let mut fm = match out {
            Out::Hit(fm) => {
                sum.files_searched += 1;
                fm
            }
            Out::Empty => {
                sum.files_searched += 1;
                return ControlFlow::Continue(());
            }
            Out::Large => {
                sum.skipped_large += 1;
                return ControlFlow::Continue(());
            }
            Out::Bin => {
                sum.skipped_binary += 1;
                return ControlFlow::Continue(());
            }
            Out::Unread => {
                sum.unreadable += 1;
                return ControlFlow::Continue(());
            }
            Out::Cancel => return ControlFlow::Break(()),
        };
        let room = lim.max_matches.saturating_sub(sum.matches);
        if fm.matches >= room {
            let (mut acc, mut take) = (0, 0);
            for l in &fm.lines {
                (acc, take) = (acc + l.matches, take + 1);
                if acc >= room {
                    break;
                }
            }
            fm.lines.truncate(take);
            (fm.matches, fm.complete) = (acc, false);
        }
        sum.files_with_matches += 1;
        sum.lines += fm.lines.len();
        sum.matches += fm.matches;
        blines += fm.lines.len();
        batch.push(fm);
        if last_sent.is_none_or(|t| blines >= lim.batch_lines || t.elapsed() >= lim.batch_interval)
        {
            (blines, last_sent) = (0, Some(Instant::now()));
            if !send(Event::Files(std::mem::take(&mut batch))) {
                return ControlFlow::Break(());
            }
        }
        if sum.matches >= lim.max_matches {
            sum.capped = true;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    };

    let ctx = (&m, &lim);
    let done = if paths.len() < PARALLEL_THRESHOLD {
        let (mut buf, mut lat) = (Vec::new(), String::new());
        paths
            .iter()
            .try_for_each(|p| {
                accept(search_one(
                    p,
                    live.get(p.as_path()).copied(),
                    ctx,
                    &mut buf,
                    &mut lat,
                    stop,
                ))
            })
            .is_continue()
    } else {
        let nw = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(2, 4);
        let (ni, st) = (AtomicUsize::new(0), AtomicBool::new(false));
        let (rtx, rrx) = async_channel::bounded::<(usize, Out)>(nw * 4);
        std::thread::scope(|s| {
            for _ in 0..nw {
                let (rtx, ps, lv, ni, st) = (rtx.clone(), &paths, &live, &ni, &st);
                s.spawn(move || {
                    let (mut buf, mut lat) = (Vec::new(), String::new());
                    let halted = || st.load(Ordering::Relaxed) || stop();
                    while !halted() {
                        let i = ni.fetch_add(1, Ordering::Relaxed);
                        if i >= ps.len() {
                            break;
                        }
                        let o = search_one(
                            &ps[i],
                            lv.get(ps[i].as_path()).copied(),
                            ctx,
                            &mut buf,
                            &mut lat,
                            halted,
                        );
                        if rtx.send_blocking((i, o)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(rtx);
            let (mut nxt, mut rdy) = (0usize, BTreeMap::new());
            while nxt < paths.len() {
                let Ok((idx, out)) = rrx.recv_blocking() else {
                    break;
                };
                rdy.insert(idx, out);
                while let Some(out) = rdy.remove(&nxt) {
                    nxt += 1;
                    if accept(out).is_break() {
                        st.store(true, Ordering::Relaxed);
                        rrx.close();
                        return false;
                    }
                }
            }
            nxt == paths.len()
        })
    };
    if (!done && !sum.capped) || stop() || (!batch.is_empty() && !send(Event::Files(batch))) {
        return;
    }
    sum.elapsed = started.elapsed();
    send(Event::Done(sum));
}

fn search_one(
    p: &Path,
    lv: Option<&Arc<str>>,
    (m, lim): (&Matcher, &Limits),
    buf: &mut Vec<u8>,
    lat: &mut String,
    stop: impl Fn() -> bool,
) -> Out {
    if stop() {
        return Out::Cancel;
    }
    let (text, live): (&str, bool) = match lv {
        Some(t) => (t, true),
        None => {
            if let Err(skip) = read_into(p, lim.max_file_bytes, buf) {
                return skip;
            }
            match std::str::from_utf8(buf) {
                Ok(s) => (s, false),
                Err(_) => {
                    if m.ascii_literal_finder()
                        .is_some_and(|f| f.find(buf).is_none())
                    {
                        return Out::Empty;
                    }
                    lat.clear();
                    lat.extend(buf.iter().map(|&b| match b {
                        0xA4 => '€',
                        0xA6 => 'Š',
                        0xA8 => 'š',
                        0xB4 => 'Ž',
                        0xB8 => 'ž',
                        0xBC => 'Œ',
                        0xBD => 'œ',
                        0xBE => 'Ÿ',
                        _ => char::from(b),
                    }));
                    (lat.as_str(), false)
                }
            }
        }
    };
    let (mut lines, mut matches, mut chk) = (Vec::new(), 0, 0u32);
    let flow = m.for_each_line(text, |h| {
        chk += 1;
        if chk.is_multiple_of(512) && stop() {
            return ControlFlow::Break(());
        }
        matches += h.ranges.len();
        lines.push(line_match(text, &h, lim.line_bytes));
        if matches >= lim.max_matches {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    let complete = matches < lim.max_matches;
    if flow.is_break() && complete {
        Out::Cancel
    } else if lines.is_empty() {
        Out::Empty
    } else {
        Out::Hit(FileMatches {
            path: p.to_path_buf(),
            live,
            lines,
            matches,
            complete,
        })
    }
}

fn read_into(path: &Path, max_bytes: u64, buf: &mut Vec<u8>) -> Result<(), Out> {
    let mut f = std::fs::File::open(path).map_err(|_| Out::Unread)?;
    let size = f.metadata().map_err(|_| Out::Unread)?.len();
    if size > max_bytes {
        return Err(Out::Large);
    }
    buf.clear();
    let read_chk = |f: &mut std::fs::File, buf: &mut Vec<u8>, lim: u64| -> Result<usize, Out> {
        let prev = buf.len();
        let n = f
            .by_ref()
            .take(lim)
            .read_to_end(buf)
            .map_err(|_| Out::Unread)?;
        if buf.len() as u64 > max_bytes {
            return Err(Out::Large);
        }
        if memchr::memchr(0, &buf[prev..]).is_some() {
            return Err(Out::Bin);
        }
        Ok(n)
    };
    let head = read_chk(&mut f, buf, SNIFF_BYTES.min(max_bytes + 1))?;
    if head as u64 == SNIFF_BYTES {
        buf.reserve((size as usize).min(max_bytes as usize).saturating_sub(head));
        read_chk(
            &mut f,
            buf,
            max_bytes.saturating_sub(head as u64).saturating_add(1),
        )?;
    }
    Ok(())
}

fn line_match(text: &str, h: &LineHits, lb: usize) -> LineMatch {
    let raw = &text[h.span.clone()];
    let line = raw.strip_suffix('\r').unwrap_or(raw);
    let first = h.ranges[0].start.min(line.len())..h.ranges[0].end.min(line.len());
    let (s, e) = if line.len() <= lb {
        (0, line.len())
    } else {
        let s = line.floor_char_boundary(first.start.saturating_sub(lb / 8));
        (s, line.ceil_char_boundary((s + lb).max(first.end)))
    };
    let ranges = h
        .ranges
        .iter()
        .filter(|r| r.start <= e && r.end >= s)
        .map(|r| r.start.clamp(s, e) - s..r.end.clamp(s, e) - s)
        .collect();
    LineMatch {
        line: h.line,
        offset: h.span.start,
        text: line[s..e].into(),
        text_start: s,
        cut_end: e < line.len(),
        ranges,
        matches: h.ranges.len(),
        first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Query;
    #[test]
    fn persistent_worker_reuses_one_thread_and_wakes_on_cancel_while_full() {
        let s = Searcher::new();
        assert!(s.shared.thread.lock().unwrap().is_none());
        let m = Query::plain("needle").matcher().unwrap();
        let sc = |n: usize| Scope {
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
        let lim = Limits {
            batch_lines: 1,
            ..Limits::default()
        };
        let (f, sum) = s.start(m.clone(), sc(2), lim.clone()).wait();
        assert!(f.len() == 2 && sum.is_some());
        let tid = || {
            s.shared
                .thread
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .thread()
                .id()
        };
        let (id0, blk) = (tid(), s.start(m.clone(), sc(32), lim.clone()));
        let dl = Instant::now() + Duration::from_secs(5);
        while blk.events().len() < CHANNEL_CAPACITY && Instant::now() < dl {
            std::thread::yield_now();
        }
        let (f, sum) = s.start(m, sc(1), lim).wait();
        assert!(f.len() == 1 && sum.is_some() && tid() == id0);
        drop((blk, s));
    }
}
