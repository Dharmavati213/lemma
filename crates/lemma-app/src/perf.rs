//! `LEMMA_PERF` timing scenarios (`startup`, `typing`, `pdf-scroll`).

use crate::window::WindowState;
use gtk::gdk;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const ENV: &str = "LEMMA_PERF";
pub const T0_ENV: &str = "LEMMA_PERF_T0";
pub const KEYS_ENV: &str = "LEMMA_PERF_KEYS";
pub const FULLSCREEN_ENV: &str = "LEMMA_PERF_FULLSCREEN";

const FRAME_TIMEOUT: Duration = Duration::from_secs(3);
const SETTLE: Duration = Duration::from_millis(2000);
const SCROLL_SPEED: f64 = 2400.0;
const SCROLL_TIME: Duration = Duration::from_secs(3);
const SCRIPT: &str = "We have $x_n \\to \\alpha$ by \\cite{Vistoli} and \\ref{eq:cocycle}, so \
                      every map $f\\colon X \\to Y$ is flat. Hence $H^i(X, \\cF) = 0$ for $i > 0$.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    Startup,
    Typing,
    PdfScroll,
}

pub fn parse(value: &str) -> Result<Vec<Scenario>, String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| match n {
            "startup" => Ok(Scenario::Startup),
            "typing" => Ok(Scenario::Typing),
            "pdf-scroll" => Ok(Scenario::PdfScroll),
            _ => Err(format!("{ENV}: unknown scenario {n:?}")),
        })
        .collect()
}

pub fn requested() -> Vec<Scenario> {
    std::env::var(ENV)
        .ok()
        .and_then(|v| parse(&v).ok())
        .unwrap_or_default()
}

