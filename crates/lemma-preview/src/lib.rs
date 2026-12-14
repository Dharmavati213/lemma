//! GUI-free LaTeX math hover preview pipeline.

macro_rules! pub_types {
    () => {};
    ($(#[$m:meta])* pub enum $n:ident { $($b:tt)* } $($r:tt)*) => {
        $(#[$m])* pub enum $n { $($b)* }
        pub_types!($($r)*);
    };
    ($(#[$m:meta])* pub struct $n:ident $(<$($lt:lifetime),*>)? { $($fv:vis $f:ident : $t:ty),* $(,)? } $($r:tt)*) => {
        $(#[$m])* pub struct $n $(<$($lt),*>)? { $($fv $f: $t),* }
        pub_types!($($r)*);
    };
}
macro_rules! getters {
    ($($f:ident(&$s:ident $(, $a:ident: $at:ty)?) -> $r:ty => $e:expr;)*) => {
        $(pub fn $f(&$s $(, $a: $at)?) -> $r { $e })*
    };
}
pub(crate) use {getters, pub_types};

mod defs;
mod formula;
mod lru;
mod raster;
mod run;

pub use defs::{
    Body, DEFAULT_PREAMBLE, DocParts, EditWatch, MAX_DEFINITIONS, Route, body, definitions,
    doc_parts, format_source, split_preamble,
};
pub use formula::{Formula, FormulaKind, MAX_BYTES, MAX_LINES, Point, find_formula};
pub use lru::Lru;
pub use raster::{Image, Pixels, rasterize};

use lemma_build::{Engine, parse_log};
use lemma_core::{Severity, fnv1a64};
use run::RunError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{collections::*, ffi::*, fmt, fs, path::*, sync::*, time::*};

pub const RENDER_TIMEOUT: Duration = Duration::from_secs(2);
pub const FULL_TIMEOUT: Duration = Duration::from_secs(10);
pub const FORMAT_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_PROJECTS: usize = 16;

const STAMP_FILE: &str = "stamp";
const STAMP_VER: &str = "lemma-preview-format 1";
const STAMP_TTL: Duration = Duration::from_millis(15);
const TEX_ARGS: &str =
    "-interaction=nonstopmode -no-shell-escape -file-line-error lemma-preview.tex";
const FMT_ARGS: &str = "-ini -interaction=nonstopmode -no-shell-escape -recorder -jobname=lemma-fmt &pdflatex mylatexformat.ltx lemma-preview-preamble.tex";

pub_types! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum PreambleSource { Text(Arc<str>), Root, Default }
    #[derive(Clone, Debug, PartialEq)]
    pub struct Job { pub root: Option<PathBuf>, pub dir: PathBuf, pub preamble: PreambleSource, pub definitions: String, pub kind: FormulaKind, pub formula: String, pub scale: f64 }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum PreviewError { Tex { message: String, context: Option<String>, line: Option<u32> }, Timeout(Duration), Missing(String), Failed(String) }
    #[derive(Clone, Debug)]
    pub struct Outcome { pub result: Result<Image, PreviewError>, pub preamble_hash: u64, pub route: Option<Route>, pub engine: Engine, pub format_built: bool, pub format_time: Duration, pub tex_time: Duration, pub raster_time: Duration, pub total_time: Duration }
    #[derive(Debug)]
    pub struct Previewer {
        cache_dir: PathBuf, pub timeout: Duration, pub full_timeout: Duration, pub format_timeout: Duration,
        pub pdflatex: OsString, pub rstex: Option<PathBuf>, pub lualatex: OsString, pub xelatex: OsString,
        stats: [AtomicU64; 3], engine_id: OnceLock<u64>, format_cache: Mutex<HashMap<PathBuf, (Stamp, Instant)>>,
    }
}

impl PreviewError {
    pub fn is_cacheable(&self) -> bool {
        matches!(self, Self::Tex { .. })
    }
}
impl fmt::Display for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tex {
                message: m,
                context: c,
                line: l,
            } => {
                f.write_str(m)?;
                l.map_or(Ok(()), |l| write!(f, " (line {l} of the formula)"))?;
                c.as_deref().map_or(Ok(()), |c| write!(f, ": {c}"))
            }
            Self::Timeout(d) => write!(f, "TeX took longer than {} s", d.as_secs_f64()),
            Self::Missing(w) => write!(f, "cannot run {w}"),
            Self::Failed(w) => f.write_str(w),
        }
    }
}

