//! The math hover preview in the editor (ARCHITECTURE §5 "Math hover preview"). The TeX side
//! is the `lemma-preview` crate.
//!
//! # The hover
//!
//! A hover provider (`editor::hover` at [`hover::PRIORITY_MATH`], below references and
//! citations) answers inside math — inline, display or a math environment, from the scanner's
//! line states — and inside the environments of `[preview] envs` (`tikzcd`), with the rendered
//! formula. Its range is the whole formula (delimiters included), so the popover stays while
//! the pointer moves inside it. `[preview] math_hover = false` turns it off (the provider is
//! registered only while it is on, following reloads); documents that are not LaTeX get none.
//!
//! The formula is compiled with its project's preamble: the root document (the hovered one when
//! it is complete, else its `% !TEX root`, subfiles parent, the project index's root that
//! includes it, or the last build's root) gives the preamble from its live buffer when it is
//! open, from disk otherwise; definitions from outside the preamble (the root's body and the
//! hovered chapter) come along. A document without a root uses `lemma_preview`'s default
//! preamble.
//!
//! The rendered formula is a [`FormulaPicture`]: an alpha mask painted in the popover's text
//! colour (it follows the light or dark style, live), or the colours themselves when the formula
//! has some (inverted with the hue kept in dark mode). It is rendered at the editor font's size
//! and the display's scale, and shrunk to [`MAX_WIDTH`] when wider. A TeX error is shown briefly
//! instead (the message and TeX's context), as is a timeout.
//!
//! # Costs
//!
//! Nothing happens before the first hover that finds a formula: no thread, no cache, no file
//! ([`is_loaded`]). Then one pipeline serves every window of the process: at most one render
//! runs (on the jobs thread), and a request made meanwhile waits in a single slot that a newer
//! one replaces (the latest wins); rendered formulas are kept in an LRU cache of `[preview]
//! cache` entries (and at most [`CACHE_BYTES`] of pixels), keyed by the preamble, the
//! definitions, the formula and the scale, so hovering a formula again shows it at once. No TeX
//! process stays alive. A document's preamble and definitions are read from its whole text, and
//! kept through the edits that cannot change them (`lemma_preview::EditWatch`: typing in the
//! body, outside definitions and environment names), so a pause in typing does not read the
//! text again.
//!
//! The formats live in `Paths::preview_cache_dir()`; scripted runs (and windows without
//! paths) use a temporary directory that goes with the window, or with the application when it
//! quits first, and tests set their own ([`set_cache_dir`]). A quit also kills the TeX run going
//! on (`lemma_preview::stop_all`).
//!
//! # Live preview
//!
//! With `[preview] live = true` (the default), while the cursor is inside math — inline `$…$` /
//! `\(…\)`, display math, or an environment of `[preview] envs` and the editor is in insert mode (always, without Vim),
//! the formula is rendered in a card below it, [`LIVE_DELAY`] after the last change or cursor
//! move. The space is reserved with `pixels-below-lines` on the formula's last line (tag
//! [`LIVE_TAG`]) and the card is an overlay of the view, so it never covers text. It keeps the
//! last good picture (dimmed) with the error under it while the formula does not compile, and
//! goes away when the cursor leaves the formula or insert mode. The view's signals are only
//! connected while `live` is on.
//!
//! Hooks: [`install`] once per window; [`attach`] / [`detach`] per editor tab (after the hover
//! registry exists; detach before it goes); [`run_demo`] is `--demo math-preview` (resolves
//! when a rendered formula is shown, for `k-math-preview.png` in light and dark).

use super::hover::{self, HoverContent, HoverCtx, ProviderId};
use super::{Editor, TexView, Trigger, VimMode};
use crate::document::{DocRef, Document, ObserverId};
use crate::settings::ConfigFile;
use crate::window::WindowState;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, graphene, gsk};
use lemma_core::TextEdit;
use lemma_preview::{
    DEFAULT_PREAMBLE, EditWatch, Formula, Job, Lru, Outcome, Point, PreambleSource, PreviewError,
    Previewer, cache_key, doc_parts, find_formula, preamble_hash,
};
use lemma_syntax::Lines;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the live preview waits after the last change or cursor move.
pub const LIVE_DELAY: Duration = Duration::from_millis(400);
/// How long an uncached live render runs before showing the subtle "Updating…" caption.
const UPDATING_DELAY: Duration = Duration::from_millis(250);
/// Gap between a hover formula picture and its compact "Copy PNG" icon button.
const COPY_GAP: i32 = 6;
/// The most pixel data the cache holds (besides its `[preview] cache` entries).
pub const CACHE_BYTES: usize = 16 << 20;
/// Formulas wider than this (logical pixels) are shown smaller.
pub const MAX_WIDTH: f64 = 620.0;
/// The tag that reserves the live preview's space below a formula.
pub const LIVE_TAG: &str = "lemma-math-live";
/// The live preview card's CSS class (besides libadwaita's `card`).
pub const LIVE_CSS_CLASS: &str = "lemma-math-live";
/// Device pixels per bp at scale 1 with an 11 pt editor font: formulas a little larger than the
/// text around them (Computer Modern's x-height is smaller than a monospace font's).
const BASE_ZOOM: f64 = 1.7;
/// Space between the formula's last line and the live card, and around the card.
const LIVE_GAP: i32 = 6;
/// Documents whose preamble and definitions are remembered.
const DOC_INFOS: usize = 32;

// ----- the pipeline (one per process, created at the first hover) -----

/// What a render gave: the picture, or why there is none.
pub type Delivered = Rc<Result<Rc<Picture>, PreviewError>>;

/// A rendered formula as a texture.
#[derive(Debug)]
pub struct Picture {
    pub texture: gdk::Texture,
    /// Size in device pixels.
    pub width: u32,
    pub height: u32,
    /// Device pixels per logical pixel it was rendered for.
    pub device_scale: f64,
    /// An alpha mask (painted in the text colour), else colour.
    pub mask: bool,
}

impl Picture {
    fn new(image: lemma_preview::Image, device_scale: f64) -> Self {
        let (width, height, stride) = (image.width, image.height, image.stride());
        let mask = image.is_mask();
        let (format, bytes) = match image.pixels {
            lemma_preview::Pixels::Alpha(p) => (gdk::MemoryFormat::A8, p),
            lemma_preview::Pixels::Bgra(p) => (gdk::MemoryFormat::B8g8r8a8Premultiplied, p),
        };
        let texture = gdk::MemoryTexture::new(
            width as i32,
            height as i32,
            format,
            &glib::Bytes::from_owned(bytes),
            stride,
        );
        Self {
            texture: texture.upcast(),
            width,
            height,
            device_scale: device_scale.max(0.5),
            mask,
        }
    }

    /// Bytes of pixel data.
    pub fn byte_size(&self) -> usize {
        let per_pixel = if self.mask { 1 } else { 4 };
        self.width as usize * self.height as usize * per_pixel
    }

    /// The size shown, in logical pixels: the device size at the display's scale, shrunk to
    /// [`MAX_WIDTH`].
    pub fn logical_size(&self) -> (f64, f64) {
        let w = f64::from(self.width) / self.device_scale;
        let h = f64::from(self.height) / self.device_scale;
        let shrink = (MAX_WIDTH / w).min(1.0);
        (w * shrink, h * shrink)
    }
}

/// One formula to render, with its cache key.
struct Request {
    key: u64,
    job: Job,
    /// The root read from disk (its preamble hash is learnt from the render).
    disk_root: Option<PathBuf>,
    device_scale: f64,
}

/// Counters for tests and the performance report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Renders started (TeX runs, a format build included in the first).
    pub renders: u64,
    /// Requests answered from the cache.
    pub cache_hits: u64,
    pub cache_entries: usize,
    pub cache_bytes: usize,
    /// Formats built by this process.
    pub format_builds: u64,
    /// A render is running.
    pub running: bool,
    /// A request waits for the running render.
    pub queued: bool,
    /// Documents read whole for their preamble and definitions.
    pub doc_reads: u64,
}

struct Pipeline {
    previewer: Arc<Previewer>,
    /// A temporary cache directory removed with the window that made it (scripted runs).
    temp_dir: Option<PathBuf>,
    cache: RefCell<Lru<u64, Delivered>>,
    running: Cell<Option<u64>>,
    waiters: RefCell<Vec<(u64, async_channel::Sender<Delivered>)>>,
    queued: RefCell<Option<Request>>,
    /// The preamble hash of roots read from disk, from their last render.
    disk_hashes: RefCell<HashMap<PathBuf, u64>>,
    renders: Cell<u64>,
    hits: Cell<u64>,
    last: RefCell<Option<Outcome>>,
}

