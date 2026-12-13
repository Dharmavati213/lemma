//! The math hover preview's TeX side (ARCHITECTURE §5 "Math hover preview").
//! GUI-free: it finds the formula at a point ([`find_formula`]), compiles it with the
//! document's preamble and macros, and turns the PDF into pixels ([`Image`]); the app
//! (`lemma-app/src/editor/math_preview.rs`) shows them through the hover registry.
//!
//! # Pipeline
//!
//! [`Previewer::render`] is blocking: the app calls it on its jobs thread, one job at a time.
//!
//! 1. **Preamble.** The root document's preamble (the text before `\begin{document}`; the live
//!    buffer when the app has it, else the file) or, for a document without a root,
//!    [`DEFAULT_PREAMBLE`]. Macros defined outside it (the root's body, the hovered chapter) come
//!    along as [`definitions`].
//! 2. **Format.** For pdfTeX documents, `mylatexformat` dumps the preamble into a format in
//!    `<cache dir>/<fnv(root) as 16 hex>/lemma.fmt`, rebuilt only when the preamble's hash, the
//!    pdfTeX binary or a project file the preamble reads (`\input{macros}`, a local `.sty`)
//!    changed. A preamble that cannot be dumped is remembered as such until it changes.
//! 3. **Render.** `pdflatex -fmt` compiles the formula ([`body`]) in a fresh directory next to
//!    the format, with a [`Previewer::timeout`] of 2 s. Documents for LuaTeX or XeTeX (fontspec,
//!    unicode-math, `% !TEX program`), and pdfTeX documents without a format, compile the whole
//!    preamble each time with their engine ([`Previewer::full_timeout`]).
//! 4. **Pixels.** poppler renders the page; the ink is cropped; black and grey ink becomes an
//!    alpha mask that the app paints in the current text colour (readable in dark mode); colour
//!    is kept as colour.
//!
//! A TeX error inside the formula is the result ([`PreviewError::Tex`], with the formula's own
//! line); errors before it (a definition that already exists, a package's begin-document hook)
//! are ignored when a page came out. Nothing here keeps a TeX process alive between renders,
//! and nothing runs before the first [`Previewer::render`]; the application ends the run going
//! on with [`stop_all`] when it quits. TeX never gets shell escape.
//!
//! The in-memory cache of rendered formulas is the app's ([`Lru`], keyed by [`cache_key`]).
//! Tests pass a temporary cache directory, never the user's.

mod body;
mod defs;
mod formula;
mod lru;
mod parts;
mod raster;
mod run;

pub use body::{Body, DEFAULT_PREAMBLE, Route, body, format_source, split_preamble};
pub use defs::{MAX_DEFINITIONS, definitions};
pub use formula::{Formula, FormulaKind, MAX_BYTES, MAX_LINES, Point, find_formula};
pub use lru::Lru;
pub use parts::{DocParts, EditWatch, doc_parts};
pub use raster::{Image, Pixels, rasterize};

use lemma_build::{Engine, parse_log};
use lemma_core::{Severity, fnv1a64};
use run::RunError;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// The timeout of a render with the format (ARCHITECTURE §5: 2 s).
pub const RENDER_TIMEOUT: Duration = Duration::from_secs(2);
/// The timeout of a render that compiles the whole preamble (LuaTeX with fontspec takes a while).
pub const FULL_TIMEOUT: Duration = Duration::from_secs(10);
/// The timeout of a format build (a heavy preamble: TikZ, pgfplots, biblatex).
pub const FORMAT_TIMEOUT: Duration = Duration::from_secs(30);
/// Project directories kept in the cache directory (the least recently used go).
pub const MAX_PROJECTS: usize = 16;
/// Ink margin kept around a formula, in bp.
const MARGIN_BP: f64 = 1.5;
/// Largest root file read for its preamble.
const MAX_ROOT_BYTES: u64 = 4 << 20;
/// Name of the preview file (and so of its PDF and log).
const JOB: &str = "lemma-preview";
/// Name of the format file in a project directory.
const FORMAT_FILE: &str = "lemma.fmt";
/// The file a format is built from (a name no project uses: the build directory is searched
/// first, so a user's `\input{preamble}` must not find it).
const FORMAT_SOURCE: &str = "lemma-preview-preamble.tex";
const STAMP_FILE: &str = "stamp";
/// Version of the stamp and of the wrapper TeX: a change rebuilds every format.
const STAMP_VERSION: &str = "lemma-preview-format 1";

/// Where the preamble comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreambleSource {
    /// The root's preamble as the app has it (the live buffer; see [`split_preamble`]).
    Text(Arc<str>),
    /// Read [`Job::root`] from disk (it is not open), and take its body's definitions too.
    Root,
    /// [`DEFAULT_PREAMBLE`] (no root document).
    Default,
}

/// One formula to render.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    /// The root document; `None` when the hovered document has none.
    pub root: Option<PathBuf>,
    /// The hovered document's directory (searched for `\input` files when there is no root).
    pub dir: PathBuf,
    pub preamble: PreambleSource,
    /// Definitions from outside the preamble ([`definitions`]).
    pub definitions: String,
    pub kind: FormulaKind,
    /// The formula's source, delimiters included ([`Formula::text`]).
    pub formula: String,
    /// Device pixels per PDF point (bp).
    pub scale: f64,
}