type Dep = (PathBuf, u64, u128);
type Stamp = (u64, u64, bool, Vec<Dep>);
type Cmd<'a> = (
    &'a OsStr,
    Option<&'a str>,
    Option<&'a Path>,
    &'a str,
    Duration,
);

static RENDERING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());
struct Rendering;
impl Drop for Rendering {
    fn drop(&mut self) {
        let mut c = lock(&RENDERING.0);
        *c = c.saturating_sub(1);
        if *c == 0 {
            RENDERING.1.notify_all();
        }
    }
}

pub fn preamble_hash(p: &str) -> u64 {
    fnv1a64(&[STAMP_VER.as_bytes(), p.as_bytes()])
}
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
pub fn project_key(root: Option<&Path>) -> String {
    let k = root.map_or(b"lemma-preview: no root document".as_slice(), |r| {
        r.as_os_str().as_encoded_bytes()
    });
    format!("{:016x}", fnv1a64(&[k]))
}
pub fn cache_key(pre: u64, defs: &str, kind: &FormulaKind, formula: &str, scale: f64) -> u64 {
    let (tag, env): (&[u8], &[u8]) = match kind {
        FormulaKind::Inline => (b"i", b""),
        FormulaKind::Display => (b"d", b""),
        FormulaKind::Environment(n) => (b"e", n.as_bytes()),
    };
    let sc = ((scale * 64.0).round() as u64).to_le_bytes();
    fnv1a64(&[
        &pre.to_le_bytes(),
        defs.as_bytes(),
        tag,
        env,
        formula.as_bytes(),
        &sc,
    ])
}
pub fn stop_all(wait: Duration) -> bool {
    run::stop_all();
    let g = lock(&RENDERING.0);
    let active = *g > 0;
    let res = RENDERING.1.wait_timeout_while(g, wait, |n| *n > 0);
    let done = *res.unwrap_or_else(PoisonError::into_inner).0 == 0;
    if active && done {
        std::thread::sleep(Duration::from_millis(2).min(wait));
    }
    done
}

fn fail(m: impl Into<String>) -> PreviewError {
    PreviewError::Failed(m.into())
}