thread_local! {
    static PIPELINE: RefCell<Option<Rc<Pipeline>>> = const { RefCell::new(None) };
    static CACHE_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static ATTACHED: RefCell<Vec<Rc<Attached>>> = const { RefCell::new(Vec::new()) };
    static DOCS: RefCell<HashMap<PathBuf, Remembered>> = RefCell::new(HashMap::new());
    static DOC_READS: Cell<u64> = const { Cell::new(0) };
}

/// Uses `dir` for the formats from now on (`None`: the default choice, see the module docs),
/// dropping the pipeline and its cache, and the [`stats`]. For tests.
pub fn set_cache_dir(dir: Option<PathBuf>) {
    CACHE_DIR.with_borrow_mut(|d| *d = dir);
    PIPELINE.with_borrow_mut(|p| *p = None);
    DOC_READS.set(0);
}

/// True once the first hover over a formula created the pipeline.
pub fn is_loaded() -> bool {
    PIPELINE.with_borrow(Option::is_some)
}

/// The pipeline's counters (all zero before it exists), and the documents read for previews.
pub fn stats() -> Stats {
    let doc_reads = DOC_READS.get();
    PIPELINE.with_borrow(|p| {
        p.as_ref().map_or_else(
            || Stats {
                doc_reads,
                ..Stats::default()
            },
            |p| {
                let cache = p.cache.borrow();
                Stats {
                    renders: p.renders.get(),
                    cache_hits: p.hits.get(),
                    cache_entries: cache.len(),
                    cache_bytes: cache.bytes(),
                    format_builds: p.previewer.format_builds(),
                    running: p.running.get().is_some(),
                    queued: p.queued.borrow().is_some(),
                    doc_reads,
                }
            },
        )
    })
}

/// The last render's outcome (timings, route), for tests and the performance report.
pub fn last_outcome() -> Option<Outcome> {
    PIPELINE.with_borrow(|p| p.as_ref().and_then(|p| p.last.borrow().clone()))
}

/// Resolves the `rstex` binary for math previews according to `[build] compiler` and
/// `[build] rstex`. Returns `None` when `latexmk` is forced or `rstex` is not installed under
/// `auto`.
fn resolve_preview_rstex(cfg: &lemma_config::BuildCfg) -> Option<PathBuf> {
    match cfg.compiler {
        lemma_config::BuildCompiler::Latexmk => None,
        lemma_config::BuildCompiler::Auto => lemma_build::resolve_rstex(&cfg.rstex),
        lemma_config::BuildCompiler::Rstex => {
            Some(lemma_build::resolve_rstex(&cfg.rstex).unwrap_or_else(|| cfg.rstex.clone()))
        }
    }
}

/// The pipeline, created for `state`'s window on first use (and rebuilt if `[build] compiler`
/// or `[build] rstex` changed).
fn pipeline(state: &WindowState) -> Rc<Pipeline> {
    let desired_rstex = resolve_preview_rstex(&state.config.build);
    if let Some(p) = PIPELINE.with_borrow(Clone::clone) {
        if p.previewer.rstex == desired_rstex {
            return p;
        }
        PIPELINE.with_borrow_mut(|slot| *slot = None);
    }
    let (dir, temporary) = match CACHE_DIR.with_borrow(Clone::clone) {
        Some(dir) => (dir, false),
        None => match &state.paths {
            Some(paths) if !state.scripted => (paths.preview_cache_dir(), false),
            // A new private directory: a fixed name in /tmp could be made first by another
            // user, with formats TeX would then load. (In the user's own runtime directory
            // when none can be made.)
            _ => (
                crate::fsutil::private_temp_dir("lemma-preview-").unwrap_or_else(|e| {
                    tracing::warn!("math preview: no temporary directory: {e}");
                    glib::user_runtime_dir().join(format!("lemma-preview-{}", std::process::id()))
                }),
                true,
            ),
        },
    };
    let temp_dir = temporary.then(|| dir.clone());
    if temporary {
        // The temporary formats go with the window (and the pipeline that uses them), or with
        // the application when it quits without destroying the window (see `on_quit`; and
        // `fsutil::remove_at_exit`, should the directory outlive that too).
        crate::fsutil::remove_at_exit(&dir);
        let dir = dir.clone();
        state.window.connect_destroy(move |_| {
            if drop_temporary_pipeline(&dir) {
                let dir = dir.clone();
                // Off the main thread; a render still running finishes in it first.
                gio::spawn_blocking(move || {
                    let _ = std::fs::remove_dir_all(dir);
                });
            }
        });
    }
    on_quit(&state.app);
    tracing::debug!("math preview: formats in {}", dir.display());
    let p = Rc::new(Pipeline {
        previewer: Arc::new(Previewer::new(dir).with_rstex(desired_rstex)),
        temp_dir,
        cache: RefCell::new(Lru::new(64, CACHE_BYTES)),
        running: Cell::new(None),
        waiters: RefCell::new(Vec::new()),
        queued: RefCell::new(None),
        disk_hashes: RefCell::new(HashMap::new()),
        renders: Cell::new(0),
        hits: Cell::new(0),
        last: RefCell::new(None),
    });
    PIPELINE.with_borrow_mut(|slot| *slot = Some(p.clone()));
    p
}

/// What the application's end does (connected once): a quit ends the process without
/// destroying the windows. The TeX run going on is killed, or one that never ends by itself (a
/// macro that expands to itself) would go on without Lemma, using a whole processor; and the
/// temporary formats of a scripted run go (they used to stay in the temporary folder).
fn on_quit(app: &adw::Application) {
    thread_local! {
        static CONNECTED: Cell<bool> = const { Cell::new(false) };
    }
    if CONNECTED.replace(true) {
        return;
    }
    app.connect_shutdown(|_| {
        // A render the stop ends returns within milliseconds; nothing is written after it.
        if !lemma_preview::stop_all(Duration::from_secs(2)) {
            tracing::warn!("math preview: a render did not end at the quit");
        }
        let temporary = PIPELINE.with_borrow(|p| p.as_ref().and_then(|p| p.temp_dir.clone()));
        if let Some(dir) = temporary
            && drop_temporary_pipeline(&dir)
        {
            // Now: the process ends right after.
            let _ = std::fs::remove_dir_all(&dir);
        }
    });
}

/// Drops the pipeline when its formats are in the temporary directory `dir`; true if it did
/// (the directory is then the caller's to remove).
fn drop_temporary_pipeline(dir: &Path) -> bool {
    PIPELINE.with_borrow_mut(|p| {
        let ours = p
            .as_ref()
            .is_some_and(|p| p.temp_dir.as_deref() == Some(dir));
        if ours {
            *p = None;
        }
        ours
    })
}

impl Pipeline {
    fn lookup(&self, key: u64, bound: usize) -> Option<Delivered> {
        let mut cache = self.cache.borrow_mut();
        if cache.max_entries() != bound {
            cache.set_bounds(bound, CACHE_BYTES);
        }
        let hit = cache.get(&key).cloned();
        if hit.is_some() {
            self.hits.set(self.hits.get() + 1);
        }
        hit
    }

    /// Resolves to the render of `request` (`None` when a newer request replaced it before it
    /// ran).
    fn request(self: &Rc<Self>, request: Request) -> async_channel::Receiver<Delivered> {
        let (tx, rx) = async_channel::bounded(1);
        self.waiters.borrow_mut().push((request.key, tx));
        match self.running.get() {
            Some(key) if key == request.key => {}
            Some(_) => {
                // Latest wins: the waiting request goes (its waiters get nothing).
                let old = self.queued.replace(Some(request));
                if let Some(old) = old {
                    let queued = self.queued.borrow().as_ref().map(|r| r.key);
                    if Some(old.key) != queued {
                        self.waiters.borrow_mut().retain(|(k, _)| *k != old.key);
                    }
                }
            }
            None => self.start(request),
        }
        rx
    }