impl Job {
    /// The directory TeX searches for the project's own files.
    fn project_dir(&self) -> &Path {
        self.root
            .as_deref()
            .and_then(Path::parent)
            .unwrap_or(&self.dir)
    }
}

/// Why there is no image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewError {
    /// TeX reported an error in the formula (or, when no page came out, anywhere).
    Tex {
        message: String,
        /// TeX's context (the line up to the error), when it gave one.
        context: Option<String>,
        /// The 1-based line of the formula, when the error is in it.
        line: Option<u32>,
    },
    /// TeX ran longer than its timeout and was stopped.
    Timeout(Duration),
    /// The TeX program could not be started.
    Missing(String),
    /// Anything else: no page, a page without ink, an unreadable PDF, a file error.
    Failed(String),
}

impl PreviewError {
    /// True for errors that the same input gives again (worth caching).
    pub fn is_cacheable(&self) -> bool {
        matches!(self, PreviewError::Tex { .. })
    }
}

impl fmt::Display for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PreviewError::Tex {
                message,
                context,
                line,
            } => {
                write!(f, "{message}")?;
                if let Some(line) = line {
                    write!(f, " (line {line} of the formula)")?;
                }
                if let Some(context) = context {
                    write!(f, ": {context}")?;
                }
                Ok(())
            }
            PreviewError::Timeout(d) => write!(f, "TeX took longer than {} s", d.as_secs_f64()),
            PreviewError::Missing(what) => write!(f, "cannot run {what}"),
            PreviewError::Failed(why) => f.write_str(why),
        }
    }
}

/// What a render did and gave.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub result: Result<Image, PreviewError>,
    /// [`preamble_hash`] of the preamble used (for [`cache_key`] when the root was read from
    /// disk).
    pub preamble_hash: u64,
    /// How the formula was compiled (`None` when nothing ran).
    pub route: Option<Route>,
    pub engine: Engine,
    /// The format was (re)built for this render.
    pub format_built: bool,
    /// Time spent building the format.
    pub format_time: Duration,
    /// Time spent in the TeX run of the formula.
    pub tex_time: Duration,
    /// Time spent rasterizing.
    pub raster_time: Duration,
    pub total_time: Duration,
}

/// The hash of a preamble's text (a [`cache_key`] part).
pub fn preamble_hash(preamble: &str) -> u64 {
    fnv1a64(&[STAMP_VERSION.as_bytes(), preamble.as_bytes()])
}

/// The in-memory cache key of a rendered formula: everything that changes the picture.
pub fn cache_key(
    preamble_hash: u64,
    definitions: &str,
    kind: &FormulaKind,
    formula: &str,
    scale: f64,
) -> u64 {
    let kind = match kind {
        FormulaKind::Inline => "i".to_owned(),
        FormulaKind::Display => "d".to_owned(),
        FormulaKind::Environment(name) => format!("e{name}"),
    };
    // Scales closer than 1/64 px per bp give the same picture.
    let scale = ((scale * 64.0).round() as u64).to_le_bytes();
    fnv1a64(&[
        &preamble_hash.to_le_bytes(),
        definitions.as_bytes(),
        kind.as_bytes(),
        formula.as_bytes(),
        &scale,
    ])
}

/// The name of a project's directory in the cache directory: the root's FNV-1a hash as 16 hex
/// digits (a fixed name for documents without a root).
pub fn project_key(root: Option<&Path>) -> String {
    let hash = match root {
        Some(root) => fnv1a64(&[root.as_os_str().as_encoded_bytes()]),
        None => fnv1a64(&[b"lemma-preview: no root document"]),
    };
    format!("{hash:016x}")
}

/// Renders going on, in every [`Previewer`] of the process (see [`stop_all`]).
static RENDERING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// Counts a render in [`RENDERING`] while it lives.
struct Rendering;

impl Rendering {
    fn enter() -> Self {
        let mut count = RENDERING
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count += 1;
        Rendering
    }
}

impl Drop for Rendering {
    fn drop(&mut self) {
        let mut count = RENDERING
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count = count.saturating_sub(1);
        if *count == 0 {
            RENDERING.1.notify_all();
        }
    }
}

/// For the application's end: kills every TeX run going on, with its process group, and
/// refuses the runs and renders asked for after. A run that never ends by itself (a macro that
/// expands to itself) would otherwise go on after the application, using a whole processor,
/// until someone killed it. (On Windows each run's job ends with the application anyway.)
/// Then waits, at most `wait`, for the renders going on to return, after which nothing writes
/// in the cache directory any more; true when they did.
pub fn stop_all(wait: Duration) -> bool {
    run::stop_all();
    // A render that locks `RENDERING` after this lock sees `run::stopped()` and returns
    // before it touches the disk.
    let guard = RENDERING
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let had_active = *guard > 0;
    let (count, _) = RENDERING
        .1
        .wait_timeout_while(guard, wait, |count| *count > 0)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let done = *count == 0;
    drop(count);
    if had_active && done {
        // `Rendering::drop` notifies just before `Previewer::render` finishes returning its
        // `Outcome`; give the thread a brief moment to complete its return frame.
        std::thread::sleep(Duration::from_millis(2).min(wait));
    }
    done
}

