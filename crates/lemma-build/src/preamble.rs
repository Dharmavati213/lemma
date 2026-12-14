//! Precompiled preambles (`[build] fast_preamble`).
use crate::process::{
    Build, BuildStatus, Canceller, MAX_LOG_BYTES, file_name, read_capped, root_parts,
};
use crate::{BuildRequest, Engine, log_env, norm, resolve};
use lemma_core::{Diagnostic, fnv1a64};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static RECORD_SEQ: AtomicU64 = AtomicU64::new(0);
static DUMPING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
type DiagCacheKey = (PathBuf, PathBuf, SystemTime, u64);
static DIAG_CACHE: Mutex<Vec<(DiagCacheKey, Vec<Diagnostic>)>> = Mutex::new(Vec::new());

const NAME: &str = "lemma-preamble";
const DIR: &str = ".lemma-preamble";
const RECORD_VERSION: &str = "lemma-preamble 2";
const PDFLATEX: &str = "pdflatex";
const UNDUMPABLE: &str = "\\makeindex \\makeglossaries \\makenoidxglossaries \\makenomenclature \\immediate \\openout \\write18 \\ShellEscape \\pdfximage \\pdfobj \\pdfinfo \\pdfcatalog \\includegraphics \\includepdf \\tikzexternalize \\externaldocument \\externalcitedocument {minted} {pythontex} {svg} {shellesc}";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

crate::pub_types! {
    #[derive(Debug)]
    pub enum Preamble { Current(Format), Stale, Unsupported }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Format { dir: PathBuf, log: PathBuf }
    struct Plan { root: PathBuf, out_dir: PathBuf, dir: PathBuf, hash: u64 }
    #[derive(Debug, PartialEq, Eq)]
    struct Record { root: PathBuf, hash: u64, ok: bool, inputs: Vec<(PathBuf, Option<(u64, u128)>)> }
}

impl Format {
    pub fn log(&self) -> &Path {
        &self.log
    }
    pub(crate) fn apply(&self, args: &mut Vec<OsString>, env: &mut Vec<(String, String)>) {
        let at = usize::from(args.first().is_some_and(|a| a == "-pdf"));
        args.insert(at, format!("-pdflatex={PDFLATEX} -fmt={NAME} %O %S").into());
        let mut path = format!("{}:", self.dir.display());
        if let Ok(user) = std::env::var("TEXFORMATS") {
            path.push_str(&user);
        }
        env.push(("TEXFORMATS".to_owned(), path));
    }
}

pub(crate) fn cached_preamble_diagnostics(
    log_path: &Path,
    root_dir: &Path,
) -> Option<Vec<Diagnostic>> {
    let meta = fs::metadata(log_path).ok()?;
    let key = (
        log_path.to_path_buf(),
        root_dir.to_path_buf(),
        meta.modified().ok()?,
        meta.len(),
    );
    if let Some((_, d)) = lock(&DIAG_CACHE).iter().find(|(k, _)| *k == key) {
        return Some(d.clone());
    }
    let log = read_capped(log_path, MAX_LOG_BYTES)?;
    let mut diags =
        crate::parse_log(&log, root_dir, &|p: &Path| root_dir.join(p).is_file()).diagnostics;
    diags.retain(|d| !d.message.starts_with("No pages of output"));
    let mut cache = lock(&DIAG_CACHE);
    if let Some(e) = cache.iter_mut().find(|(k, _)| k.0 == key.0 && k.1 == key.1) {
        *e = (key, diags.clone());
    } else {
        if cache.len() >= 8 {
            cache.remove(0);
        }
        cache.push((key, diags.clone()));
    }
    Some(diags)
}