    fn start(self: &Rc<Self>, request: Request) {
        self.running.set(Some(request.key));
        self.renders.set(self.renders.get() + 1);
        let previewer = self.previewer.clone();
        let job = request.job.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let outcome = gio::spawn_blocking(move || previewer.render(&job)).await;
            if let Some(p) = weak.upgrade() {
                p.finish(request, outcome.ok());
            }
        });
    }

    fn finish(self: &Rc<Self>, request: Request, outcome: Option<Outcome>) {
        self.running.set(None);
        let mut final_key = request.key;
        let delivered: Delivered = match outcome {
            Some(outcome) => {
                if let Some(root) = &request.disk_root {
                    self.disk_hashes
                        .borrow_mut()
                        .insert(root.clone(), outcome.preamble_hash);
                    final_key = cache_key(
                        outcome.preamble_hash,
                        &request.job.definitions,
                        &request.job.kind,
                        &request.job.formula,
                        request.job.scale,
                    );
                }
                match &outcome.result {
                    Ok(_) => tracing::debug!(
                        "math preview: rendered in {:?} (TeX {:?}, format {:?})",
                        outcome.total_time,
                        outcome.tex_time,
                        outcome.format_time
                    ),
                    Err(e) => tracing::debug!("math preview: {e}"),
                }
                let mut outcome = outcome;
                let result = std::mem::replace(
                    &mut outcome.result,
                    Err(PreviewError::Failed("shown".into())),
                );
                self.last.replace(Some(outcome));
                Rc::new(result.map(|image| Rc::new(Picture::new(image, request.device_scale))))
            }
            None => Rc::new(Err(PreviewError::Failed(
                "the preview stopped unexpectedly".into(),
            ))),
        };
        let cacheable = match &*delivered {
            Ok(_) => true,
            Err(e) => e.is_cacheable(),
        };
        if cacheable {
            let bytes = match &*delivered {
                Ok(p) => p.byte_size(),
                Err(_) => 256,
            };
            self.cache
                .borrow_mut()
                .insert(final_key, delivered.clone(), bytes);
        }
        self.deliver(&[request.key, final_key], &delivered);
        let next = self.queued.take();
        if let Some(next) = next {
            let cached = self.cache.borrow_mut().get(&next.key).cloned();
            match cached {
                Some(d) => self.deliver(&[next.key], &d),
                None => self.start(next),
            }
        }
    }

    fn deliver(&self, keys: &[u64], delivered: &Delivered) {
        let waiters: Vec<_> = {
            let mut all = self.waiters.borrow_mut();
            let (mine, rest): (Vec<_>, Vec<_>) = all.drain(..).partition(|(k, _)| keys.contains(k));
            *all = rest;
            mine
        };
        for (_, tx) in waiters {
            let _ = tx.try_send(delivered.clone());
        }
    }
}

// ----- finding the formula and its project -----

/// [`Lines`] over a document.
struct DocLines<'a>(&'a Document);

impl Lines for DocLines<'_> {
    fn line_count(&self) -> u32 {
        self.0.line_index().line_count()
    }

    fn line(&self, i: u32) -> Cow<'_, str> {
        Cow::Owned(self.0.line_text(i).unwrap_or_default())
    }
}

/// The formula at the document byte `offset` of `doc` (see `lemma_preview::find_formula`) and
/// its byte range; `None` outside math and `envs`, or while the document has no scanner states.
pub fn find_at(doc: &Document, offset: usize, envs: &[String]) -> Option<(Range<usize>, Formula)> {
    let states = doc.line_states.borrow();
    let states = states.as_ref()?;
    let (line, col) = doc.line_index().position(offset);
    let formula = find_formula(states, &DocLines(doc), Point::new(line, col), envs)?;
    let index = doc.line_index();
    let start = index.offset(formula.start.line, formula.start.col);
    let end = index.offset(formula.end.line, formula.end.col);
    Some((start..end, formula))
}

/// What a document gives a preview: its preamble (when it is a complete document) and the
/// definitions outside it.
struct DocInfo {
    preamble: Option<Arc<str>>,
    preamble_hash: u64,
    /// Definitions after `\begin{document}` (complete documents) or in the whole text.
    definitions: String,
    complete: bool,
}

/// A document's [`DocInfo`], for a version of its text.
struct Remembered {
    /// The document read: one opened again is another document, whose versions start over.
    doc: Weak<Document>,
    version: u64,
    info: Rc<DocInfo>,
    /// Where an edit could change `info`: an edit that cannot moves `version` on
    /// ([`follow_edit`]), so typing does not read the whole text again.
    watch: EditWatch,
}

impl Remembered {
    /// True when this was read from `doc` (the weak reference keeps its address from being
    /// reused).
    fn is_of(&self, doc: &Document) -> bool {
        std::ptr::eq(self.doc.as_ptr(), doc)
    }
}

fn doc_info(doc: &DocRef) -> Rc<DocInfo> {
    let version = doc.version();
    if let Some(info) = DOCS.with_borrow(|d| {
        d.get(doc.path())
            .filter(|r| r.is_of(doc) && r.version == version)
            .map(|r| r.info.clone())
    }) {
        return info;
    }
    DOC_READS.set(DOC_READS.get() + 1);
    let (info, watch) = doc.with_text(|text| {
        let (parts, watch) = doc_parts(text);
        let info = DocInfo {
            preamble: parts.preamble.map(Arc::from),
            preamble_hash: parts.preamble.map_or(0, preamble_hash),
            definitions: parts.definitions,
            complete: parts.preamble.is_some(),
        };
        (Rc::new(info), watch)
    });
    DOCS.with_borrow_mut(|d| {
        if d.len() >= DOC_INFOS {
            d.clear();
        }
        d.insert(
            doc.path().to_path_buf(),
            Remembered {
                doc: Rc::downgrade(doc),
                version,
                info: info.clone(),
                watch,
            },
        );
    });
    info
}

/// Runs before every change of an attached editor's document: when `doc`'s remembered
/// [`DocInfo`] is current and `edit` cannot change it (`EditWatch::keeps`: typing in the body,
/// outside definitions and environment names), it stays current for the text after the edit.
/// Any other edit leaves it to be computed again the next time it is needed.
fn follow_edit(doc: &Document, edit: &TextEdit) {
    DOCS.with_borrow_mut(|docs| {
        let Some(known) = docs
            .get_mut(doc.path())
            .filter(|r| r.is_of(doc) && r.version == doc.version())
        else {
            return;
        };
        // While GTK numbers lines differently (a lone `\r`), reading a line reads the whole
        // text: such an edit is not followed.
        if !doc.gtk_lines_match() {
            return;
        }
        let index = doc.line_index();
        let line = index.line_of(edit.range.start);
        let line_start = index.line_start(line);
        drop(index);
        let Some(text) = doc.line_text(line) else {
            return;
        };
        if known
            .watch
            .keeps(&text, line_start, edit.range.clone(), &edit.text)
        {
            known.version = doc.version() + 1;
            known.watch.follow(edit.range.clone(), edit.text.len());
        }
    });
}

/// Parses `% !TEX` magic comments and `\documentclass[...]{subfiles}` from the first lines of
/// `doc` without copying the whole buffer.
pub(crate) fn parse_doc_magic(doc: &Document) -> lemma_syntax::Magic {
    const MAGIC_SCAN_LINES: u32 = 64;
    if let Some(buffer) = doc.buffer()
        && doc.gtk_lines_match()
    {
        let end = buffer
            .iter_at_line(MAGIC_SCAN_LINES as i32)
            .unwrap_or_else(|| buffer.end_iter());
        let prefix = buffer.slice(&buffer.start_iter(), &end, true);
        return lemma_syntax::parse_magic(&prefix);
    }
    doc.with_text(|text| {
        let end = text
            .match_indices('\n')
            .nth(MAGIC_SCAN_LINES as usize - 1)
            .map_or(text.len(), |(i, _)| i + 1);
        lemma_syntax::parse_magic(&text[..end])
    })
}

/// The root document of `doc` (see the module docs), or `None`: its `% !TEX root` or subfiles
/// parent, else itself when it is a complete document, else a root of the project index that
/// includes it, else the last build's root when `doc` is in its directory.
pub fn root_for(state: &WindowState, doc: &DocRef) -> Option<PathBuf> {
    let path = doc.path();
    let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    let index = state.workspace.index.borrow();
    let indexed = index.files.get(path);
    let magic = match indexed {
        Some(file) => file.magic.clone(),
        None => parse_doc_magic(doc),
    };
    if let Some(root) = magic.root.or(magic.subfiles_parent) {
        return Some(tex_path(&dir, &root));
    }
    let complete = indexed.is_some_and(|f| f.has_documentclass && f.has_begin_document);
    if complete || doc_info(doc).complete {
        return Some(path.to_path_buf());
    }
    let mut roots: Vec<&PathBuf> = index
        .files
        .iter()
        .filter(|(p, f)| f.has_documentclass && f.has_begin_document && p.as_path() != path)
        .map(|(p, _)| p)
        .filter(|root| index.project_files(root).iter().any(|p| p == path))
        .collect();
    roots.sort();
    if let Some(root) = roots.first() {
        return Some((*root).clone());
    }
    drop(index);
    let built = state.build.get().and_then(|b| b.root())?;
    built
        .parent()
        .is_some_and(|d| path.starts_with(d))
        .then_some(built)
}