/// Renders formulas (see the crate docs). Cheap to create; holds no process or file open.
#[derive(Debug)]
pub struct Previewer {
    cache_dir: PathBuf,
    /// Timeout of a render with the format.
    pub timeout: Duration,
    /// Timeout of a render that compiles the whole preamble.
    pub full_timeout: Duration,
    /// Timeout of a format build.
    pub format_timeout: Duration,
    /// The programs run (names looked up in `PATH`, or paths).
    pub pdflatex: OsString,
    /// When set, rsT (`rstex`) is used for pdfLaTeX renders and format dumps (invoked with
    /// `-progname=pdflatex`) instead of [`Self::pdflatex`].
    pub rstex: Option<PathBuf>,
    pub lualatex: OsString,
    pub xelatex: OsString,
    counter: AtomicU64,
    format_builds: AtomicU64,
    tex_runs: AtomicU64,
    engine_id: OnceLock<u64>,
}

impl Previewer {
    /// A previewer keeping its formats in `cache_dir` (`Paths::preview_cache_dir()` in the
    /// app; created on the first render).
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            timeout: RENDER_TIMEOUT,
            full_timeout: FULL_TIMEOUT,
            format_timeout: FORMAT_TIMEOUT,
            pdflatex: "pdflatex".into(),
            rstex: None,
            lualatex: "lualatex".into(),
            xelatex: "xelatex".into(),
            counter: AtomicU64::new(0),
            format_builds: AtomicU64::new(0),
            tex_runs: AtomicU64::new(0),
            engine_id: OnceLock::new(),
        }
    }

    /// Configures rsT (`rstex`) as the pdfLaTeX backend for formula renders and format dumps.
    pub fn with_rstex(mut self, rstex: Option<PathBuf>) -> Self {
        self.rstex = rstex;
        self
    }

    /// The program and any leading arguments used for pdfLaTeX renders.
    fn pdflatex_program(&self) -> (&OsStr, Option<&'static str>) {
        match &self.rstex {
            Some(path) => (path.as_os_str(), Some("-progname=pdflatex")),
            None => (&self.pdflatex, None),
        }
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// The directory of `root`'s format and runs.
    pub fn project_dir(&self, root: Option<&Path>) -> PathBuf {
        self.cache_dir.join(project_key(root))
    }

    /// Formats built so far (by this previewer).
    pub fn format_builds(&self) -> u64 {
        self.format_builds.load(Ordering::Relaxed)
    }

    /// TeX runs of formulas so far (format builds not counted).
    pub fn tex_runs(&self) -> u64 {
        self.tex_runs.load(Ordering::Relaxed)
    }

    /// Renders `job` (blocking; see the crate docs).
    pub fn render(&self, job: &Job) -> Outcome {
        let started = Instant::now();
        let _rendering = Rendering::enter();
        if run::stopped() {
            // Not even a directory: the application is ending (see `stop_all`).
            return Outcome {
                result: Err(PreviewError::Failed("the application is ending".into())),
                preamble_hash: 0,
                route: None,
                engine: Engine::PdfLatex,
                format_built: false,
                format_time: Duration::ZERO,
                tex_time: Duration::ZERO,
                raster_time: Duration::ZERO,
                total_time: Duration::ZERO,
            };
        }
        let (preamble, definitions) = self.preamble_of(job);
        let hash = preamble_hash(&preamble);
        let engine = lemma_build::detect_engine_from_source(&preamble);
        let mut outcome = Outcome {
            result: Err(PreviewError::Failed("not rendered".into())),
            preamble_hash: hash,
            route: None,
            engine,
            format_built: false,
            format_time: Duration::ZERO,
            tex_time: Duration::ZERO,
            raster_time: Duration::ZERO,
            total_time: Duration::ZERO,
        };
        let project = self.project_dir(job.root.as_deref());
        if let Err(e) = fs::create_dir_all(&project) {
            outcome.result = Err(PreviewError::Failed(format!(
                "cannot create {}: {e}",
                project.display()
            )));
            return outcome;
        }
        outcome.result = self.render_in(job, &project, &preamble, &definitions, &mut outcome);
        outcome.total_time = started.elapsed();
        outcome
    }

    fn render_in(
        &self,
        job: &Job,
        project: &Path,
        preamble: &str,
        definitions: &str,
        outcome: &mut Outcome,
    ) -> Result<Image, PreviewError> {
        let mut retried = false;
        loop {
            let format = if outcome.engine == Engine::PdfLatex {
                let t = Instant::now();
                let (format, built) =
                    self.ensure_format(project, job.project_dir(), preamble, outcome.preamble_hash);
                if built {
                    outcome.format_built = true;
                    outcome.format_time += t.elapsed();
                }
                format
            } else {
                None
            };
            let route = if format.is_some() {
                Route::Format
            } else {
                Route::Full
            };
            outcome.route = Some(route);
            let (program, leading_arg): (&OsStr, Option<&str>) = match (route, outcome.engine) {
                (Route::Format, _) | (Route::Full, Engine::PdfLatex | Engine::Latexmkrc) => {
                    self.pdflatex_program()
                }
                (Route::Full, Engine::LuaLatex) => (&self.lualatex, None),
                (Route::Full, Engine::XeLatex) => (&self.xelatex, None),
            };
            let source = body(route, preamble, definitions, &job.kind, &job.formula);
            let t = Instant::now();
            let run = self.run_tex(
                project,
                program,
                leading_arg,
                format.as_deref(),
                &source,
                job,
                route,
            );
            outcome.tex_time += t.elapsed();
            match run {
                // An old format pdfTeX no longer reads (an update): build it again, once.
                Err(Retry::Format) if !retried => {
                    retried = true;
                    let _ = fs::remove_file(project.join(STAMP_FILE));
                }
                Err(Retry::Format) => {
                    return Err(PreviewError::Failed(
                        "pdfTeX cannot read the preview format".into(),
                    ));
                }
                Err(Retry::Error(e)) => return Err(e),
                Ok(pdf) => {
                    let t = Instant::now();
                    let image = rasterize(pdf, job.scale, MARGIN_BP).map_err(PreviewError::Failed);
                    outcome.raster_time = t.elapsed();
                    return image;
                }
            }
        }
    }

    /// The preamble text and every definition to add.
    fn preamble_of(&self, job: &Job) -> (String, String) {
        match &job.preamble {
            PreambleSource::Text(text) => (text.to_string(), job.definitions.clone()),
            PreambleSource::Default => (DEFAULT_PREAMBLE.to_owned(), job.definitions.clone()),
            PreambleSource::Root => {
                let text = job.root.as_deref().and_then(read_root);
                match text.as_deref().and_then(split_preamble) {
                    Some((preamble, rest)) => {
                        let mut defs = definitions(rest);
                        defs.push_str(&job.definitions);
                        (preamble.to_owned(), defs)
                    }
                    None => (DEFAULT_PREAMBLE.to_owned(), job.definitions.clone()),
                }
            }
        }
    }

    /// Compiles `source` in a fresh directory of `project` and returns the PDF.
    #[allow(clippy::too_many_arguments)]
    fn run_tex(
        &self,
        project: &Path,
        program: &OsStr,
        leading_arg: Option<&str>,
        format: Option<&Path>,
        source: &Body,
        job: &Job,
        route: Route,
    ) -> Result<Vec<u8>, Retry> {
        let dir = project.join(format!(
            "run-{}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        ));
        let result = self.run_tex_in(&dir, program, leading_arg, format, source, job, route);
        let _ = fs::remove_dir_all(&dir);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn run_tex_in(
        &self,
        dir: &Path,
        program: &OsStr,
        leading_arg: Option<&str>,
        format: Option<&Path>,
        source: &Body,
        job: &Job,
        route: Route,
    ) -> Result<Vec<u8>, Retry> {
        let failed = |what: &str, e: io::Error| {
            Retry::Error(PreviewError::Failed(format!("cannot {what}: {e}")))
        };
        fs::create_dir_all(dir).map_err(|e| failed("create the run directory", e))?;
        let tex = dir.join(format!("{JOB}.tex"));
        fs::write(&tex, &source.text).map_err(|e| failed("write the preview file", e))?;
        let mut args: Vec<OsString> = Vec::new();
        if let Some(arg) = leading_arg {
            args.push(arg.into());
        }
        if let Some(format) = format {
            let mut arg = OsString::from("-fmt=");
            arg.push(format);
            args.push(arg);
        }
        args.extend(
            [
                "-interaction=nonstopmode",
                "-no-shell-escape",
                "-file-line-error",
            ]
            .map(OsString::from),
        );
        args.push(format!("{JOB}.tex").into());
        let texinputs = run::texinputs(
            Some(job.project_dir()),
            std::env::var_os("TEXINPUTS").as_deref(),
        );
        let timeout = match route {
            Route::Format => self.timeout,
            Route::Full => self.full_timeout,
        };
        self.tex_runs.fetch_add(1, Ordering::Relaxed);
        let status = run::run(program, &args, dir, &texinputs, timeout);
        let log = fs::read(dir.join(format!("{JOB}.log")))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let pdf = fs::read(dir.join(format!("{JOB}.pdf"))).ok();
        match status {
            Err(RunError::Spawn(e)) => {
                return Err(Retry::Error(PreviewError::Missing(format!(
                    "{}: {e}",
                    program.to_string_lossy()
                ))));
            }
            Err(RunError::Timeout) => return Err(Retry::Error(PreviewError::Timeout(timeout))),
            Err(RunError::Stopped) => {
                return Err(Retry::Error(PreviewError::Failed(
                    "the application is ending".into(),
                )));
            }
            Ok(_) => {}
        }
        if route == Route::Format
            && pdf.is_none()
            && (log.is_empty() || log.contains("format file"))
        {
            return Err(Retry::Format);
        }
        if let Some(error) = formula_error(&log, dir, source.formula_line) {
            return Err(Retry::Error(error));
        }
        match pdf {
            Some(pdf) if !pdf.is_empty() => Ok(pdf),
            _ => Err(Retry::Error(first_error(&log, dir).unwrap_or_else(|| {
                PreviewError::Failed("TeX produced no page".into())
            }))),
        }
    }

    // ----- formats -----

    /// The format for `preamble` in `project`, built when missing or stale; `None` when it
    /// cannot be built. The second value is true when a build ran.
    fn ensure_format(
        &self,
        project: &Path,
        project_dir: &Path,
        preamble: &str,
        hash: u64,
    ) -> (Option<PathBuf>, bool) {
        let fmt = project.join(FORMAT_FILE);
        let engine = self.engine_id();
        match read_stamp(&project.join(STAMP_FILE)) {
            Some(stamp) if stamp.is_current(hash, engine) => {
                return (stamp.ok.then_some(fmt).filter(|f| f.is_file()), false);
            }
            _ => {}
        }
        self.format_builds.fetch_add(1, Ordering::Relaxed);
        prune(&self.cache_dir, project);
        let built = self.build_format(project, project_dir, preamble);
        if run::stopped() {
            // Killed by `stop_all`, not refused by TeX: nothing to remember about the preamble.
            return (None, true);
        }
        let (ok, deps) = match built {
            Some(deps) => (true, deps),
            None => (false, Vec::new()),
        };
        let stamp = Stamp {
            preamble: hash,
            engine,
            ok,
            deps,
        };
        write_atomically(&project.join(STAMP_FILE), stamp.to_string().as_bytes());
        (ok.then_some(fmt), true)
    }

    /// Runs mylatexformat on `preamble` in a fresh directory and moves the format into place;
    /// the project files it read (with their modification times), or `None` when it failed.
    fn build_format(&self, project: &Path, project_dir: &Path, preamble: &str) -> Option<Vec<Dep>> {
        let dir = project.join(format!(
            "build-{}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            fs::create_dir_all(&dir).ok()?;
            fs::write(dir.join(FORMAT_SOURCE), format_source(preamble)).ok()?;
            let (program, leading_arg) = self.pdflatex_program();
            let mut args: Vec<OsString> = Vec::new();
            if let Some(arg) = leading_arg {
                args.push(arg.into());
            }
            args.extend(
                [
                    "-ini",
                    "-interaction=nonstopmode",
                    "-no-shell-escape",
                    "-recorder",
                    "-jobname=lemma-fmt",
                    "&pdflatex",
                    "mylatexformat.ltx",
                    FORMAT_SOURCE,
                ]
                .map(OsString::from),
            );
            let texinputs =
                run::texinputs(Some(project_dir), std::env::var_os("TEXINPUTS").as_deref());
            let started = SystemTime::now();
            let status = run::run(program, &args, &dir, &texinputs, self.format_timeout);
            if let Err(e) = &status {
                tracing::warn!("math preview: building the format failed: {e:?}");
            }
            let built = dir.join("lemma-fmt.fmt");
            if status.is_err() || !built.is_file() {
                let log = fs::read_to_string(dir.join("lemma-fmt.log")).unwrap_or_default();
                let first = log
                    .lines()
                    .find(|l| l.starts_with('!'))
                    .unwrap_or("no format");
                tracing::info!("math preview: the preamble cannot be dumped ({first})");
                return None;
            }
            let mut deps = fs::read_to_string(dir.join("lemma-fmt.fls"))
                .map(|fls| dependencies(&fls))
                .unwrap_or_default();
            // A file saved while the format was built may be in it as it was before: its stamp
            // must not call the format current, so the next preview builds it again.
            let now = SystemTime::now();
            for dep in &mut deps {
                if lemma_build::preamble::saved_between(dep.mtime, started, now) {
                    dep.mtime = 0;
                }
            }
            fs::rename(&built, project.join(FORMAT_FILE)).ok()?;
            Some(deps)
        })();
        let _ = fs::remove_dir_all(&dir);
        result
    }

    /// Identifies the pdfTeX / rsT binary (its path, size and modification time): a format only
    /// works with the binary that dumped it.
    fn engine_id(&self) -> u64 {
        *self.engine_id.get_or_init(|| {
            let (program, _) = self.pdflatex_program();
            let Some(path) = lemma_core::process::find_in_path(program) else {
                return 0;
            };
            let real = lemma_core::canonicalize(&path).unwrap_or(path);
            let meta = fs::metadata(&real).ok();
            let (size, mtime) = meta.map_or((0, 0), |m| (m.len(), mtime_ns(&m)));
            fnv1a64(&[
                real.as_os_str().as_encoded_bytes(),
                &size.to_le_bytes(),
                &mtime.to_le_bytes(),
            ])
        })
    }
}

/// What a TeX run asks for instead of a PDF.
enum Retry {
    /// pdfTeX could not load the format.
    Format,
    Error(PreviewError),
}

/// The root document's text (lossy UTF-8, its first [`MAX_ROOT_BYTES`], regular files only).
fn read_root(root: &Path) -> Option<String> {
    lemma_core::read_regular_prefix(root, MAX_ROOT_BYTES)
}

/// The first error of the log at or after line `formula_line` of the preview file.
fn formula_error(log: &str, dir: &Path, formula_line: u32) -> Option<PreviewError> {
    let report = parse_log(log, dir, &|p| dir.join(p).exists());
    report
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error && is_preview_file(&d.path))
        .find_map(|d| {
            let line = d.line.filter(|&l| l >= formula_line)?;
            Some(tex_error(
                &d.message,
                d.context.as_deref(),
                Some(line - formula_line + 1),
                formula_line,
            ))
        })
}

/// The first error of the log, wherever it is.
fn first_error(log: &str, dir: &Path) -> Option<PreviewError> {
    let report = parse_log(log, dir, &|p| dir.join(p).exists());
    let d = report
        .diagnostics
        .iter()
        .find(|d| d.severity == Severity::Error)?;
    Some(tex_error(&d.message, d.context.as_deref(), None, u32::MAX))
}

fn is_preview_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n == OsStr::new(&format!("{JOB}.tex")))
}