impl Previewer {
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
            stats: [const { AtomicU64::new(0) }; 3],
            engine_id: OnceLock::new(),
            format_cache: Mutex::new(HashMap::new()),
        }
    }
    pub fn with_rstex(mut self, rstex: Option<PathBuf>) -> Self {
        self.rstex = rstex;
        self
    }
    getters! {
        cache_dir(&self) -> &Path => &self.cache_dir;
        project_dir(&self, root: Option<&Path>) -> PathBuf => self.cache_dir.join(project_key(root));
        format_builds(&self) -> u64 => self.stats[1].load(Ordering::Relaxed);
        tex_runs(&self) -> u64 => self.stats[2].load(Ordering::Relaxed);
    }
    fn pdflatex_prog(&self) -> (&OsStr, Option<&'static str>) {
        self.rstex.as_ref().map_or((&self.pdflatex, None), |p| {
            (p.as_os_str(), Some("-progname=pdflatex"))
        })
    }
    fn with_dir<T>(&self, p: &Path, pfx: &str, f: impl FnOnce(&Path) -> T) -> T {
        let id = self.stats[0].fetch_add(1, Ordering::Relaxed);
        let d = p.join(format!("{pfx}-{}-{id}", std::process::id()));
        let r = f(&d);
        let _ = fs::remove_dir_all(&d);
        r
    }
    fn cache_stamp(&self, p: &Path, st: Stamp) {
        let mut c = lock(&self.format_cache);
        if c.len() >= MAX_PROJECTS * 2 {
            c.clear();
        }
        c.insert(p.to_path_buf(), (st, Instant::now()));
    }
    fn exec(
        &self,
        dir: &Path,
        pdir: &Path,
        c: Cmd<'_>,
    ) -> Result<std::process::ExitStatus, RunError> {
        let mut args: Vec<OsString> = c.1.into_iter().map(Into::into).collect();
        if let Some(f) = c.2 {
            let mut a = OsString::from("-fmt=");
            a.push(f);
            args.push(a);
        }
        args.extend(c.3.split(' ').map(OsString::from));
        let ti = run::texinputs(Some(pdir), std::env::var_os("TEXINPUTS").as_deref());
        run::run(c.0, &args, dir, &ti, c.4)
    }

    pub fn render(&self, job: &Job) -> Outcome {
        let (started, z) = (Instant::now(), Duration::ZERO);
        *lock(&RENDERING.0) += 1;
        let _guard = Rendering;
        let mut out = Outcome {
            result: Err(fail("the application is ending")),
            preamble_hash: 0,
            route: None,
            engine: Engine::PdfLatex,
            format_built: false,
            format_time: z,
            tex_time: z,
            raster_time: z,
            total_time: z,
        };
        if run::stopped() {
            return out;
        }
        let root = job.root.as_deref();
        let raw = root
            .filter(|_| job.preamble == PreambleSource::Root)
            .and_then(|r| lemma_core::read_regular_prefix(r, 4 << 20));
        let (pre, extra) = match (&job.preamble, raw.as_deref().and_then(split_preamble)) {
            (PreambleSource::Text(t), _) => (t.as_ref(), String::new()),
            (_, Some((p, r))) => (p, definitions(r)),
            _ => (DEFAULT_PREAMBLE, String::new()),
        };
        let (defs, hash, eng) = (
            format!("{extra}{}", job.definitions),
            preamble_hash(pre),
            lemma_build::detect_engine_from_source(pre),
        );
        (out.preamble_hash, out.engine) = (hash, eng);
        let proj = self.project_dir(root);
        if let Err(e) = fs::create_dir_all(&proj) {
            out.result = Err(fail(format!("cannot create {}: {e}", proj.display())));
            return out;
        }
        let pdir = root.and_then(Path::parent).unwrap_or(&job.dir);
        for attempt in 0..2 {
            let t = Instant::now();
            let (fmt, b) = if eng == Engine::PdfLatex {
                self.ensure_format(&proj, pdir, pre, hash)
            } else {
                (None, false)
            };
            if b {
                (out.format_built, out.format_time) = (true, out.format_time + t.elapsed());
            }
            let route = fmt.as_ref().map_or(Route::Full, |_| Route::Format);
            out.route = Some(route);
            let (prog, lead) = match (route, eng) {
                (Route::Full, Engine::LuaLatex) => (self.lualatex.as_os_str(), None),
                (Route::Full, Engine::XeLatex) => (self.xelatex.as_os_str(), None),
                _ => self.pdflatex_prog(),
            };
            let src = body(route, pre, &defs, &job.kind, &job.formula);
            let to = if route == Route::Format {
                self.timeout
            } else {
                self.full_timeout
            };
            let t = Instant::now();
            let res = self.with_dir(&proj, "run", |dir| {
                let ioe = |w, e| Some(fail(format!("cannot {w}: {e}")));
                fs::create_dir_all(dir).map_err(|e| ioe("create the run directory", e))?;
                fs::write(dir.join("lemma-preview.tex"), &src.text)
                    .map_err(|e| ioe("write the preview file", e))?;
                self.stats[2].fetch_add(1, Ordering::Relaxed);
                let exit = self
                    .exec(dir, pdir, (prog, lead, fmt.as_deref(), TEX_ARGS, to))
                    .map_err(|e| {
                        Some(match e {
                            RunError::Spawn(e) => {
                                PreviewError::Missing(format!("{}: {e}", prog.to_string_lossy()))
                            }
                            RunError::Timeout => PreviewError::Timeout(to),
                            RunError::Stopped => fail("the application is ending"),
                        })
                    })?;
                let pdf = fs::read(dir.join("lemma-preview.pdf"))
                    .ok()
                    .filter(|p| !p.is_empty());
                if exit.success()
                    && let Some(pdf) = pdf
                {
                    return Ok(pdf);
                }
                let raw = fs::read(dir.join("lemma-preview.log")).unwrap_or_default();
                let log = String::from_utf8_lossy(&raw);
                if route == Route::Format
                    && pdf.is_none()
                    && (log.is_empty() || log.contains("format file"))
                {
                    return Err(None);
                }
                match log_error(&log, dir, src.formula_line) {
                    Some(e)
                        if pdf.is_none()
                            || matches!(e, PreviewError::Tex { line: Some(_), .. }) =>
                    {
                        Err(Some(e))
                    }
                    _ => pdf.ok_or_else(|| Some(fail("TeX produced no page"))),
                }
            });
            out.tex_time += t.elapsed();
            match res {
                Err(None) if attempt == 0 => {
                    lock(&self.format_cache).remove(&proj);
                    let _ = fs::remove_file(proj.join(STAMP_FILE));
                    continue;
                }
                Err(None) => out.result = Err(fail("pdfTeX cannot read the preview format")),
                Err(Some(e)) => out.result = Err(e),
                Ok(pdf) => {
                    let t = Instant::now();
                    out.result = rasterize(pdf, job.scale, 1.5).map_err(fail);
                    out.raster_time = t.elapsed();
                }
            }
            break;
        }
        out.total_time = started.elapsed();
        out
    }

    fn ensure_format(
        &self,
        proj: &Path,
        pdir: &Path,
        pre: &str,
        h: u64,
    ) -> (Option<PathBuf>, bool) {
        let (fmt, eng) = (proj.join("lemma.fmt"), self.engine_id());
        if let Some((st, at)) = lock(&self.format_cache).get_mut(proj)
            && (st.0, st.1) == (h, eng)
            && st.3.iter().all(|d| d.2 != 0)
        {
            let fresh = st.3.is_empty() || at.elapsed() < STAMP_TTL;
            if fresh || deps_ok(&st.3) {
                if !fresh {
                    *at = Instant::now();
                }
                return (st.2.then_some(fmt), false);
            }
        }
        if let Some(st) = load_stamp(&proj.join(STAMP_FILE))
            .filter(|s| (s.0, s.1) == (h, eng) && deps_ok(&s.3) && (!s.2 || fmt.is_file()))
        {
            let ok = st.2;
            self.cache_stamp(proj, st);
            return (ok.then_some(fmt), false);
        }
        self.stats[1].fetch_add(1, Ordering::Relaxed);
        prune(&self.cache_dir, proj);
        let built = self.with_dir(proj, "build", |dir| {
            fs::create_dir_all(dir).ok()?;
            fs::write(dir.join("lemma-preview-preamble.tex"), format_source(pre)).ok()?;
            let ((prog, lead), started) = (self.pdflatex_prog(), SystemTime::now());
            let st = self.exec(dir, pdir, (prog, lead, None, FMT_ARGS, self.format_timeout));
            if let Err(e) = &st {
                tracing::warn!("math preview: building the format failed: {e:?}");
            }
            let built = dir.join("lemma-fmt.fmt");
            if st.is_err() || !built.is_file() {
                let log = fs::read_to_string(dir.join("lemma-fmt.log")).unwrap_or_default();
                let line = log
                    .lines()
                    .find(|l| l.starts_with('!'))
                    .unwrap_or("no format");
                tracing::info!("math preview: the preamble cannot be dumped ({line})");
                return None;
            }
            let fls = fs::read_to_string(dir.join("lemma-fmt.fls")).unwrap_or_default();
            let (mut deps, now) = (dependencies(&fls), SystemTime::now());
            for d in &mut deps {
                if lemma_build::preamble::saved_between(d.2, started, now) {
                    d.2 = 0;
                }
            }
            fs::rename(&built, proj.join("lemma.fmt")).ok()?;
            Some(deps)
        });
        if run::stopped() {
            return (None, true);
        }
        let ok = built.is_some();
        let st = (h, eng, ok, built.unwrap_or_default());
        save_stamp(&proj.join(STAMP_FILE), &st);
        self.cache_stamp(proj, st);
        (ok.then_some(fmt), true)
    }

    fn engine_id(&self) -> u64 {
        *self.engine_id.get_or_init(|| {
            let Some(p) = lemma_core::process::find_in_path(self.pdflatex_prog().0) else {
                return 0;
            };
            let real = lemma_core::canonicalize(&p).unwrap_or(p);
            let (sz, mt) = file_meta(&real).unwrap_or((0, 0));
            fnv1a64(&[
                real.as_os_str().as_encoded_bytes(),
                &sz.to_le_bytes(),
                &mt.to_le_bytes(),
            ])
        })
    }
}