fn preamble_for_plan(plan: &Plan) -> Preamble {
    let Some(rec) = Record::read(&plan.dir.join(format!("{NAME}.record"))) else {
        return Preamble::Stale;
    };
    if rec.hash != plan.hash || !rec.inputs_unchanged() {
        return Preamble::Stale;
    }
    if !rec.ok {
        return Preamble::Unsupported;
    }
    if !plan.dir.join(format!("{NAME}.fmt")).is_file() {
        return Preamble::Stale;
    }
    Preamble::Current(Format {
        log: plan.dir.join(format!("{NAME}.log")),
        dir: plan.dir.clone(),
    })
}
pub fn preamble_for(req: &BuildRequest) -> Preamble {
    Plan::of(req).map_or(Preamble::Unsupported, |p| preamble_for_plan(&p))
}
pub fn dump_preamble(req: &BuildRequest) -> io::Result<bool> {
    dump_preamble_with(req, |_| {})
}

pub fn dump_preamble_with(
    req: &BuildRequest,
    on_start: impl FnOnce(Canceller),
) -> io::Result<bool> {
    let Some(plan) = Plan::of(req) else {
        return Ok(false);
    };
    if !matches!(preamble_for_plan(&plan), Preamble::Stale) {
        return Ok(false);
    }
    let Some(_guard) = DumpGuard::take(&plan.dir) else {
        return Ok(false);
    };
    fs::create_dir_all(&plan.dir)?;
    if let Some(formats) = plan.dir.parent() {
        remove_orphans(formats);
    }
    let (root_dir, stem) = root_parts(&plan.root)?;
    let arg = |pfx: &str, val: &std::ffi::OsStr| {
        let mut s = OsString::from(pfx);
        s.push(val);
        s
    };
    let args: Vec<OsString> = vec![
        "-ini".into(),
        "-interaction=nonstopmode".into(),
        "-halt-on-error".into(),
        "-recorder".into(),
        arg("-output-directory=", plan.dir.as_os_str()),
        arg("-jobname=", stem),
        "&pdflatex".into(),
        "mylatexformat.ltx".into(),
        arg("./", plan.root.file_name().unwrap_or_default()),
    ];
    let (out, record) = (
        plan.dir.join(format!("{NAME}.out")),
        plan.dir.join(format!("{NAME}.record")),
    );
    let started = SystemTime::now();
    let mut dump = match Build::launch_program(req, Path::new(PDFLATEX), &args, log_env(), &out) {
        Ok(d) => d,
        Err(e) => {
            let _ = Record {
                root: plan.root,
                hash: plan.hash,
                ok: false,
                inputs: Vec::new(),
            }
            .write(&record);
            return Err(e);
        }
    };
    on_start(dump.canceller());
    let (status, _, _) = dump.wait_for_exit();
    drop(dump);
    let dumped = plan.dir.join(file_name(stem, "fmt"));
    if status == BuildStatus::Cancelled {
        let _ = fs::remove_file(&dumped);
        return Ok(false);
    }
    let inputs = read_inputs(
        &plan.dir.join(file_name(stem, "fls")),
        &root_dir,
        &plan.root,
    );
    let ok = status == BuildStatus::Success
        && dumped.is_file()
        && !inputs.iter().any(|p| p.starts_with(&plan.out_dir));
    let stamped: Vec<_> = inputs.into_iter().map(|p| (stamp(&p), p)).collect();
    let now = SystemTime::now();
    let changed = stamped
        .iter()
        .filter(|(_, p)| !p.starts_with(&plan.out_dir))
        .any(|(st, _)| st.is_some_and(|(_, m)| saved_between(m, started, now)));
    if changed || Plan::of(req).is_none_or(|cur| cur.hash != plan.hash) {
        let _ = fs::remove_file(&dumped);
        return Ok(false);
    }
    if ok {
        fs::rename(&dumped, plan.dir.join(format!("{NAME}.fmt")))?;
        fs::rename(
            plan.dir.join(file_name(stem, "log")),
            plan.dir.join(format!("{NAME}.log")),
        )?;
    } else {
        let _ = fs::remove_file(&dumped);
    }
    let inputs = stamped.into_iter().map(|(st, p)| (p, st)).collect();
    Record {
        root: plan.root,
        hash: plan.hash,
        ok,
        inputs,
    }
    .write(&record)?;
    Ok(ok)
}