/// A TeX error as shown: the message without TeX's trailing period and with "on input line
/// <n>" counted in the formula's lines (from `formula_line` of the preview file), and the context
/// without its `l.<n>` prefix (the preview file's line numbers mean nothing to the user).
fn tex_error(
    message: &str,
    context: Option<&str>,
    line: Option<u32>,
    formula_line: u32,
) -> PreviewError {
    let mut message = message.trim().trim_end_matches('.').to_owned();
    const INPUT_LINE: &str = "on input line ";
    if let Some(at) = message.find(INPUT_LINE) {
        let digits: String = message[at + INPUT_LINE.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(n) = digits.parse::<u32>()
            && n >= formula_line
        {
            let end = at + INPUT_LINE.len() + digits.len();
            message.replace_range(at..end, &format!("on line {}", n - formula_line + 1));
        }
    }
    let context = context
        .map(|c| {
            let c = c.trim();
            match c.strip_prefix("l.") {
                Some(rest) => rest
                    .trim_start_matches(|ch: char| ch.is_ascii_digit())
                    .trim()
                    .to_owned(),
                None => c.to_owned(),
            }
        })
        .filter(|c| !c.is_empty());
    PreviewError::Tex {
        message,
        context,
        line,
    }
}

/// A project file a format depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Dep {
    path: PathBuf,
    size: u64,
    mtime: u128,
}