/// `name` (relative to `dir`, `.tex` implied) as a path.
fn tex_path(dir: &Path, name: &Path) -> PathBuf {
    let mut path = crate::workspace::normalize(&dir.join(name));
    if path.extension().is_none_or(|e| e != "tex") && !path.is_file() {
        let mut s = path.into_os_string();
        s.push(".tex");
        path = PathBuf::from(s);
    }
    path
}

/// Device pixels per bp for `editor`: [`BASE_ZOOM`] scaled by the editor font's size (11 pt is
/// 1) and the display's scale; the second value is the display's scale.
fn scale_for(state: &WindowState, editor: &Editor) -> (f64, f64) {
    let desc = pango::FontDescription::from_string(&state.config.editor.font);
    let size = f64::from(desc.size()) / f64::from(pango::SCALE);
    let points = match size {
        s if s <= 0.0 => 11.0,
        s if desc.is_size_absolute() => s * 0.75,
        s => s,
    };
    let device = editor
        .view()
        .native()
        .and_then(|n| n.surface())
        .map_or_else(|| f64::from(editor.view().scale_factor()), |s| s.scale())
        .max(1.0);
    let zoom = (BASE_ZOOM * points / 11.0).clamp(1.0, 4.0);
    (zoom * device, device)
}

/// The render request for `formula` in `editor`'s document.
fn request_for(
    state: &WindowState,
    editor: &Editor,
    pipeline: &Pipeline,
    formula: &Formula,
) -> Request {
    request_for_doc(state, editor.document(), editor, pipeline, formula)
}

// ----- the hover -----

fn provide(
    state: &Weak<WindowState>,
    editor: &Weak<Editor>,
    ctx: &HoverCtx,
) -> Option<HoverContent> {
    let state = state.upgrade()?;
    let editor = editor.upgrade()?;
    if !state.config.preview.math_hover {
        return None;
    }
    let (range, formula) = find_at(&ctx.document, ctx.offset, &state.config.preview.envs)?;
    ctx.set_range(range);
    let pipeline = pipeline(&state);
    let request = request_for(&state, &editor, &pipeline, &formula);
    let bound = state.config.preview.cache as usize;
    if let Some(delivered) = pipeline.lookup(request.key, bound) {
        return Some(HoverContent::Widget(content_widget(&delivered, &formula)));
    }
    let rx = pipeline.request(request);
    Some(HoverContent::pending(async move {
        let delivered = rx.recv().await.ok()?;
        Some(HoverContent::Widget(content_widget(&delivered, &formula)))
    }))
}

/// The popover content for a render: the picture (with compact Copy PNG button), or the error.
fn content_widget(delivered: &Delivered, formula: &Formula) -> gtk::Widget {
    match &**delivered {
        Ok(picture) => {
            let widget = FormulaPicture::with_copy_button(picture.clone(), &formula.text);
            widget.set_margin_top(4);
            widget.set_margin_bottom(4);
            widget.set_margin_start(4);
            widget.set_margin_end(4);
            widget.upcast()
        }
        Err(error) => error_widget(error).upcast(),
    }
}

/// Asynchronously renders an equation reference for `labels::hovers` when no PDF crop is
/// available (dirty or unbuilt buffer). Gated on `[preview] math_hover`; falls back silently to
/// `None` on any TeX error or missing TeX installation.
pub(crate) async fn render_equation(
    state: &Rc<WindowState>,
    path: &Path,
    lines: &[String],
    label_offset: Option<usize>,
) -> Option<FormulaPicture> {
    if !state.config.preview.math_hover {
        return None;
    }
    let formula = state
        .workspace
        .get(path)
        .and_then(|doc| {
            let offset = label_offset?;
            find_at(&doc, offset, &state.config.preview.envs).map(|(_, f)| f)
        })
        .or_else(|| {
            let text = lines.join("\n");
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let complete = (trimmed.starts_with("\\begin{") && trimmed.contains("\\end{"))
                || (trimmed.starts_with("\\[") && trimmed.ends_with("\\]"))
                || (trimmed.starts_with("$$") && trimmed.ends_with("$$"));
            if !complete {
                return None;
            }
            let env = trimmed
                .strip_prefix("\\begin{")
                .and_then(|rest| rest.split_once('}'))
                .map(|(name, _)| name.trim().to_owned());
            Some(Formula {
                kind: lemma_preview::FormulaKind::Display,
                text: trimmed.to_owned(),
                start: Point::new(0, 0),
                end: Point::new(0, 0),
                env,
            })
        })?;
    let editor = state.active_editor()?;
    let pipeline = pipeline(state);
    let request = match state.workspace.get(path) {
        Some(doc) => request_for_doc(state, &doc, &editor, &pipeline, &formula),
        None => request_for_path(state, path, &editor, &pipeline, &formula),
    };
    let bound = state.config.preview.cache as usize;
    let delivered = match pipeline.lookup(request.key, bound) {
        Some(d) => d,
        None => pipeline.request(request).recv().await.ok()?,
    };
    match &*delivered {
        Ok(picture) => Some(FormulaPicture::new(picture.clone(), &formula.text)),
        Err(_) => None,
    }
}

/// Like [`request_for`], for a specific open `doc` (using `scale_editor` for font/display scale).
fn request_for_doc(
    state: &WindowState,
    doc: &DocRef,
    scale_editor: &Editor,
    pipeline: &Pipeline,
    formula: &Formula,
) -> Request {
    let own = doc_info(doc);
    let dir = doc.path().parent().unwrap_or(Path::new("/")).to_path_buf();
    let root = root_for(state, doc);
    let (scale, device_scale) = scale_for(state, scale_editor);
    let mut defs = String::new();
    let mut disk_root = None;
    let (source, hash) = match &root {
        Some(root) if root.as_path() == doc.path() && own.complete => {
            defs.push_str(&own.definitions);
            (
                PreambleSource::Text(own.preamble.clone().expect("a complete document")),
                own.preamble_hash,
            )
        }
        Some(root) => {
            let open = state.workspace.get(root);
            let info = open.as_ref().map(doc_info);
            match info.filter(|i| i.complete) {
                Some(info) => {
                    defs.push_str(&info.definitions);
                    defs.push_str(&own.definitions);
                    (
                        PreambleSource::Text(info.preamble.clone().expect("complete")),
                        info.preamble_hash,
                    )
                }
                None if open.is_none() => {
                    defs.push_str(&own.definitions);
                    disk_root = Some(root.clone());
                    let hash = pipeline
                        .disk_hashes
                        .borrow()
                        .get(root)
                        .copied()
                        .unwrap_or_else(|| {
                            lemma_core::fnv1a64(&[
                                b"unread root",
                                root.as_os_str().as_encoded_bytes(),
                            ])
                        });
                    (PreambleSource::Root, hash)
                }
                None => {
                    defs.push_str(&own.definitions);
                    (PreambleSource::Default, preamble_hash(DEFAULT_PREAMBLE))
                }
            }
        }
        None => {
            defs.push_str(&own.definitions);
            (PreambleSource::Default, preamble_hash(DEFAULT_PREAMBLE))
        }
    };
    let job = Job {
        root: if matches!(source, PreambleSource::Default) {
            None
        } else {
            root
        },
        dir,
        preamble: source,
        definitions: defs,
        kind: formula.kind.clone(),
        formula: formula.text.clone(),
        scale,
    };
    let key = cache_key(hash, &job.definitions, &job.kind, &job.formula, job.scale);
    Request {
        key,
        job,
        disk_root,
        device_scale,
    }
}

/// Like [`request_for_doc`], for a closed file at `path` (using the project's root preamble).
fn request_for_path(
    state: &WindowState,
    path: &Path,
    scale_editor: &Editor,
    pipeline: &Pipeline,
    formula: &Formula,
) -> Request {
    let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    let root = crate::labels::resolve::project_root(state, path);
    let (scale, device_scale) = scale_for(state, scale_editor);
    let mut defs = String::new();
    let mut disk_root = None;
    let open = state.workspace.get(&root);
    let info = open.as_ref().map(doc_info);
    let (source, hash) = match info.filter(|i| i.complete) {
        Some(info) => {
            defs.push_str(&info.definitions);
            (
                PreambleSource::Text(info.preamble.clone().expect("complete")),
                info.preamble_hash,
            )
        }
        None if open.is_none() => {
            disk_root = Some(root.clone());
            let hash = pipeline
                .disk_hashes
                .borrow()
                .get(&root)
                .copied()
                .unwrap_or_else(|| {
                    lemma_core::fnv1a64(&[b"unread root", root.as_os_str().as_encoded_bytes()])
                });
            (PreambleSource::Root, hash)
        }
        None => (PreambleSource::Default, preamble_hash(DEFAULT_PREAMBLE)),
    };
    let job = Job {
        root: if matches!(source, PreambleSource::Default) {
            None
        } else {
            Some(root)
        },
        dir,
        preamble: source,
        definitions: defs,
        kind: formula.kind.clone(),
        formula: formula.text.clone(),
        scale,
    };
    let key = cache_key(hash, &job.definitions, &job.kind, &job.formula, job.scale);
    Request {
        key,
        job,
        disk_root,
        device_scale,
    }
}