pub fn saved_between(mtime: u128, from: SystemTime, to: SystemTime) -> bool {
    const SECOND: u128 = Duration::from_secs(1).as_nanos();
    let ns = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let coarse = if mtime.is_multiple_of(SECOND) {
        2 * SECOND
    } else {
        0
    };
    (ns(from).saturating_sub(coarse)..=ns(to)).contains(&mtime)
}

fn remove_orphans(formats: &Path) {
    if !fs::symlink_metadata(formats).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(entries) = fs::read_dir(formats) else {
        return;
    };
    for entry in entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
    {
        let dir = entry.path();
        if let Some(rec) = Record::read(&dir.join(format!("{NAME}.record")))
            && matches!(fs::metadata(&rec.root), Err(e) if e.kind() == io::ErrorKind::NotFound)
            && let Some(_guard) = DumpGuard::take(&dir)
        {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

pub fn give_up(req: &BuildRequest) {
    let Some(plan) = Plan::of(req) else { return };
    let path = plan.dir.join(format!("{NAME}.record"));
    if let Some(mut rec) = Record::read(&path) {
        rec.ok = false;
        let _ = rec.write(&path);
    }
    let _ = fs::remove_file(plan.dir.join(format!("{NAME}.fmt")));
}
pub fn clear_preamble(req: &BuildRequest) {
    if let Ok((root_dir, stem)) = root_parts(&req.root) {
        let _ = fs::remove_dir_all(root_dir.join(&req.outdir).join(DIR).join(stem));
    }
}
pub fn format_failed(req: &BuildRequest) -> bool {
    let Ok((root_dir, stem)) = root_parts(&req.root) else {
        return false;
    };
    let log = root_dir
        .join(&req.outdir)
        .join(file_name(stem, "latexmk.log"));
    read_capped(&log, MAX_LOG_BYTES).is_some_and(|out| {
        [
            "I can't find the format file",
            "Fatal format file error",
            "Could not undump",
        ]
        .iter()
        .any(|m| out.contains(m))
    })
}

impl Plan {
    fn of(req: &BuildRequest) -> Option<Plan> {
        if cfg!(windows) || req.engine != Engine::PdfLatex || req.uses_rstex() {
            return None;
        }
        let root = norm(&std::path::absolute(&req.root).ok()?);
        let name = root.file_name()?.to_str()?;
        let safe = name.ends_with(".tex")
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        let root_dir = safe.then(|| root.parent()).flatten()?;
        if has_latexmkrc(root_dir) {
            return None;
        }
        let out_dir = norm(&resolve(root_dir, Path::new(&req.outdir)));
        let dir = out_dir.join(DIR).join(root.file_stem()?);
        if dir
            .to_str()?
            .contains([':', ';', '!', '$', '{', '}', '~', '\n'])
        {
            return None;
        }
        let pre = read_preamble(&root)?;
        Some(Plan {
            hash: fnv1a64(&[name.as_bytes(), &[0], pre.as_bytes()]),
            root,
            out_dir,
            dir,
        })
    }
}

fn check_preamble_line(line: &str, class: &mut bool) -> Option<bool> {
    let code = lemma_core::comment_start(line).map_or(line, |at| &line[..at]);
    if UNDUMPABLE.split(' ').any(|c| code.contains(c)) {
        return Some(false);
    }
    *class |= code.contains("\\documentclass");
    code.contains("\\begin{document}").then_some(*class)
}
fn read_preamble(path: &Path) -> Option<String> {
    let mut reader = BufReader::new(File::open(path).ok()?);
    let (mut out, mut raw, mut class) = (String::new(), Vec::new(), false);
    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw).ok()? == 0 {
            return None;
        }
        let line = String::from_utf8_lossy(&raw);
        let done = check_preamble_line(&line, &mut class);
        out.push_str(&line);
        if let Some(ok) = done {
            return ok.then_some(out);
        }
    }
}
fn has_latexmkrc(dir: &Path) -> bool {
    let mut files = vec![dir.join("latexmkrc"), dir.join(".latexmkrc")];
    if let Some(h) = std::env::var_os("HOME").map(PathBuf::from) {
        files.extend([h.join(".latexmkrc"), h.join(".config/latexmk/latexmkrc")]);
    }
    if let Some(c) = std::env::var_os("XDG_CONFIG_HOME") {
        files.push(PathBuf::from(c).join("latexmk/latexmkrc"));
    }
    files.iter().any(|f| f.is_file())
}
fn read_inputs(fls: &Path, root_dir: &Path, root: &Path) -> Vec<PathBuf> {
    let Ok(bytes) = fs::read(fls) else {
        return Vec::new();
    };
    let (mut pwd, mut seen, mut inputs) = (root_dir.to_path_buf(), HashSet::new(), Vec::new());
    for line in String::from_utf8_lossy(&bytes).lines() {
        if let Some(d) = line.strip_prefix("PWD ") {
            pwd = PathBuf::from(d);
        } else if let Some(f) = line.strip_prefix("INPUT ") {
            let path = norm(&resolve(&pwd, Path::new(f)));
            if path != root && seen.insert(path.clone()) {
                inputs.push(path);
            }
        }
    }
    inputs
}
fn stamp(path: &Path) -> Option<(u64, u128)> {
    let m = fs::metadata(path).ok()?;
    Some((
        m.len(),
        m.modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    ))
}

impl Record {
    fn read(path: &Path) -> Option<Record> {
        let text = fs::read_to_string(path).ok()?;
        let mut lines = text.lines();
        (lines.next()? == RECORD_VERSION).then_some(())?;
        let root = PathBuf::from(lines.next()?.strip_prefix("root ")?);
        let hash = u64::from_str_radix(lines.next()?.strip_prefix("hash ")?, 16).ok()?;
        let ok = match lines.next()? {
            "ok" => true,
            "failed" => false,
            _ => return None,
        };
        let mut inputs = Vec::new();
        for line in lines {
            let mut f = line.splitn(3, ' ');
            let (len, modified, p) = (f.next()?, f.next()?, f.next()?);
            let st = if (len, modified) == ("-", "-") {
                None
            } else {
                Some((len.parse().ok()?, modified.parse().ok()?))
            };
            inputs.push((PathBuf::from(p), st));
        }
        Some(Record {
            root,
            hash,
            ok,
            inputs,
        })
    }
    fn write(&self, path: &Path) -> io::Result<()> {
        let ok = if self.ok { "ok" } else { "failed" };
        let mut text = format!(
            "{RECORD_VERSION}\nroot {}\nhash {:016x}\n{ok}\n",
            self.root.display(),
            self.hash
        );
        for (input, st) in &self.inputs {
            let _ = match st {
                Some((l, m)) => writeln!(text, "{l} {m} {}", input.display()),
                None => writeln!(text, "- - {}", input.display()),
            };
        }
        let seq = RECORD_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("record-{}-{seq}.tmp", std::process::id()));
        fs::write(&temp, text)?;
        if let Err(e) = fs::rename(&temp, path) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        Ok(())
    }
    fn inputs_unchanged(&self) -> bool {
        self.inputs.iter().all(|(p, was)| stamp(p) == *was)
    }
}