impl Dep {
    fn of(path: &Path) -> Option<Dep> {
        let meta = fs::metadata(path).ok()?;
        Some(Dep {
            path: path.to_path_buf(),
            size: meta.len(),
            mtime: mtime_ns(&meta),
        })
    }

    fn is_current(&self) -> bool {
        Dep::of(&self.path).is_some_and(|now| now == *self)
    }
}

fn mtime_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

/// The files a format build read (the `INPUT` lines of its `.fls`) that are not part of the TeX
/// distribution: the project's macro files and the user's own packages.
fn dependencies(fls: &str) -> Vec<Dep> {
    let mut seen = std::collections::BTreeSet::new();
    fls.lines()
        .filter_map(|l| l.strip_prefix("INPUT "))
        .map(Path::new)
        .filter(|p| p.is_absolute())
        .filter(|p| {
            let s = p.to_string_lossy();
            !(s.starts_with("/usr/")
                || s.starts_with("/etc/")
                || s.starts_with("/var/")
                || s.starts_with("/opt/")
                || s.contains("/texmf-dist/")
                || s.contains("/texmf-var/")
                || s.contains("/.texlive")
                || s.contains("/texlive/"))
        })
        .filter(|p| seen.insert(p.to_path_buf()))
        .filter_map(Dep::of)
        .collect()
}