/// A short error: an icon and a title, the message, and TeX's context in monospace.
fn error_widget(error: &PreviewError) -> gtk::Box {
    let (title, message, context) = match error {
        PreviewError::Tex {
            message,
            context,
            line,
        } => (
            match line {
                Some(line) if *line > 1 => format!("TeX error on line {line} of the formula"),
                _ => "TeX error".to_owned(),
            },
            message.clone(),
            context.clone(),
        ),
        PreviewError::Timeout(_) => ("Preview timed out".to_owned(), error.to_string(), None),
        PreviewError::Missing(_) => ("Cannot run TeX".to_owned(), error.to_string(), None),
        PreviewError::Failed(_) => ("No preview".to_owned(), error.to_string(), None),
    };
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .margin_top(2)
        .margin_bottom(2)
        .margin_start(2)
        .margin_end(2)
        .can_focus(false)
        .build();
    column.add_css_class("lemma-math-error");
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    icon.add_css_class("warning");
    header.append(&icon);
    let heading = gtk::Label::builder().label(&title).xalign(0.0).build();
    heading.add_css_class("heading");
    header.append(&heading);
    column.append(&header);
    let label = |text: &str| {
        gtk::Label::builder()
            .label(text)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .max_width_chars(60)
            .xalign(0.0)
            .can_focus(false)
            .build()
    };
    column.append(&label(&message));
    if let Some(context) = context.filter(|c| !c.is_empty()) {
        let code = label(&context);
        code.add_css_class("monospace");
        code.add_css_class("dim-label");
        column.append(&code);
    }
    column
}

// ----- the formula widget -----

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct FormulaPicture {
        pub picture: RefCell<Option<Rc<Picture>>>,
        pub copy_button: RefCell<Option<gtk::Button>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FormulaPicture {
        const NAME: &'static str = "LemmaFormulaPicture";
        type Type = super::FormulaPicture;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("lemma-formula");
            klass.set_accessible_role(gtk::AccessibleRole::Img);
        }
    }

    impl ObjectImpl for FormulaPicture {
        fn dispose(&self) {
            if let Some(btn) = self.copy_button.borrow_mut().take() {
                btn.unparent();
            }
        }
    }

    impl WidgetImpl for FormulaPicture {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::ConstantSize
        }

        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let (w, h) = self
                .picture
                .borrow()
                .as_ref()
                .map_or((0.0, 0.0), |p| p.logical_size());
            let mut size = match orientation {
                gtk::Orientation::Horizontal => w,
                _ => h,
            }
            .ceil() as i32;
            if let Some(btn) = self.copy_button.borrow().as_ref() {
                let (_, bsize, _, _) = btn.measure(orientation, -1);
                match orientation {
                    gtk::Orientation::Horizontal => size += COPY_GAP + bsize,
                    _ => size = size.max(bsize),
                }
            }
            (size, size, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            if let Some(btn) = self.copy_button.borrow().as_ref() {
                let (_, bw, _, _) = btn.measure(gtk::Orientation::Horizontal, -1);
                let (_, bh, _, _) = btn.measure(gtk::Orientation::Vertical, bw);
                let bw = bw.min(width);
                let bh = bh.min(height);
                let alloc = gtk::Allocation::new((width - bw).max(0), 0, bw, bh);
                btn.size_allocate(&alloc, -1);
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let Some(picture) = self.picture.borrow().clone() else {
                return;
            };
            let widget = self.obj();
            let (w, h) = picture.logical_size();
            let avail_w = match self.copy_button.borrow().as_ref() {
                Some(btn) => (widget.width() - btn.width() - COPY_GAP).max(0),
                None => widget.width(),
            };
            // Centred in the formula area (the widget may be given more than it asked for).
            let x = ((f64::from(avail_w) - w) / 2.0).max(0.0).round();
            let y = ((f64::from(widget.height()) - h) / 2.0).max(0.0).round();
            let rect = graphene::Rect::new(x as f32, y as f32, w as f32, h as f32);
            let color = widget.color();
            if picture.mask {
                snapshot.push_mask(gsk::MaskMode::Alpha);
                snapshot.append_texture(&picture.texture, &rect);
                snapshot.pop();
                snapshot.append_color(&color, &rect);
                snapshot.pop();
            } else {
                let dark = crate::editor::rgba_luminance(&color) > 0.5;
                if dark {
                    let (matrix, offset) = dark_transform();
                    snapshot.push_color_matrix(
                        &graphene::Matrix::from_float(matrix),
                        &graphene::Vec4::from_float(offset),
                    );
                }
                snapshot.append_texture(&picture.texture, &rect);
                if dark {
                    snapshot.pop();
                }
            }
            if let Some(btn) = self.copy_button.borrow().as_ref() {
                widget.snapshot_child(btn, snapshot);
            }
        }
    }
}