struct DumpGuard(PathBuf);
impl DumpGuard {
    fn take(dir: &Path) -> Option<Self> {
        let mut g = lock(&DUMPING);
        (!g.iter().any(|d| d == dir)).then(|| {
            g.push(dir.to_path_buf());
            Self(dir.to_path_buf())
        })
    }
}
impl Drop for DumpGuard {
    fn drop(&mut self) {
        lock(&DUMPING).retain(|d| *d != self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compiler, test_req};
    fn preamble(text: &str) -> Option<&str> {
        let (mut end, mut class) = (0, false);
        for line in text.split_inclusive('\n') {
            end += line.len();
            if let Some(ok) = check_preamble_line(line, &mut class) {
                return ok.then(|| &text[..end]);
            }
        }
        None
    }
    #[test]
    fn preamble_records_and_format_checks() {
        let t = "\\documentclass{article}\n\\usepackage{amsmath}\n\\begin{document}\nHi\n";
        assert_eq!(
            preamble(t),
            Some("\\documentclass{article}\n\\usepackage{amsmath}\n\\begin{document}\n")
        );
        assert_eq!(preamble("\\input{setup}\n\\begin{document}\n"), None);
        let with = |l: &str| format!("\\documentclass{{article}}\n{l}\n\\begin{{document}}\n");
        for l in [
            "\\makeindex",
            "\\makeglossaries",
            "\\immediate\\openout",
            "\\usepackage{minted}",
            "50\\% \\makeindex",
        ] {
            assert_eq!(preamble(&with(l)), None);
        }
        assert!(
            preamble(&with("% \\makeindex")).is_some()
                && preamble(&with("\\\\% \\makeindex")).is_some()
        );
        let dir = tempfile::tempdir().unwrap();
        let sty = dir.path().join("my style.sty");
        fs::write(&sty, "\\def\\x{1}").unwrap();
        let rec = Record {
            root: dir.path().join("main.tex"),
            hash: 0x0123_4567_89ab_cdef,
            ok: true,
            inputs: vec![
                (sty.clone(), stamp(&sty)),
                (dir.path().join("gone.cfg"), None),
            ],
        };
        let path = dir.path().join("lemma-preamble.record");
        rec.write(&path).unwrap();
        let read = Record::read(&path).unwrap();
        assert!(read == rec && read.inputs_unchanged());
        fs::write(&sty, "\\def\\x{22}").unwrap();
        assert!(!read.inputs_unchanged());
        let (fls, fmt_p) = (
            dir.path().join("main.fls"),
            dir.path().join("texmf/pdflatex.fmt"),
        );
        let fls_s = format!(
            "PWD {}\nINPUT {}\nINPUT ./main.tex\nINPUT ./setup.tex\nOUTPUT main.log\n",
            dir.path().display(),
            fmt_p.display()
        );
        fs::write(&fls, fls_s).unwrap();
        assert_eq!(
            read_inputs(&fls, dir.path(), &dir.path().join("main.tex")),
            [fmt_p, dir.path().join("setup.tex")]
        );
        let ns = |ms| Duration::from_millis(ms).as_nanos();
        let (from, to) = (
            UNIX_EPOCH + Duration::from_millis(100_250),
            UNIX_EPOCH + Duration::from_secs(102),
        );
        assert!(saved_between(ns(101_500), from, to) && saved_between(ns(99_000), from, to));
        assert!(!saved_between(ns(100_249), from, to) && !saved_between(ns(98_000), from, to));
        let fmt = Format {
            dir: "/p/.build/.lemma-preamble".into(),
            log: "/p/.build/.lemma-preamble/lemma-preamble.log".into(),
        };
        let (mut args, mut env) = (vec!["-pdf".into()], Vec::new());
        fmt.apply(&mut args, &mut env);
        assert!(
            args[1] == "-pdflatex=pdflatex -fmt=lemma-preamble %O %S"
                && env[0].0 == "TEXFORMATS"
                && env[0].1.starts_with("/p/.build/.lemma-preamble:")
        );
        let req = test_req(
            dir.path().join("main.tex"),
            Engine::PdfLatex,
            Compiler::Latexmk,
        );
        fs::create_dir(dir.path().join(".build")).unwrap();
        for (said, failed) in [
            ("I can't find the format file `x.fmt'!", true),
            ("Fatal format file error", true),
            ("Could not undump", true),
            ("Undefined control sequence", false),
        ] {
            fs::write(dir.path().join(".build/main.latexmk.log"), said).unwrap();
            assert_eq!(format_failed(&req), failed);
        }
    }

    #[cfg(unix)]
    #[test]
    fn dump_orphans_and_concurrent_save() {
        use std::os::unix::fs::PermissionsExt;
        let fake = |who: &str| {
            format!(
                "#!/bin/sh\nfor a; do case $a in -output-directory=*) out=${{a#*=}};; -jobname=*) job=${{a#*=}};; esac; done\n\
                     printf 'PWD %s\\nINPUT ./macros.sty\\nINPUT ./main.tex\\n' \"$(pwd -P)\" > \"$out/$job.fls\"\n\
                     echo {who} > \"$out/$job.fmt\"\necho log > \"$out/$job.log\"\n"
            )
        };
        let p = if let Some(dir) = std::env::var_os("LEMMA_PREAMBLE_TEST_DIR") {
            PathBuf::from(dir)
        } else {
            let dir = tempfile::tempdir().unwrap();
            let p = lemma_core::canonicalize(dir.path()).unwrap();
            let bin = fake("bin/pdflatex")
                + "[ -f save-during-dump ] && sleep 0.1 && echo '\\def\\x{new}' > macros.sty\nexit 0\n";
            for (path, script) in [
                ("other-tex/latexmk", "#!/bin/sh\nexit 1\n"),
                ("other-tex/pdflatex", &fake("other-tex/pdflatex")),
                ("bin/pdflatex", &bin),
            ] {
                let (dst, src) = (p.join(path), p.join("script.src"));
                fs::create_dir_all(dst.parent().unwrap()).unwrap();
                fs::write(&src, script).unwrap();
                assert!(
                    std::process::Command::new("cp")
                        .args([&src, &dst])
                        .status()
                        .is_ok_and(|s| s.success())
                );
                fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
            }
            let mut path = p.join("bin").into_os_string();
            path.push(":");
            path.push(std::env::var_os("PATH").unwrap_or_default());
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "preamble::tests::dump_orphans_and_concurrent_save",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env("LEMMA_PREAMBLE_TEST_DIR", &p)
                .env("PATH", path)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        };
        fs::write(p.join("main.tex"), "\\documentclass{article}\n\\usepackage{macros}\n\\begin{document}\nx\n\\end{document}\n").unwrap();
        let macros = p.join("macros.sty");
        fs::write(&macros, "\\def\\x{old}\n").unwrap();
        File::options()
            .write(true)
            .open(&macros)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        let mut req = test_req(p.join("main.tex"), Engine::PdfLatex, Compiler::Latexmk);
        req.latexmk = p.join("other-tex/latexmk");
        if Plan::of(&req).is_none() {
            return;
        }
        assert!(dump_preamble(&req).unwrap());
        let Preamble::Current(fmt) = preamble_for(&req) else {
            panic!("expected current")
        };
        assert_eq!(
            fs::read_to_string(fmt.dir.join(format!("{NAME}.fmt")))
                .unwrap()
                .trim(),
            "bin/pdflatex"
        );
        let old = p.join(".build/.lemma-preamble/main");
        fs::rename(&req.root, p.join("thesis.tex")).unwrap();
        req.root = p.join("thesis.tex");
        assert!(
            dump_preamble(&req).unwrap()
                && !old.exists()
                && matches!(preamble_for(&req), Preamble::Current(_))
        );
        fs::write(&req.root, "\\documentclass{article}\n\\usepackage{macros}\n\\newcommand\\y{y}\n\\begin{document}\nx\n\\end{document}\n").unwrap();
        fs::write(p.join("save-during-dump"), "").unwrap();
        let _ = dump_preamble(&req).unwrap();
        assert!(matches!(preamble_for(&req), Preamble::Stale));
        let (formats, outside) = (p.join(".build/.lemma-preamble"), p.join("outside"));
        fs::create_dir_all(outside.join("gone")).unwrap();
        fs::write(outside.join("gone/lemma-preamble.fmt"), "fmt").unwrap();
        Record {
            root: p.join("gone.tex"),
            hash: 1,
            ok: true,
            inputs: Vec::new(),
        }
        .write(&outside.join("gone/lemma-preamble.record"))
        .unwrap();
        std::os::unix::fs::symlink(outside.join("gone"), formats.join("link")).unwrap();
        remove_orphans(&formats);
        assert!(outside.join("gone/lemma-preamble.fmt").is_file());
    }
}