/// What a project directory's format was built from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    preamble: u64,
    engine: u64,
    /// The format was built (false: the preamble cannot be dumped).
    ok: bool,
    deps: Vec<Dep>,
}

impl Stamp {
    fn is_current(&self, preamble: u64, engine: u64) -> bool {
        self.preamble == preamble && self.engine == engine && self.deps.iter().all(Dep::is_current)
    }
}

impl fmt::Display for Stamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{STAMP_VERSION}")?;
        writeln!(f, "preamble {:016x}", self.preamble)?;
        writeln!(f, "engine {:016x}", self.engine)?;
        writeln!(f, "status {}", if self.ok { "ok" } else { "failed" })?;
        for dep in &self.deps {
            let path = dep.path.to_string_lossy();
            if !path.contains('\n') {
                writeln!(f, "dep {} {} {path}", dep.mtime, dep.size)?;
            }
        }
        Ok(())
    }
}

fn read_stamp(path: &Path) -> Option<Stamp> {
    let text = fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    if lines.next()? != STAMP_VERSION {
        return None;
    }
    let mut stamp = Stamp {
        preamble: 0,
        engine: 0,
        ok: false,
        deps: Vec::new(),
    };
    for line in lines {
        let (key, value) = line.split_once(' ')?;
        match key {
            "preamble" => stamp.preamble = u64::from_str_radix(value, 16).ok()?,
            "engine" => stamp.engine = u64::from_str_radix(value, 16).ok()?,
            "status" => stamp.ok = value == "ok",
            "dep" => {
                let mut parts = value.splitn(3, ' ');
                let mtime = parts.next()?.parse().ok()?;
                let size = parts.next()?.parse().ok()?;
                let path = PathBuf::from(parts.next()?);
                stamp.deps.push(Dep { path, size, mtime });
            }
            _ => return None,
        }
    }
    Some(stamp)
}