glib::wrapper! {
    /// A rendered formula (see the module docs).
    pub struct FormulaPicture(ObjectSubclass<imp::FormulaPicture>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl FormulaPicture {
    /// Shows `picture`; `source` (the formula's TeX) is its accessible description.
    pub fn new(picture: Rc<Picture>, source: &str) -> Self {
        let widget: Self = glib::Object::builder()
            .property("can-focus", false)
            .property("focusable", false)
            .build();
        widget.update_property(&[gtk::accessible::Property::Label(source)]);
        widget.imp().picture.replace(Some(picture));
        widget.queue_resize();
        widget
    }

    /// Like [`FormulaPicture::new`], with a compact non-focusable "Copy PNG" icon button at the
    /// top-right (for hover popovers).
    fn with_copy_button(picture: Rc<Picture>, source: &str) -> Self {
        let widget = Self::new(picture.clone(), source);
        let btn = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text("Copy formula as PNG")
            .can_focus(false)
            .focusable(false)
            .focus_on_click(false)
            .css_classes(["flat", "circular"])
            .build();
        btn.update_property(&[gtk::accessible::Property::Label("Copy formula as PNG")]);
        let texture = picture.texture.clone();
        btn.connect_clicked(move |btn| {
            let png = texture.save_to_png_bytes();
            let provider = gdk::ContentProvider::for_bytes("image/png", &png);
            let _ = btn.clipboard().set_content(Some(&provider));
        });
        btn.set_parent(&widget);
        widget.imp().copy_button.replace(Some(btn));
        widget.queue_resize();
        widget
    }

    /// The picture shown.
    pub fn picture(&self) -> Option<Rc<Picture>> {
        self.imp().picture.borrow().clone()
    }
}

/// CSS `invert(1) hue-rotate(180deg)` as `push_color_matrix` arguments (GTK computes
/// `transpose(matrix) · pixel + offset` on unpremultiplied RGBA): light and dark swap, hues stay.
fn dark_transform() -> ([f32; 16], [f32; 4]) {
    let mut m = [0.0f32; 16];
    for (i, row) in lemma_pdf::dark::HUE_180.iter().enumerate() {
        for (j, v) in row.iter().enumerate() {
            // transpose(m)[i][j] = m[j][i] = −HUE_180[i][j]
            m[j * 4 + i] = -v;
        }
    }
    m[15] = 1.0;
    (m, [1.0, 1.0, 1.0, 0.0])
}

// ----- per-editor state -----

struct Attached {
    view: glib::WeakRef<TexView>,
    editor: Weak<Editor>,
    state: Weak<WindowState>,
    provider: Cell<Option<ProviderId>>,
    /// The document's edits, for [`follow_edit`].
    edits: Cell<Option<ObserverId>>,
    live: RefCell<Option<Rc<Live>>>,
    /// The live card's widgets, created on its first use and kept (hidden) for the view's
    /// lifetime: GTK 4.22 cannot take an overlay back out of a text view
    /// (`gtk_text_view_remove` only knows anchored children), so the card is reused, never
    /// added twice, and goes with the view.
    card: Rc<RefCell<Option<CardWidgets>>>,
}

/// The widgets of a live card.
#[derive(Clone)]
struct CardWidgets {
    frame: gtk::Box,
    picture: gtk::Box,
    error_row: gtk::Box,
    error: gtk::Label,
    updating: gtk::Label,
}

fn attached(view: &TexView) -> Option<Rc<Attached>> {
    ATTACHED.with_borrow(|all| {
        all.iter()
            .find(|a| a.view.upgrade().as_ref() == Some(view))
            .cloned()
    })
}

/// Called once per window after the M2 install hooks: registers `win.toggle-live-preview` and
/// follows `[preview] math_hover` (the provider is registered only while it is on) and
/// `[preview] live` (the live preview's signals are connected only while it is on). Nothing else
/// happens before the first hover.
pub fn install(state: &Rc<WindowState>) {
    let toggle = gio::SimpleAction::new_stateful(
        "toggle-live-preview",
        None,
        &state.config.preview.live.to_variant(),
    );
    let weak = Rc::downgrade(state);
    toggle.connect_change_state(move |action, value| {
        let Some(on) = value.and_then(bool::from_variant) else {
            return;
        };
        action.set_state(&on.to_variant());
        let Some(state) = weak.upgrade() else {
            return;
        };
        let saved = state.edit_config_file(|text| {
            lemma_config::set_value(text, "preview", "live", lemma_config::ConfigValue::Bool(on))
        });
        if let Err(e) = saved {
            tracing::info!("preview.live not saved: {e}");
            let mut config = (*state.config.get()).clone();
            config.preview.live = on;
            state.set_config(Rc::new(config));
        }
    });
    let toggle_ref = toggle.clone();
    state.window.add_action(&toggle);
    crate::app::describe_action(
        "win.toggle-live-preview",
        "Toggle Live Math Preview",
        crate::app::ShortcutGroup::Editing,
        None,
    );
    state.connect_config_changed(move |state, file| {
        if file != ConfigFile::Config {
            return;
        }
        let on = state.config.preview.live;
        if toggle_ref.state().as_ref().and_then(bool::from_variant) != Some(on) {
            toggle_ref.set_state(&on.to_variant());
        }
        for editor in state.editors() {
            if let Some(a) = attached(editor.view()) {
                sync_provider(state, &editor, &a);
                sync_live(state, &a);
            }
        }
    });
    if let Some(build) = state.build.get() {
        build.connect_finished(|_| {
            // A build may follow external edits to a closed root file; drop cached disk preamble
            // hashes so the next hover re-reads it off-thread if its preamble changed.
            PIPELINE.with_borrow(|p| {
                if let Some(p) = p {
                    p.disk_hashes.borrow_mut().clear();
                }
            });
        });
    }
}

/// Called for every new editor tab of a LaTeX document: the hover provider (while `[preview]
/// math_hover`) and the live preview (while `[preview] live`).
pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    if !super::completion::is_latex(editor.document().path()) || attached(editor.view()).is_some() {
        return;
    }
    let edits = editor
        .document()
        .connect_edit(|doc, edit, _| follow_edit(doc, edit));
    let a = Rc::new(Attached {
        view: editor.view().downgrade(),
        editor: Rc::downgrade(editor),
        state: Rc::downgrade(state),
        provider: Cell::new(None),
        edits: Cell::new(Some(edits)),
        live: RefCell::new(None),
        card: Rc::default(),
    });
    ATTACHED.with_borrow_mut(|all| {
        all.retain(|a| a.view.upgrade().is_some());
        all.push(a.clone());
    });
    sync_provider(state, editor, &a);
    sync_live(state, &a);
}

/// Registers or unregisters `a`'s hover provider as `[preview] math_hover` says.
fn sync_provider(state: &Rc<WindowState>, editor: &Rc<Editor>, a: &Attached) {
    let on = state.config.preview.math_hover;
    match a.provider.get() {
        Some(id) if !on => {
            hover::unregister(editor.view(), id);
            a.provider.set(None);
        }
        None if on => {
            let (ws, we) = (Rc::downgrade(state), Rc::downgrade(editor));
            let id = hover::register(editor.view(), hover::PRIORITY_MATH, move |ctx| {
                provide(&ws, &we, ctx)
            });
            a.provider.set(id);
        }
        _ => {}
    }
}

/// Called when an editor tab closes (before the hover registry goes).
pub fn detach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let closed_path = editor.document().path().to_path_buf();
    DOCS.with_borrow_mut(|docs| {
        docs.remove(&closed_path);
    });
    PIPELINE.with_borrow(|p| {
        if let Some(p) = p {
            p.disk_hashes.borrow_mut().remove(&closed_path);
        }
    });
    let Some(a) = attached(editor.view()) else {
        return;
    };
    ATTACHED.with_borrow_mut(|all| all.retain(|x| !Rc::ptr_eq(x, &a)));
    if let Some(id) = a.provider.take() {
        hover::unregister(editor.view(), id);
    }
    if let Some(id) = a.edits.take() {
        editor.document().disconnect(id);
    }
    if let Some(live) = a.live.take() {
        live.stop();
    }
}

// ----- the live preview -----

struct Live {
    editor: Weak<Editor>,
    state: Weak<WindowState>,
    /// The view's card widgets ([`Attached::card`]).
    widgets: Rc<RefCell<Option<CardWidgets>>>,
    timer: RefCell<Option<glib::SourceId>>,
    /// Shows the subtle "Updating…" caption after [`UPDATING_DELAY`] during an uncached render.
    updating_timer: RefCell<Option<glib::SourceId>>,
    /// Deadline for the pending debounce timer so rapid cursor moves avoid GLib timer churn.
    deadline: Cell<Option<Instant>>,
    signals: RefCell<Vec<(glib::Object, glib::SignalHandlerId)>>,
    /// The Vim context whose mode notifications are connected.
    vim: RefCell<Option<(sourceview5::VimIMContext, glib::SignalHandlerId)>>,
    card: RefCell<Option<LiveCard>>,
    /// Incremented by every new request and by hiding: an older result is dropped.
    generation: Cell<u64>,
}

/// The card below a formula.
struct LiveCard {
    frame: gtk::Box,
    picture: gtk::Box,
    error_row: gtk::Box,
    error: gtk::Label,
    updating: gtk::Label,
    /// Reserves the space (in the buffer's tag table while the live preview is on).
    tag: gtk::TextTag,
    /// The formula's start and end (marks follow edits).
    start: gtk::TextMark,
    end: gtk::TextMark,
    /// The line holding the reserved space.
    line: Cell<i32>,
}

/// The live card of `editor` while it is shown (tests).
pub fn live_card(editor: &Editor) -> Option<gtk::Widget> {
    let a = attached(editor.view())?;
    let live = a.live.borrow().clone()?;
    let card = live.card.borrow();
    let card = card.as_ref()?;
    card.frame.is_visible().then(|| card.frame.clone().upcast())
}

/// The picture shown in `editor`'s live card, and its error text (empty when it compiled).
pub fn live_content(editor: &Editor) -> Option<(Option<FormulaPicture>, String)> {
    let a = attached(editor.view())?;
    let live = a.live.borrow().clone()?;
    let card = live.card.borrow();
    let card = card.as_ref()?;
    let picture = card
        .picture
        .first_child()
        .and_then(|w| w.downcast::<FormulaPicture>().ok());
    let error = if card.error.is_visible() {
        card.error.text().to_string()
    } else {
        String::new()
    };
    Some((picture, error))
}

/// The 0-based line whose `pixels-below-lines` holds the live card, and the space reserved.
pub fn live_reserved(editor: &Editor) -> Option<(i32, i32)> {
    let a = attached(editor.view())?;
    let live = a.live.borrow().clone()?;
    let card = live.card.borrow();
    let card = card.as_ref()?;
    card.frame
        .is_visible()
        .then(|| (card.line.get(), card.tag.pixels_below_lines()))
}

/// Connects or disconnects `a`'s live preview as `[preview] live` says.
fn sync_live(state: &Rc<WindowState>, a: &Rc<Attached>) {
    let on = state.config.preview.live;
    let running = a.live.borrow().is_some();
    if on == running {
        return;
    }
    if !on {
        if let Some(live) = a.live.take() {
            live.stop();
        }
        return;
    }
    let Some(editor) = a.editor.upgrade() else {
        return;
    };
    let live = Rc::new(Live {
        editor: Rc::downgrade(&editor),
        state: a.state.clone(),
        widgets: a.card.clone(),
        timer: RefCell::new(None),
        updating_timer: RefCell::new(None),
        deadline: Cell::new(None),
        signals: RefCell::new(Vec::new()),
        vim: RefCell::new(None),
        card: RefCell::new(None),
        generation: Cell::new(0),
    });
    let buffer = editor.buffer().clone();
    let weak = Rc::downgrade(&live);
    let changed = buffer.connect_changed(move |_| {
        if let Some(live) = weak.upgrade() {
            live.place();
            live.schedule();
        }
    });
    let weak = Rc::downgrade(&live);
    let moved = buffer.connect_cursor_position_notify(move |_| {
        if let Some(live) = weak.upgrade() {
            if !live.cursor_inside() {
                live.hide();
            }
            live.schedule();
        }
    });
    live.signals.replace(vec![
        (buffer.clone().upcast(), changed),
        (buffer.upcast(), moved),
    ]);
    live.schedule();
    a.live.replace(Some(live));
}