thread_local! {
    static MARKS: RefCell<Vec<(&'static str, Duration)>> = const { RefCell::new(Vec::new()) };
}

pub fn mark(name: &'static str, started: Instant) {
    if requested().contains(&Scenario::Startup) {
        MARKS.with(|m| m.borrow_mut().push((name, started.elapsed())));
    }
}

pub fn watch_first_frame(window: &impl IsA<gtk::Widget>, started: Instant) {
    if !requested().contains(&Scenario::Startup) {
        return;
    }
    let Some(clock) = window.frame_clock() else {
        return;
    };
    let slot: Rc<Cell<Option<glib::SignalHandlerId>>> = Rc::default();
    let s2 = slot.clone();
    slot.set(Some(clock.connect_after_paint(move |clock| {
        let mut line = since_start("first_frame_ms", started);
        MARKS.with(|m| {
            for (name, at) in m.borrow().iter() {
                let _ = write!(line, " {name}_ms={:.2}", at.as_secs_f64() * 1e3);
            }
        });
        println!("[perf] startup {line}");
        if let Some(id) = s2.take() {
            clock.disconnect(id);
        }
    })));
}

fn since_start(key: &str, started: Instant) -> String {
    let mut out = format!("{key}={:.2}", started.elapsed().as_secs_f64() * 1e3);
    let t0 = std::env::var(T0_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u128>().ok());
    if let (Some(t0), Ok(now)) = (t0, SystemTime::now().duration_since(UNIX_EPOCH)) {
        let _ = write!(
            out,
            " exec_{key}={:.1}",
            now.as_nanos().saturating_sub(t0) as f64 / 1e6
        );
    }
    out
}

pub async fn run(state: &Rc<WindowState>, started: Instant) -> Result<(), String> {
    let Ok(val) = std::env::var(ENV) else {
        return Ok(());
    };
    let scenarios = parse(&val)?;
    if std::env::var(FULLSCREEN_ENV).is_ok_and(|v| v == "1") {
        state.window.fullscreen();
        glib::timeout_future(Duration::from_millis(300)).await;
        crate::testmode::wait_for_frames(&state.window, 1).await;
    }
    let mut fails = Vec::new();
    for sc in scenarios {
        let res = match sc {
            Scenario::Startup => {
                crate::testmode::wait_for_frames(&state.window, 1).await;
                println!("[perf] startup {}", since_start("ready_ms", started));
                Ok(())
            }
            Scenario::Typing => typing(state).await,
            Scenario::PdfScroll => pdf_scroll(state).await,
        };
        if let Err(e) = res {
            fails.push(format!("{ENV} {sc:?}: {e}"));
        }
    }
    if fails.is_empty() {
        Ok(())
    } else {
        Err(fails.join("; "))
    }
}

#[derive(Clone, Copy)]
struct Frame {
    start: Instant,
    end: Instant,
    end_us: i64,
    counter: i64,
}

#[derive(Default)]
struct Log {
    started: Cell<Option<Instant>>,
    frames: RefCell<Vec<Frame>>,
    presented: RefCell<BTreeMap<i64, i64>>,
    refresh_us: Cell<i64>,
}

struct Recorder {
    clock: gdk::FrameClock,
    handlers: Vec<glib::SignalHandlerId>,
    log: Rc<Log>,
    painted: async_channel::Receiver<()>,
}

impl Recorder {
    fn new(widget: &impl IsA<gtk::Widget>) -> Result<Self, String> {
        let clock = widget.frame_clock().ok_or("the window is not realized")?;
        let log = Rc::new(Log::default());
        let (tx, painted) = async_channel::unbounded();
        let (l1, l2) = (log.clone(), log.clone());
        let before = clock.connect_before_paint(move |_| l1.started.set(Some(Instant::now())));
        let after = clock.connect_after_paint(move |clk| {
            let (end, end_us, counter) =
                (Instant::now(), glib::monotonic_time(), clk.frame_counter());
            let start = l2.started.take().unwrap_or(end);
            l2.frames.borrow_mut().push(Frame {
                start,
                end,
                end_us,
                counter,
            });
            harvest(clk, &l2, counter - 1);
            let _ = tx.try_send(());
        });
        Ok(Self {
            clock,
            handlers: vec![before, after],
            log,
            painted,
        })
    }
    fn drain(&self) {
        while self.painted.try_recv().is_ok() {}
    }
    async fn next_frame(&self) -> bool {
        glib::future_with_timeout(FRAME_TIMEOUT, self.painted.recv())
            .await
            .is_ok_and(|r| r.is_ok())
    }
    fn presented(&self, counter: i64) -> Option<i64> {
        harvest(&self.clock, &self.log, counter);
        self.log.presented.borrow().get(&counter).copied()
    }
    fn refresh_us(&self) -> i64 {
        match self.log.refresh_us.get() {
            0 => 16_667,
            r => r,
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        for id in self.handlers.drain(..) {
            self.clock.disconnect(id);
        }
    }
}

fn harvest(clock: &gdk::FrameClock, log: &Log, last: i64) {
    let mut pres = log.presented.borrow_mut();
    for c in (last - 15).max(0)..=last {
        if pres.contains_key(&c) {
            continue;
        }
        let Some(t) = clock.timings(c).filter(|t| t.is_complete()) else {
            continue;
        };
        if t.refresh_interval() > 0 {
            log.refresh_us.set(t.refresh_interval());
        }
        if t.presentation_time() > 0 {
            pres.insert(c, t.presentation_time());
        }
    }
}

fn size(state: &WindowState) -> String {
    format!("{}x{}", state.window.width(), state.window.height())
}

pub fn summary(name: &str, mut values: Vec<f64>) -> String {
    if values.is_empty() {
        return String::new();
    }
    values.sort_by(f64::total_cmp);
    let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
    format!(
        " {name}_p50={:.2} {name}_p99={:.2} {name}_max={:.2}",
        at(0.5),
        at(0.99),
        values[values.len() - 1]
    )
}

fn slowest(values: &[f64]) -> String {
    let mut idx: Vec<(usize, f64)> = values.iter().copied().enumerate().collect();
    idx.sort_by(|a, b| b.1.total_cmp(&a.1));
    idx.iter()
        .take(3)
        .map(|(i, v)| format!("{i}:{v:.1}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn next_gap(seed: &mut u64) -> Duration {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    Duration::from_millis(35 + (*seed >> 33) % 31)
}

struct Key {
    handler: f64,
    paint: f64,
    to_frame: f64,
    pending: Option<(i64, i64)>,
    to_screen: Option<f64>,
}

fn resolve_screen(rec: &Recorder, samples: &mut [Key]) {
    for k in samples {
        if let Some((t0, c)) = k.pending
            && let Some(p) = rec.presented(c)
        {
            k.to_screen = Some((p - t0) as f64 / 1e3);
            k.pending = None;
        }
    }
}

async fn typing(state: &Rc<WindowState>) -> Result<(), String> {
    let ed = state.active_editor().ok_or("no document is open")?;
    let keys = std::env::var(KEYS_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200usize)
        .max(1);
    glib::timeout_future(SETTLE).await;
    let (view, buf) = (ed.view().clone(), ed.buffer().clone());
    let lines = buf.line_count();
    let mut at = buf
        .iter_at_line(lines / 2)
        .ok_or("the document has no middle line")?;
    if !at.ends_line() {
        at.forward_to_line_end();
    }
    buf.place_cursor(&at);
    view.emit_insert_at_cursor("\n\n");
    view.scroll_to_mark(&buf.get_insert(), 0.0, true, 0.0, 0.5);
    glib::timeout_future(Duration::from_millis(500)).await;
    crate::testmode::wait_for_frames(&state.window, 1).await;

    let rec = Recorder::new(&state.window)?;
    let (mut samples, mut seed, mut missed) = (Vec::with_capacity(keys), 0x5eed_u64, 0);
    let mut script = SCRIPT.chars().chain(std::iter::once('\n')).cycle();
    for _ in 0..keys {
        glib::timeout_future(next_gap(&mut seed)).await;
        resolve_screen(&rec, &mut samples);
        let mut txt = [0u8; 4];
        rec.drain();
        let (t0, t0_us) = (Instant::now(), glib::monotonic_time());
        view.emit_insert_at_cursor(script.next().unwrap_or(' ').encode_utf8(&mut txt));
        let t1 = Instant::now();
        if !rec.next_frame().await {
            missed += 1;
            continue;
        }
        let Some(f) = rec.log.frames.borrow().last().copied() else {
            continue;
        };
        samples.push(Key {
            handler: (t1 - t0).as_secs_f64() * 1e3,
            paint: (f.end - f.start).as_secs_f64() * 1e3,
            to_frame: (f.end - t0).as_secs_f64() * 1e3,
            pending: Some((t0_us, f.counter)),
            to_screen: None,
        });
    }
    glib::timeout_future(Duration::from_millis(100)).await;
    resolve_screen(&rec, &mut samples);
    let file = ed
        .document()
        .path()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let get = |f: fn(&Key) -> f64| samples.iter().map(f).collect::<Vec<_>>();
    let screen: Vec<f64> = samples.iter().filter_map(|k| k.to_screen).collect();
    println!(
        "[perf] typing file={file} lines={lines} window={} keys={} timeouts={missed}{}{}{}{}{} slowest={}",
        size(state),
        samples.len(),
        summary("handler", get(|k| k.handler)),
        summary("paint", get(|k| k.paint)),
        summary("work", get(|k| k.handler + k.paint)),
        summary("to_frame", get(|k| k.to_frame)),
        summary("to_screen", screen),
        slowest(&get(|k| k.to_frame)),
    );
    if samples.is_empty() {
        Err("no keystroke was painted".into())
    } else {
        Ok(())
    }
}

async fn pdf_scroll(state: &Rc<WindowState>) -> Result<(), String> {
    crate::testmode::pdf::run_demo(state.clone()).await?;
    let view = state
        .pdf
        .get()
        .ok_or("there is no PDF preview")?
        .view()
        .clone();
    scroll(state, &view, "pages3").await?;
    view.set_fit_width();
    let rendered = || {
        let vis = view.visible_pages();
        view.render_scale_q() == lemma_pdf::scale_q(view.zoom(), view.device_scale())
            && !vis.is_empty()
            && vis.clone().all(|p| view.is_page_rendered(p))
    };
    crate::testmode::wait_until(Duration::from_secs(10), "fit-width pages", rendered).await?;
    scroll(state, &view, "fit-width").await
}

async fn scroll(
    state: &WindowState,
    view: &crate::pdf::pdf_view::PdfView,
    zoom: &str,
) -> Result<(), String> {
    view.set_scroll_position(0.0, 0.0);
    crate::testmode::wait_for_frames(&state.window, 2).await;
    let rec = Recorder::new(&state.window)?;
    let (first, done) = (Rc::new(Cell::new(None::<i64>)), Rc::new(Cell::new(false)));
    let (f, d) = (first.clone(), done.clone());
    let tick = view.add_tick_callback(move |v, clk| {
        let now = clk.frame_time();
        let t0 = *f.get().get_or_insert(now);
        f.set(Some(t0));
        let el = (now - t0) as f64 / 1e6;
        if el >= SCROLL_TIME.as_secs_f64() {
            d.set(true);
            return glib::ControlFlow::Break;
        }
        v.set_scroll_position(v.scroll_position().0, SCROLL_SPEED * el);
        glib::ControlFlow::Continue
    });
    let deadline = Instant::now() + SCROLL_TIME + FRAME_TIMEOUT;
    while !done.get() {
        if Instant::now() > deadline {
            tick.remove();
            return Err(format!("{zoom}: the scroll did not finish"));
        }
        glib::timeout_future(Duration::from_millis(20)).await;
    }
    glib::timeout_future(Duration::from_millis(100)).await;
    let frames = rec.log.frames.borrow().clone();
    let paint: Vec<f64> = frames
        .iter()
        .map(|f| (f.end - f.start).as_secs_f64() * 1e3)
        .collect();
    let mut times: Vec<i64> = frames
        .iter()
        .filter_map(|f| rec.presented(f.counter))
        .collect();
    let presented = times.len();
    let source = if presented * 10 >= frames.len() * 9 {
        "presented"
    } else {
        times = frames.iter().map(|f| f.end_us).collect();
        "painted"
    };
    let interval: Vec<f64> = times
        .windows(2)
        .map(|w| (w[1] - w[0]) as f64 / 1e3)
        .collect();
    let refresh = rec.refresh_us() as f64 / 1e3;
    let missed = interval.iter().filter(|&&i| i > refresh * 1.5).count();
    let span = match (times.first(), times.last()) {
        (Some(a), Some(b)) if b > a => (b - a) as f64 / 1e6,
        _ => 0.0,
    };
    let fps = if span > 0.0 {
        (times.len() - 1) as f64 / span
    } else {
        0.0
    };
    println!(
        "[perf] pdf-scroll zoom={zoom} scale={:.0}% window={} pane={}x{} frames={} \
         presented={presented} refresh_ms={refresh:.2} intervals={source} fps={fps:.1} \
         missed={missed}{}{}",
        view.zoom() * 100.0,
        size(state),
        view.width(),
        view.height(),
        frames.len(),
        summary("paint", paint),
        summary("interval", interval),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenarios_summaries_and_gaps() {
        assert_eq!(
            parse("startup, typing,pdf-scroll,").unwrap(),
            vec![Scenario::Startup, Scenario::Typing, Scenario::PdfScroll]
        );
        assert_eq!(parse("").unwrap(), vec![]);
        assert!(parse("typing,scroll").unwrap_err().contains("\"scroll\""));
        assert_eq!(summary("x", vec![]), "");
        let vals: Vec<f64> = (1..=100).rev().map(f64::from).collect();
        assert_eq!(
            summary("work", vals),
            " work_p50=51.00 work_p99=99.00 work_max=100.00"
        );
        assert_eq!(
            (slowest(&[1.0, 9.5, 3.0, 700.3]), slowest(&[])),
            ("3:700.3,1:9.5,2:3.0".into(), String::new())
        );
        let mut seed = 1;
        let gaps: Vec<_> = (0..1000).map(|_| next_gap(&mut seed)).collect();
        assert!(gaps.iter().all(|g| (35..=65).contains(&g.as_millis())));
        assert!(gaps.iter().any(|g| g.as_millis() < 40) && gaps.iter().any(|g| g.as_millis() > 60));
    }
}