/// Writes `path` through a temporary file and a rename (a reader never sees half of it).
fn write_atomically(path: &Path, bytes: &[u8]) {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Keeps the cache directory small: at most [`MAX_PROJECTS`] project directories (the least
/// recently stamped go; `keep` stays), and no leftover run or build directory of a crashed
/// process older than ten minutes in `keep`.
fn prune(cache_dir: &Path, keep: &Path) {
    let stale = SystemTime::now() - Duration::from_secs(600);
    if let Ok(entries) = fs::read_dir(keep) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t < stale);
            if (name.starts_with("run-") || name.starts_with("build-")) && old {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut projects: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .map(|e| e.path())
        .filter(|p| p != keep)
        .map(|p| {
            let used = fs::metadata(p.join(STAMP_FILE))
                .or_else(|_| fs::metadata(&p))
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (used, p)
        })
        .collect();
    if projects.len() < MAX_PROJECTS {
        return;
    }
    projects.sort();
    let excess = projects.len() + 1 - MAX_PROJECTS;
    for (_, path) in projects.into_iter().take(excess) {
        let _ = fs::remove_dir_all(path);
    }
}

/// A temporary directory for unit tests, under the repository's `target/` (not `/tmp`).
#[cfg(test)]
pub(crate) fn test_dir() -> tempfile::TempDir {
    let base = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../target/lemma-preview-tests"
    );
    fs::create_dir_all(base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_round_trip() {
        let dir = crate::test_dir();
        let file = dir.path().join("macros.tex");
        fs::write(&file, "x").unwrap();
        let stamp = Stamp {
            preamble: 0xfeed,
            engine: 7,
            ok: true,
            deps: vec![Dep::of(&file).unwrap()],
        };
        let path = dir.path().join("stamp");
        write_atomically(&path, stamp.to_string().as_bytes());
        let read = read_stamp(&path).unwrap();
        assert_eq!(read, stamp);
        assert!(read.is_current(0xfeed, 7));
        assert!(!read.is_current(0xfeee, 7));
        assert!(!read.is_current(0xfeed, 8));
        fs::write(&file, "changed").unwrap();
        assert!(!read.is_current(0xfeed, 7), "a dependency changed");
        fs::write(&path, "something else\n").unwrap();
        assert_eq!(read_stamp(&path), None);
    }

    /// A project file saved while the format is built may be in it as it was before: the stamp
    /// does not call that format current, so the next preview builds it again. (pdflatex is a
    /// script here that writes what a format build writes, then saves `macros.tex` when told
    /// to, as an editor would meanwhile, after as long as TeX takes at least to start.)
    #[cfg(unix)]
    #[test]
    fn a_file_saved_while_the_format_is_built_leaves_it_stale() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_dir();
        let p = lemma_core::canonicalize(dir.path()).unwrap();
        // Copied into place by `cp`: had this process written it, a child forked meanwhile by a
        // test on another thread could still hold it open for writing ("Text file busy").
        let source = p.join("pdflatex.src");
        fs::write(
            &source,
            "#!/bin/sh\nproject=${TEXINPUTS#.:}\nproject=${project%%:*}\necho fmt > lemma-fmt.fmt\n\
             printf 'PWD %s\\nINPUT %s/macros.tex\\n' \"$(pwd -P)\" \"$project\" > lemma-fmt.fls\n\
             [ -f \"$project/save-while-built\" ] && sleep 0.1 && \
             echo '\\def\\x{new}' > \"$project/macros.tex\"\nexit 0\n",
        )
        .unwrap();
        let pdflatex = p.join("pdflatex");
        let copied = std::process::Command::new("cp")
            .arg(&source)
            .arg(&pdflatex)
            .status();
        assert!(copied.is_ok_and(|s| s.success()));
        fs::set_permissions(&pdflatex, fs::Permissions::from_mode(0o755)).unwrap();
        let thesis = p.join("thesis");
        fs::create_dir(&thesis).unwrap();
        let macros = thesis.join("macros.tex");
        fs::write(&macros, "\\def\\x{old}\n").unwrap();
        // Saved a minute ago.
        fs::File::options()
            .write(true)
            .open(&macros)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        let mut previewer = Previewer::new(p.join("cache"));
        previewer.pdflatex = pdflatex.into_os_string();
        let project = previewer.project_dir(Some(&thesis.join("main.tex")));
        fs::create_dir_all(&project).unwrap();
        let preamble = "\\documentclass{article}\n\\input{macros}\n";
        let built = |hash| previewer.ensure_format(&project, &thesis, preamble, hash);
        let (format, first) = built(1);
        assert!(format.is_some() && first);
        assert!(!built(1).1, "current");
        // Another preamble, and macros.tex saved while its format is built.
        fs::write(thesis.join("save-while-built"), "").unwrap();
        assert!(built(2).1);
        assert!(built(2).1, "the format has the old macros.tex");
    }

    #[test]
    fn dependencies_skip_the_distribution() {
        let dir = crate::test_dir();
        let mine = dir.path().join("defs.sty");
        fs::write(&mine, "").unwrap();
        let fls = format!(
            "PWD /x\nINPUT /usr/share/texmf-dist/tex/latex/base/article.cls\nINPUT ./lemma-preview-preamble.tex\n\
INPUT {0}\nINPUT {0}\nINPUT /home/u/.texlive2026/texmf-var/web2c/x\nOUTPUT lemma-fmt.fmt\n",
            mine.display()
        );
        let deps = dependencies(&fls);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].path, mine);
    }

    #[test]
    fn tex_errors_lose_line_prefixes() {
        assert_eq!(
            tex_error(
                "\\begin{align*} on input line 16 ended by \\end{matrix}.",
                None,
                Some(3),
                15
            )
            .to_string(),
            "\\begin{align*} on line 2 ended by \\end{matrix} (line 3 of the formula)"
        );
        assert_eq!(
            tex_error(
                "Undefined control sequence.",
                Some("l.12 $\\alpha\\foo"),
                Some(1),
                12
            ),
            PreviewError::Tex {
                message: "Undefined control sequence".into(),
                context: Some("$\\alpha\\foo".into()),
                line: Some(1)
            }
        );
        let e = tex_error("Missing $ inserted.", None, None, 1);
        assert_eq!(e.to_string(), "Missing $ inserted");
        assert!(e.is_cacheable());
        assert!(!PreviewError::Timeout(RENDER_TIMEOUT).is_cacheable());
        assert_eq!(
            PreviewError::Timeout(RENDER_TIMEOUT).to_string(),
            "TeX took longer than 2 s"
        );
    }

    #[test]
    fn engines_follow_the_preamble() {
        assert_eq!(
            lemma_build::detect_engine_from_source("\\documentclass{article}"),
            Engine::PdfLatex
        );
        assert_eq!(
            lemma_build::detect_engine_from_source(
                "\\documentclass{article}\\usepackage{fontspec}"
            ),
            Engine::LuaLatex
        );
        assert_eq!(
            lemma_build::detect_engine_from_source(
                "% !TEX program = xelatex\n\\documentclass{article}",
            ),
            Engine::XeLatex
        );
    }

    #[test]
    fn keys_change_with_every_part() {
        let k = |p, d: &str, kind: &FormulaKind, f: &str, s| cache_key(p, d, kind, f, s);
        let base = k(1, "", &FormulaKind::Inline, "$x$", 2.0);
        assert_eq!(base, k(1, "", &FormulaKind::Inline, "$x$", 2.001));
        for other in [
            k(2, "", &FormulaKind::Inline, "$x$", 2.0),
            k(1, "\\def\\a{}", &FormulaKind::Inline, "$x$", 2.0),
            k(1, "", &FormulaKind::Display, "$x$", 2.0),
            k(1, "", &FormulaKind::Inline, "$y$", 2.0),
            k(1, "", &FormulaKind::Inline, "$x$", 3.0),
        ] {
            assert_ne!(base, other);
        }
        assert_ne!(
            project_key(Some(Path::new("/a/main.tex"))),
            project_key(None)
        );
        assert_eq!(project_key(None).len(), 16);
    }

    #[test]
    fn prune_keeps_the_newest_projects() {
        let cache = crate::test_dir();
        let mut dirs = Vec::new();
        for i in 0..MAX_PROJECTS + 3 {
            let d = cache.path().join(format!("{i:016x}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(STAMP_FILE), "x").unwrap();
            let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + i as u64);
            fs::File::options()
                .write(true)
                .open(d.join(STAMP_FILE))
                .unwrap()
                .set_modified(t)
                .unwrap();
            dirs.push(d);
        }
        let other = cache.path().join("not-a-project");
        fs::create_dir_all(&other).unwrap();
        let keep = dirs[0].clone();
        let leftover = keep.join("run-1-1");
        fs::create_dir_all(&leftover).unwrap();
        #[cfg(unix)]
        let leftover_dir = fs::File::open(&leftover).unwrap();
        // Windows opens a directory only with FILE_FLAG_BACKUP_SEMANTICS.
        #[cfg(windows)]
        let leftover_dir = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .custom_flags(0x0200_0000)
                .open(&leftover)
                .unwrap()
        };
        leftover_dir
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        drop(leftover_dir);
        let fresh = keep.join("run-2-2");
        fs::create_dir_all(&fresh).unwrap();
        prune(cache.path(), &keep);
        let left: Vec<bool> = dirs.iter().map(|d| d.exists()).collect();
        assert!(left[0], "the project in use stays");
        assert_eq!(left.iter().filter(|x| **x).count(), MAX_PROJECTS);
        assert!(!left[1] && !left[2] && !left[3] && left[4], "{left:?}");
        assert!(other.exists());
        assert!(!leftover.exists() && fresh.exists());
    }
}