impl Live {
    /// Sets the debounce deadline to [`LIVE_DELAY`] from now, arming a single GLib timer if none
    /// is pending so rapid cursor moves create zero timer churn.
    fn schedule(self: &Rc<Self>) {
        self.watch_vim();
        self.deadline.set(Some(Instant::now() + LIVE_DELAY));
        if self.timer.borrow().is_none() {
            self.arm_timer(LIVE_DELAY);
        }
    }

    fn arm_timer(self: &Rc<Self>, delay: Duration) {
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(delay, move || {
            if let Some(live) = weak.upgrade() {
                live.on_timer();
            }
        });
        self.timer.replace(Some(timer));
    }

    fn on_timer(self: &Rc<Self>) {
        self.timer.take();
        let Some(deadline) = self.deadline.get() else {
            return;
        };
        let now = Instant::now();
        if now < deadline {
            self.arm_timer((deadline - now).max(Duration::from_millis(1)));
            return;
        }
        self.deadline.set(None);
        self.update();
    }

    /// Follows Vim's mode (leaving insert mode hides the card at once).
    fn watch_vim(self: &Rc<Self>) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let im = editor.vim();
        let same = match (&*self.vim.borrow(), &im) {
            (Some((old, _)), Some(new)) => old == new,
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        if let Some((old, id)) = self.vim.take() {
            old.disconnect(id);
        }
        if let Some(im) = im {
            let weak = Rc::downgrade(self);
            let id = im.connect_command_bar_text_notify(move |_| {
                if let Some(live) = weak.upgrade() {
                    if !live.insert_mode() {
                        live.hide();
                    } else {
                        live.schedule();
                    }
                }
            });
            self.vim.replace(Some((im, id)));
        }
    }

    fn insert_mode(&self) -> bool {
        self.editor.upgrade().is_some_and(|e| {
            e.vim_status()
                .is_none_or(|s| matches!(s.mode, VimMode::Insert | VimMode::Replace))
        })
    }

    /// The formula at the cursor (inline, display or a preview environment), with its byte range.
    fn formula_at_cursor(&self) -> Option<(Range<usize>, Formula)> {
        let (editor, state) = (self.editor.upgrade()?, self.state.upgrade()?);
        let doc = editor.document();
        let cursor = editor.cursor_offset();
        let found = find_at(doc, cursor, &state.config.preview.envs).or_else(|| {
            find_at(
                doc,
                hover::char_before(&editor, cursor)?,
                &state.config.preview.envs,
            )
        })?;
        Some(found)
    }

    /// True while the cursor is inside the formula the card shows.
    fn cursor_inside(&self) -> bool {
        let Some(editor) = self.editor.upgrade() else {
            return false;
        };
        let card = self.card.borrow();
        let Some(card) = card.as_ref().filter(|c| c.frame.is_visible()) else {
            return true;
        };
        let buffer = editor.buffer();
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        let (start, end) = (
            buffer.iter_at_mark(&card.start),
            buffer.iter_at_mark(&card.end),
        );
        start <= cursor && cursor <= end
    }

    /// The timer fired: render the formula at the cursor, or hide.
    fn update(self: &Rc<Self>) {
        let (Some(editor), Some(state)) = (self.editor.upgrade(), self.state.upgrade()) else {
            return;
        };
        if !state.config.preview.live || !self.insert_mode() || !editor.view().is_mapped() {
            self.hide();
            return;
        }
        let Some((range, formula)) = self.formula_at_cursor() else {
            self.hide();
            return;
        };
        let pipeline = pipeline(&state);
        let request = request_for(&state, &editor, &pipeline, &formula);
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        let bound = state.config.preview.cache as usize;
        if let Some(delivered) = pipeline.lookup(request.key, bound) {
            self.show(&range, &formula, &delivered);
            return;
        }
        self.clear_updating();
        let weak_timer = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(UPDATING_DELAY, move || {
            if let Some(live) = weak_timer.upgrade() {
                live.updating_timer.take();
                if live.generation.get() != generation {
                    return;
                }
                let shown = {
                    let card = live.card.borrow();
                    if let Some(card) = card.as_ref().filter(|c| c.frame.is_visible()) {
                        card.updating.set_visible(true);
                        true
                    } else {
                        false
                    }
                };
                if shown {
                    live.place();
                }
            }
        });
        self.updating_timer.replace(Some(timer));
        let rx = pipeline.request(request);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(delivered) = rx.recv().await else {
                return;
            };
            let Some(live) = weak.upgrade() else {
                return;
            };
            if live.generation.get() != generation {
                return;
            }
            live.clear_updating();
            // Still the formula at the cursor?
            match live.formula_at_cursor() {
                Some((now, f)) if now.start == range.start && f.text == formula.text => {
                    live.show(&now, &f, &delivered);
                }
                Some(_) => {}
                None => live.hide(),
            }
        });
    }

    fn clear_updating(&self) {
        if let Some(id) = self.updating_timer.take() {
            id.remove();
        }
        if let Some(card) = self.card.borrow().as_ref()
            && card.updating.is_visible()
        {
            card.updating.set_visible(false);
        }
    }

    /// Shows `delivered` in the card below the formula at `range`.
    fn show(&self, range: &Range<usize>, formula: &Formula, delivered: &Delivered) {
        self.clear_updating();
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let view = editor.view();
        let buffer = editor.buffer();
        let (Some(start), Some(end)) = (editor.iter_near(range.start), editor.iter_near(range.end))
        else {
            return;
        };
        if self.card.borrow().is_none() {
            let existing = self.widgets.borrow().clone();
            let widgets = existing.unwrap_or_else(|| {
                let w = card_widgets();
                view.add_overlay(&w.frame, 0, 0);
                self.widgets.replace(Some(w.clone()));
                w
            });
            // Nothing of an earlier live session.
            while let Some(child) = widgets.picture.first_child() {
                widgets.picture.remove(&child);
            }
            let tag = buffer.tag_table().lookup(LIVE_TAG).unwrap_or_else(|| {
                let tag = gtk::TextTag::new(Some(LIVE_TAG));
                buffer.tag_table().add(&tag);
                tag
            });
            self.card.replace(Some(LiveCard {
                frame: widgets.frame,
                picture: widgets.picture,
                error_row: widgets.error_row,
                error: widgets.error,
                updating: widgets.updating,
                tag,
                start: buffer.create_mark(None, &start, true),
                end: buffer.create_mark(None, &end, false),
                line: Cell::new(-1),
            }));
        }
        let card = self.card.borrow();
        let card = card.as_ref().expect("created above");
        // Clear any stale picture from a different formula (prevents cross-formula ghosting
        // while keeping dimmed-stale retention for edits inside the same formula).
        let same_formula = card.frame.is_visible() && buffer.iter_at_mark(&card.start) == start;
        if !same_formula {
            while let Some(child) = card.picture.first_child() {
                card.picture.remove(&child);
            }
        }
        buffer.move_mark(&card.start, &start);
        buffer.move_mark(&card.end, &end);
        match &**delivered {
            Ok(picture) => {
                while let Some(child) = card.picture.first_child() {
                    card.picture.remove(&child);
                }
                card.picture
                    .append(&FormulaPicture::new(picture.clone(), &formula.text));
                card.picture.set_opacity(1.0);
                card.picture.set_visible(true);
                card.error_row.set_visible(false);
                card.error.set_visible(false);
                card.frame.remove_css_class("has-error");
            }
            Err(e) => {
                let stale = card.picture.first_child().is_some();
                card.picture.set_visible(stale);
                card.picture.set_opacity(0.45);
                card.error.set_text(&e.to_string());
                card.error.set_visible(true);
                card.error_row.set_margin_top(if stale { 0 } else { 6 });
                card.error_row.set_visible(true);
                card.frame.add_css_class("has-error");
            }
        }
        card.frame.set_visible(true);
        self.place();
    }

    /// Reserves the card's height below the formula's last line and moves the card there.
    fn place(&self) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let card = self.card.borrow();
        let Some(card) = card.as_ref().filter(|c| c.frame.is_visible()) else {
            return;
        };
        let view = editor.view();
        let buffer = editor.buffer();
        let start = buffer.iter_at_mark(&card.start);
        let end = buffer.iter_at_mark(&card.end);
        let line = end.line();
        let (_, card_w, _, _) = card.frame.measure(gtk::Orientation::Horizontal, -1);
        let (_, natural, _, _) = card.frame.measure(gtk::Orientation::Vertical, -1);
        let reserved = natural + 2 * LIVE_GAP;
        if card.line.get() != line || card.tag.pixels_below_lines() != reserved {
            // Where it is (edits above the card move the tagged line), not over the whole text,
            // which GTK would lay out again.
            super::remove_tag_everywhere(buffer, &card.tag);
            let line_start = buffer.iter_at_line(line).unwrap_or(end);
            let mut line_end = line_start;
            if !line_end.ends_line() {
                line_end.forward_to_line_end();
            }
            line_end.forward_char();
            card.tag.set_pixels_below_lines(reserved);
            buffer.apply_tag(&card.tag, &line_start, &line_end);
            card.line.set(line);
        }
        // Below the text of the last display line of the formula, anchored to its start x.
        let mut last = end;
        if !last.ends_line() {
            last.forward_to_line_end();
        }
        let rect = view.iter_location(&last);
        let vis = view.visible_rect();
        let min_x = view.left_margin();
        let max_x = (vis.x() + vis.width() - card_w - view.right_margin()).max(min_x);
        let x = view.iter_location(&start).x().clamp(min_x, max_x);
        view.move_overlay(&card.frame, x, rect.y() + rect.height() + LIVE_GAP);
    }

    /// Hides the card, clears any cached formula picture, and frees its space.
    fn hide(&self) {
        self.deadline.set(None);
        self.generation.set(self.generation.get() + 1);
        self.clear_updating();
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let card = self.card.borrow();
        let Some(card) = card.as_ref() else {
            return;
        };
        while let Some(child) = card.picture.first_child() {
            card.picture.remove(&child);
        }
        card.error_row.set_visible(false);
        card.error.set_visible(false);
        card.frame.remove_css_class("has-error");
        if card.frame.is_visible() {
            card.frame.set_visible(false);
            super::remove_tag_everywhere(editor.buffer(), &card.tag);
            card.line.set(-1);
        }
    }

    /// Disconnects everything and removes the card, its tag and its marks.
    fn stop(&self) {
        self.deadline.set(None);
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        self.clear_updating();
        for (object, id) in self.signals.take() {
            object.disconnect(id);
        }
        if let Some((im, id)) = self.vim.take() {
            im.disconnect(id);
        }
        self.hide();
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        // The card's widgets stay (hidden) in the view; see `Attached::card`.
        if let Some(card) = self.card.take() {
            let buffer = editor.buffer();
            buffer.delete_mark(&card.start);
            buffer.delete_mark(&card.end);
            super::remove_spacing_tag(buffer, &card.tag);
        }
    }
}