fn log_error(log: &str, dir: &Path, fl: u32) -> Option<PreviewError> {
    let mut first = None;
    for d in parse_log(log, dir, &|p| dir.join(p).exists()).diagnostics {
        if d.severity != Severity::Error {
            continue;
        }
        let in_f = d.path.file_name() == Some(OsStr::new("lemma-preview.tex"));
        if let Some(l) = d.line.filter(|&l| in_f && l >= fl) {
            return Some(tex_error(
                &d.message,
                d.context.as_deref(),
                Some(l - fl + 1),
                fl,
            ));
        }
        first.get_or_insert_with(|| tex_error(&d.message, d.context.as_deref(), None, u32::MAX));
    }
    first
}

fn tex_error(msg: &str, ctx: Option<&str>, line: Option<u32>, fl: u32) -> PreviewError {
    let mut message = msg.trim().trim_end_matches('.').to_owned();
    if let Some(at) = message.find("on input line ") {
        let s = at + 14;
        let len = message[s..].bytes().take_while(u8::is_ascii_digit).count();
        if let Some(n) = message[s..s + len].parse::<u32>().ok().filter(|&n| n >= fl) {
            message.replace_range(at..s + len, &format!("on line {}", n - fl + 1));
        }
    }
    let clean = |c: &str| {
        let c = c.trim();
        c.strip_prefix("l.")
            .map_or(c, |r| {
                r.trim_start_matches(|ch: char| ch.is_ascii_digit()).trim()
            })
            .to_owned()
    };
    PreviewError::Tex {
        message,
        context: ctx.map(clean).filter(|c| !c.is_empty()),
        line,
    }
}

fn file_meta(p: &Path) -> Option<(u64, u128)> {
    let m = fs::metadata(p).ok()?;
    let ns = m
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((m.len(), ns))
}
fn deps_ok(deps: &[Dep]) -> bool {
    deps.iter()
        .all(|(p, sz, mt)| *mt != 0 && file_meta(p) == Some((*sz, *mt)))
}

fn dependencies(fls: &str) -> Vec<Dep> {
    let (mut seen, mut out) = (BTreeSet::new(), Vec::new());
    let (a, b) = (
        "/usr/ /etc/ /var/ /opt/",
        "/texmf-dist/ /texmf-var/ /.texlive /texlive/",
    );
    for p in fls
        .lines()
        .filter_map(|l| l.strip_prefix("INPUT ").map(Path::new))
    {
        let s = p.to_string_lossy();
        let sys = a.split(' ').any(|k| s.starts_with(k)) || b.split(' ').any(|k| s.contains(k));
        if p.is_absolute()
            && !sys
            && seen.insert(p.to_path_buf())
            && let Some((sz, mt)) = file_meta(p)
        {
            out.push((p.to_path_buf(), sz, mt));
        }
    }
    out
}

fn save_stamp(path: &Path, st: &Stamp) {
    let mut s = format!(
        "{STAMP_VER}\n{:016x} {:016x} {}\n",
        st.0,
        st.1,
        u8::from(st.2)
    );
    for (p, sz, mt) in &st.3 {
        let ps = p.to_string_lossy();
        if !ps.contains('\n') {
            s.push_str(&format!("{mt} {sz} {ps}\n"));
        }
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    if fs::write(&tmp, s.as_bytes()).is_ok() && fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

fn load_stamp(path: &Path) -> Option<Stamp> {
    let text = fs::read_to_string(path).ok()?;
    let mut ls = text.lines();
    (ls.next()? == STAMP_VER).then_some(())?;
    let mut h = ls.next()?.split(' ');
    let pre = u64::from_str_radix(h.next()?, 16).ok()?;
    let eng = u64::from_str_radix(h.next()?, 16).ok()?;
    let ok = h.next()? == "1";
    let deps: Option<Vec<_>> = ls
        .map(|l| {
            let (mt, rest) = l.split_once(' ')?;
            let (sz, p) = rest.split_once(' ')?;
            Some((PathBuf::from(p), sz.parse().ok()?, mt.parse().ok()?))
        })
        .collect();
    Some((pre, eng, ok, deps?))
}

fn prune(cache_dir: &Path, keep: &Path) {
    let stale = SystemTime::now() - Duration::from_secs(600);
    let mtime = |p: &Path| fs::metadata(p).and_then(|m| m.modified());
    let ents = |d: &Path| fs::read_dir(d).into_iter().flatten().flatten();
    for e in ents(keep) {
        let s = e.file_name().to_string_lossy().into_owned();
        if mtime(&e.path()).is_ok_and(|t| t < stale)
            && (s.starts_with("run-") || s.starts_with("build-"))
        {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    let mut projs: Vec<_> = ents(cache_dir)
        .filter_map(|e| {
            let (s, p) = (e.file_name().to_string_lossy().into_owned(), e.path());
            let hex = s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit());
            (hex && p != keep).then(|| {
                let t = mtime(&p.join(STAMP_FILE))
                    .or_else(|_| mtime(&p))
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                (t, p)
            })
        })
        .collect();
    if projs.len() >= MAX_PROJECTS {
        projs.sort();
        for (_, p) in projs.drain(..projs.len() + 1 - MAX_PROJECTS) {
            let _ = fs::remove_dir_all(p);
        }
    }
}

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
    fn set_mtime(p: &Path, t: SystemTime) {
        fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn stamps_deps_errors_engines_keys_and_prune() {
        macro_rules! eq { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        let dir = crate::test_dir();
        let (f, path, mine) = (
            dir.path().join("macros.tex"),
            dir.path().join("stamp"),
            dir.path().join("defs.sty"),
        );
        fs::write(&f, "x").unwrap();
        fs::write(&mine, "").unwrap();
        let (sz, mt) = file_meta(&f).unwrap();
        let st = (0xfeed, 7, true, vec![(f.clone(), sz, mt)]);
        save_stamp(&path, &st);
        let rd = load_stamp(&path).unwrap();
        assert!(rd == st && deps_ok(&rd.3));
        fs::write(&f, "changed").unwrap();
        fs::write(&path, "bad\n").unwrap();
        assert!(!deps_ok(&rd.3) && load_stamp(&path).is_none());
        let fls = format!(
            "PWD /x\nINPUT /usr/a.cls\nINPUT ./p.tex\nINPUT {0}\nINPUT {0}\nINPUT /u/.texlive2026/x\n",
            mine.display()
        );
        let e1 = tex_error(
            "\\begin{align*} on input line 16 ended by \\end{matrix}.",
            None,
            Some(3),
            15,
        );
        let e2 = tex_error(
            "Undefined control sequence.",
            Some("l.12 $\\alpha\\foo"),
            Some(1),
            12,
        );
        let (e3, to) = (
            tex_error("Missing $ inserted.", None, None, 1),
            PreviewError::Timeout(RENDER_TIMEOUT),
        );
        eq! {
            dependencies(&fls).iter().map(|d| &d.0).collect::<Vec<_>>() => vec![&mine];
            e1.to_string() => "\\begin{align*} on line 2 ended by \\end{matrix} (line 3 of the formula)";
            e2 => PreviewError::Tex { message: "Undefined control sequence".into(), context: Some("$\\alpha\\foo".into()), line: Some(1) };
        }
        let det = lemma_build::detect_engine_from_source;
        assert!(
            e3.to_string() == "Missing $ inserted"
                && e3.is_cacheable()
                && !to.is_cacheable()
                && to.to_string() == "TeX took longer than 2 s"
        );
        assert!(
            det("\\dc{a}") == Engine::PdfLatex
                && det("\\usepackage{fontspec}") == Engine::LuaLatex
                && det("% !TEX program = xelatex\n") == Engine::XeLatex
        );
        let k = |p, d, k, f, s| cache_key(p, d, &k, f, s);
        let base = k(1, "", FormulaKind::Inline, "$x$", 2.0);
        eq! { base => k(1, "", FormulaKind::Inline, "$x$", 2.001); }
        macro_rules! neq { ($($p:expr, $d:expr, $k:expr, $f:expr, $s:expr;)*) => { $(assert_ne!(base, k($p, $d, $k, $f, $s));)* }; }
        neq! { 2, "", FormulaKind::Inline, "$x$", 2.; 1, "\\def\\a{}", FormulaKind::Inline, "$x$", 2.; 1, "", FormulaKind::Display, "$x$", 2.; 1, "", FormulaKind::Inline, "$y$", 2.; 1, "", FormulaKind::Inline, "$x$", 3.; }
        assert!(
            project_key(Some(Path::new("/a/main.tex"))) != project_key(None)
                && project_key(None).len() == 16
        );

        let cache = crate::test_dir();
        let dirs: Vec<_> = (0..MAX_PROJECTS + 3)
            .map(|i| {
                let d = cache.path().join(format!("{i:016x}"));
                let s = d.join(STAMP_FILE);
                fs::create_dir_all(&d).unwrap();
                fs::write(&s, "x").unwrap();
                set_mtime(
                    &s,
                    SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + i as u64),
                );
                d
            })
            .collect();
        let (other, keep, ld, fresh) = (
            cache.path().join("other"),
            dirs[0].clone(),
            dirs[0].join("run-1-1"),
            dirs[0].join("run-2-2"),
        );
        [&other, &ld, &fresh]
            .iter()
            .for_each(|d| fs::create_dir_all(d).unwrap());
        #[cfg(unix)]
        let f = fs::File::open(&ld).unwrap();
        #[cfg(windows)]
        let f = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .custom_flags(0x0200_0000)
                .open(&ld)
                .unwrap()
        };
        f.set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        drop(f);
        prune(cache.path(), &keep);
        let l: Vec<_> = dirs.iter().map(|d| d.exists()).collect();
        assert!(
            l[0] && l.iter().filter(|x| **x).count() == MAX_PROJECTS
                && !l[1]
                && !l[2]
                && !l[3]
                && l[4]
                && other.exists()
                && !ld.exists()
                && fresh.exists()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_saved_while_the_format_is_built_leaves_it_stale() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_dir();
        let p = lemma_core::canonicalize(dir.path()).unwrap();
        let (src, pl) = (p.join("pdflatex.src"), p.join("pdflatex"));
        fs::write(&src, "#!/bin/sh\nproject=${TEXINPUTS#.:}\nproject=${project%%:*}\necho fmt > lemma-fmt.fmt\n\
            printf 'PWD %s\\nINPUT %s/macros.tex\\n' \"$(pwd -P)\" \"$project\" > lemma-fmt.fls\n\
            [ -f \"$project/save-while-built\" ] && sleep 0.1 && echo '\\def\\x{new}' > \"$project/macros.tex\"\nexit 0\n").unwrap();
        assert!(
            std::process::Command::new("cp")
                .args([&src, &pl])
                .status()
                .is_ok_and(|s| s.success())
        );
        fs::set_permissions(&pl, fs::Permissions::from_mode(0o755)).unwrap();
        let (thesis, macros) = (p.join("thesis"), p.join("thesis/macros.tex"));
        fs::create_dir(&thesis).unwrap();
        fs::write(&macros, "\\def\\x{old}\n").unwrap();
        set_mtime(&macros, SystemTime::now() - Duration::from_secs(60));
        let mut prev = Previewer::new(p.join("cache"));
        prev.pdflatex = pl.into_os_string();
        let proj = prev.project_dir(Some(&thesis.join("main.tex")));
        fs::create_dir_all(&proj).unwrap();
        let built = |h| {
            prev.ensure_format(
                &proj,
                &thesis,
                "\\documentclass{article}\n\\input{macros}\n",
                h,
            )
        };
        assert!(built(1).0.is_some() && !built(1).1);
        fs::write(thesis.join("save-while-built"), "").unwrap();
        assert!(built(2).1 && built(2).1);
    }
}