/// A new live card: a libadwaita card holding the picture, with an error line under it.
fn card_widgets() -> CardWidgets {
    let frame = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .can_focus(false)
        .can_target(false)
        .visible(false)
        .build();
    frame.add_css_class("card");
    frame.add_css_class(LIVE_CSS_CLASS);
    let picture = gtk::Box::builder()
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(10)
        .margin_end(10)
        .build();
    picture.add_css_class("lemma-math-live-picture");
    let error_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(10)
        .margin_end(10)
        .visible(false)
        .build();
    let error_icon = gtk::Image::builder()
        .icon_name("dialog-warning-symbolic")
        .valign(gtk::Align::Start)
        .build();
    error_icon.add_css_class("warning");
    let error = gtk::Label::builder()
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .max_width_chars(70)
        .xalign(0.0)
        .visible(false)
        .build();
    error.add_css_class("caption");
    error.add_css_class("error");
    error_row.append(&error_icon);
    error_row.append(&error);
    let updating = gtk::Label::builder()
        .label("Updating…")
        .xalign(0.0)
        .margin_start(10)
        .margin_end(10)
        .margin_bottom(6)
        .visible(false)
        .build();
    updating.add_css_class("caption");
    updating.add_css_class("dim-label");
    frame.append(&picture);
    frame.append(&error_row);
    frame.append(&updating);
    CardWidgets {
        frame,
        picture,
        error_row,
        error,
        updating,
    }
}

// ----- the demo -----

/// `--demo math-preview` (run with FILE = a document with math, e.g. a copy of
/// `tests/fixtures/proj/chapters/yoneda.tex` in a copy of the project): shows the hover of the
/// formula containing `$LEMMA_DEMO_FORMULA` (else the first `tikzcd`, display or environment
/// math, else the first inline formula) and resolves once the rendered formula is shown.
pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    use crate::testmode::{wait_for_frames, wait_until};
    let editor = state
        .active_editor()
        .ok_or("--demo math-preview needs a document")?;
    let doc = editor.document().clone();
    wait_until(Duration::from_secs(20), "the scanner states", || {
        doc.has_line_states()
    })
    .await?;
    // The project index names the root a moment after the document opened.
    let started = Instant::now();
    while root_for(&state, &doc).is_none() && started.elapsed() < Duration::from_secs(5) {
        glib::timeout_future(Duration::from_millis(50)).await;
    }
    let text = doc.text();
    let envs = state.config.preview.envs.clone();
    let wanted = std::env::var("LEMMA_DEMO_FORMULA").ok();
    let candidates: Vec<String> = match wanted {
        Some(w) => vec![w],
        None => [
            "\\begin{tikzcd}",
            "\\[",
            "\\begin{align",
            "\\begin{equation",
            "$",
        ]
        .map(String::from)
        .to_vec(),
    };
    let mut found = None;
    'search: for needle in &candidates {
        for (at, _) in text.match_indices(needle.as_str()) {
            // Inside the formula: past the delimiter.
            let inside = (at + needle.len()).min(text.len());
            if let Some((range, formula)) = find_at(&doc, inside, &envs) {
                found = Some((inside, range, formula));
                break 'search;
            }
        }
    }
    let (offset, range, _) = found.ok_or("the document has no formula to preview")?;
    // The formula on screen, with room above it for the popover.
    let view = editor.view().clone();
    let iter = editor.iter_near(range.start).ok_or("no such place")?;
    view.scroll_to_iter(&mut iter.clone(), 0.0, true, 0.0, 0.62);
    editor.place_cursor_at(offset);
    view.grab_focus();
    wait_for_frames(&state.window, 2).await;
    // The first line of the formula with text after the delimiter: the popover points there.
    let point = (range.start..range.end)
        .find(|&o| {
            text.is_char_boundary(o)
                && !matches!(text.as_bytes()[o], b'\\' | b'[' | b'$' | b'\n' | b' ')
                && o > offset.saturating_sub(1)
        })
        .unwrap_or(offset);
    if !hover::show_at(&editor, point, Trigger::Pointer) {
        return Err("no hover at the formula".into());
    }
    wait_until(Duration::from_secs(60), "the rendered formula", || {
        hover::shown_widget(&view)
            .is_some_and(|w| w.is::<FormulaPicture>() || w.has_css_class("lemma-math-error"))
    })
    .await?;
    let shown = hover::shown_widget(&view).ok_or("the popover went away")?;
    if !shown.is::<FormulaPicture>() {
        let mut text = Vec::new();
        let mut child = shown.first_child();
        while let Some(c) = child {
            if let Some(label) = c.downcast_ref::<gtk::Label>() {
                text.push(label.text().to_string());
            }
            child = c.next_sibling();
        }
        return Err(format!("the preview failed: {}", text.join(" ")));
    }
    wait_for_frames(&state.window, 2).await;
    if let Some(o) = last_outcome() {
        println!(
            "math-preview: {:?} route={:?} format_built={} total={:?} tex={:?}",
            o.engine, o.route, o.format_built, o.total_time, o.tex_time
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dark_transform_swaps_black_and_white_and_keeps_hues() {
        let (m, o) = dark_transform();
        // pixel' = transpose(m) · pixel + o
        let apply = |c: [f32; 3]| -> [f32; 3] {
            let mut out = [0.0; 3];
            for (i, slot) in out.iter_mut().enumerate() {
                *slot = (0..3).map(|j| m[j * 4 + i] * c[j]).sum::<f32>() + o[i];
            }
            out
        };
        let close = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.01);
        assert!(close(apply([0.0, 0.0, 0.0]), [1.0, 1.0, 1.0]));
        assert!(close(apply([1.0, 1.0, 1.0]), [0.0, 0.0, 0.0]));
        let red = apply([0.8, 0.1, 0.1]);
        assert!(red[0] > red[1] && red[0] > red[2], "red stays red: {red:?}");
        assert_eq!(m[15], 1.0);
    }
}
