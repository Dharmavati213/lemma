//! rsT (`rstex`) compiler integration: discovery, `--until-stable` invocation, external tool
//! handback (`bibtex`, `biber`, `makeindex`), stderr protocol parsing, and build-artifact cleanup.

use crate::paths::{normalize, resolve};
use crate::process::{MAX_LOG_BYTES, file_name, root_parts};
use crate::request::{LOG_ENV, outdir_is_root_dir, root_arg};
use crate::{BuildRequest, Engine};
use lemma_core::{DiagSource, Diagnostic, Severity};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Exit code from `rstex --until-stable` when an external tool (`bibtex`, `biber`, `makeindex`)
/// must run before the next pass.
pub(crate) const STATUS_TOOL: i32 = 10;
/// Exit code from `rstex --until-stable` when side files still change after `--max-passes`.
pub(crate) const STATUS_LIMIT: i32 = 11;
/// Maximum number of `STATUS_TOOL` handback rounds in a single build (guards against loops).
pub(crate) const MAX_TOOL_ROUNDS: usize = 5;

/// An external auxiliary program that `rstex --until-stable` asks the editor to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxTool {
    Bibtex,
    Biber,
    Makeindex,
}

impl AuxTool {
    pub fn program_name(self) -> &'static str {
        match self {
            AuxTool::Bibtex => "bibtex",
            AuxTool::Biber => "biber",
            AuxTool::Makeindex => "makeindex",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "bibtex" => Some(AuxTool::Bibtex),
            "biber" => Some(AuxTool::Biber),
            "makeindex" => Some(AuxTool::Makeindex),
            _ => None,
        }
    }

    /// Matches `latexmk` semantics: BibTeX exits `1` for warnings (which still allows TeX to
    /// continue), while biber and makeindex only succeed on exit code `0`.
    pub fn succeeded(self, exit_code: Option<i32>) -> bool {
        match self {
            AuxTool::Bibtex => matches!(exit_code, Some(0 | 1)),
            AuxTool::Biber | AuxTool::Makeindex => exit_code == Some(0),
        }
    }
}

/// One `rstex: until-stable: tool=... reason=... file=...` directive parsed from stderr.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRequest {
    pub tool: AuxTool,
    pub reason: String,
    pub file: String,
}

/// Resolves the configured `rstex` path:
/// 1. Explicit path or `PATH` lookup via [`lemma_core::process::find_in_path`].
/// 2. For a bare name (no path separators), also checks beside the current executable.
pub fn resolve_rstex(configured: &Path) -> Option<PathBuf> {
    if configured.as_os_str().is_empty() {
        return None;
    }
    if let Some(found) = lemma_core::process::find_in_path(configured.as_os_str()) {
        return Some(found);
    }
    if configured.components().count() == 1
        && let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        return lemma_core::process::program_file(&dir.join(configured));
    }
    None
}

/// The arguments (without the program) and extra environment for `rstex --until-stable`:
///
/// ```text
/// max_print_line=10000 error_line=254 half_error_line=238 \
/// rstex -progname=pdflatex --until-stable -synctex=1 -interaction=nonstopmode \
///       -file-line-error -recorder -output-directory=<outdir> ./<root file name>
/// ```
///
/// When `forced` is true, sets `RSTEX_NO_SHORTCUT=1` so `rstex` runs a pass even when nothing
/// changed since the previous build.
pub fn command_line(req: &BuildRequest, forced: bool) -> (Vec<OsString>, Vec<(String, String)>) {
    let mut outdir = OsString::from("-output-directory=");
    outdir.push(&req.outdir);
    let args = vec![
        OsString::from("-progname=pdflatex"),
        OsString::from("--until-stable"),
        OsString::from("-synctex=1"),
        OsString::from("-interaction=nonstopmode"),
        OsString::from("-file-line-error"),
        OsString::from("-recorder"),
        outdir,
        root_arg(req),
    ];
    let mut env: Vec<(String, String)> = LOG_ENV
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    if forced {
        env.push(("RSTEX_NO_SHORTCUT".to_owned(), "1".to_owned()));
    }
    (args, env)
}

/// Parses `rstex: until-stable: tool=<name> reason=<why> file=<path>` lines from `stderr`.
pub(crate) fn parse_tool_requests(stderr: &str) -> Vec<ToolRequest> {
    let mut out = Vec::new();
    for line in stderr.lines() {
        let Some(rest) = line.strip_prefix("rstex: until-stable: tool=") else {
            continue;
        };
        let Some((tool_name, rest)) = rest.split_once(" reason=") else {
            continue;
        };
        let Some((reason, file)) = rest.split_once(" file=") else {
            continue;
        };
        let Some(tool) = AuxTool::parse(tool_name) else {
            continue;
        };
        if !file.is_empty() {
            out.push(ToolRequest {
                tool,
                reason: reason.to_owned(),
                file: file.to_owned(),
            });
        }
    }
    out
}

/// Parses `file=<path>` from `rstex: until-stable: passes=N result=limit file=<path>`.
pub(crate) fn parse_limit_file(stderr: &str) -> Option<&str> {
    stderr.lines().rev().find_map(|line| {
        let rest = line.strip_prefix("rstex: until-stable: passes=")?;
        let (_, file) = rest.split_once(" result=limit file=")?;
        let file = file.trim();
        (!file.is_empty()).then_some(file)
    })
}

/// Parses `rstex: the format <name> did not build: see <log>` from `stderr`.
pub(crate) fn parse_format_error(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .find(|line| line.starts_with("rstex: the format ") && line.contains("did not build"))
}

/// Builds the command, arguments, and environment for running `tool` inside `out_dir`.
///
/// Mirrors `latexmk`'s environment: runs in `out_dir` with `BIBINPUTS` and `BSTINPUTS` prepending
/// `root_dir` so `.bib` and `.bst` files next to the document are found.
pub(crate) fn tool_command(
    tool: AuxTool,
    file: &str,
    root_dir: &Path,
    out_dir: &Path,
) -> (OsString, Vec<OsString>, Vec<(OsString, OsString)>) {
    let abs_file = resolve(root_dir, Path::new(file));
    let rel = relative_to(&abs_file, out_dir);
    let rel_str = rel.to_string_lossy();
    let args = match tool {
        AuxTool::Bibtex => {
            let target = rel_str.strip_suffix(".aux").unwrap_or(&rel_str);
            vec![OsString::from(target)]
        }
        AuxTool::Biber => vec![OsString::from("--quiet"), rel.into_os_string()],
        AuxTool::Makeindex => vec![OsString::from("-q"), rel.into_os_string()],
    };
    let sep = if cfg!(windows) { ";" } else { ":" };
    let env = ["BIBINPUTS", "BSTINPUTS"]
        .into_iter()
        .map(|var| {
            let mut value = root_dir.as_os_str().to_owned();
            value.push(sep);
            if let Some(existing) = std::env::var_os(var) {
                value.push(existing);
            }
            (OsString::from(var), value)
        })
        .collect();
    (OsString::from(tool.program_name()), args, env)
}

/// Computes `path` relative to `base` (both normalized). Falls back to `path` if they have
/// different roots/prefixes.
fn relative_to(path: &Path, base: &Path) -> PathBuf {
    let path = normalize(path);
    let base = normalize(base);
    if let Ok(stripped) = path.strip_prefix(&base) {
        return stripped.to_path_buf();
    }
    let p_comps: Vec<Component<'_>> = path.components().collect();
    let b_comps: Vec<Component<'_>> = base.components().collect();
    let common = p_comps
        .iter()
        .zip(&b_comps)
        .take_while(|(a, b)| a == b)
        .count();
    if common == 0 {
        return path;
    }
    let mut out = PathBuf::new();
    for comp in &b_comps[common..] {
        if matches!(comp, Component::Normal(_)) {
            out.push("..");
        } else {
            return path;
        }
    }
    for comp in &p_comps[common..] {
        out.push(comp.as_os_str());
    }
    out
}

/// The diagnostic when `rstex` fails (or hits the pass limit, or an external tool fails) without
/// any TeX or `.blg` error in the logs.
pub(crate) fn rstex_failure(
    root: PathBuf,
    exit_code: Option<i32>,
    stderr: &str,
    tail: Option<String>,
) -> Diagnostic {
    let (message, context) = if let Some(line) = parse_format_error(stderr) {
        (
            "rsT could not build its TeX format".to_owned(),
            Some(line.to_owned()),
        )
    } else if exit_code == Some(STATUS_LIMIT) {
        let detail = parse_limit_file(stderr)
            .map(|f| format!(" ({f} kept changing)"))
            .unwrap_or_default();
        (
            format!("Document did not settle after maximum passes{detail}"),
            tail,
        )
    } else {
        (
            match exit_code {
                Some(code) => format!("rstex failed with exit code {code}"),
                None => "rstex was killed by a signal".to_owned(),
            },
            tail,
        )
    };
    Diagnostic {
        path: root,
        line: None,
        severity: Severity::Error,
        message,
        context,
        source: DiagSource::Tex,
    }
}

/// Diagnostic when an auxiliary tool requested by `rstex --until-stable` is missing or failed
/// without leaving diagnostics in `.blg`.
pub(crate) fn tool_failure(
    root: PathBuf,
    tool: AuxTool,
    missing: bool,
    exit_code: Option<i32>,
    tail: Option<String>,
) -> Diagnostic {
    let name = tool.program_name();
    let message = if missing {
        format!("{name} was not found: install it with your TeX distribution")
    } else {
        match exit_code {
            Some(code) => format!("{name} failed with exit code {code}"),
            None => format!("{name} was killed by a signal"),
        }
    };
    Diagnostic {
        path: root,
        line: None,
        severity: Severity::Error,
        message,
        context: tail,
        source: DiagSource::Tex,
    }
}

/// Extensions of per-job generated files removed by [`clean_outputs`]. Never includes `.pdf`,
/// `.synctex.gz`, `.synctex`, `.bbl` (handled conditionally), or source extensions.
const CLEAN_EXTS: &[&str] = &[
    "acn",
    "acr",
    "alg",
    "aux",
    "bbl-SAVE-ERROR",
    "bcf",
    "bcf-SAVE-ERROR",
    "blg",
    "brf",
    "fdb_latexmk",
    "fls",
    "glg",
    "glo",
    "gls",
    "idx",
    "ilg",
    "ind",
    "ist",
    "latexmk.log",
    "loa",
    "lof",
    "log",
    "lol",
    "lot",
    "nav",
    "out",
    "pdf.rstex-tmp",
    "rstex-fls",
    "rstex-state",
    "rstex-tools",
    "rstex.log",
    "rstex.stderr",
    "run.xml",
    "snm",
    "tdo",
    "thm",
    "toc",
    "vrb",
];

/// Extensions that [`clean_outputs`] must never delete even if listed in `.fls`.
const PROTECTED_EXTS: &[&str] = &[
    "tex", "bib", "sty", "cls", "ltx", "dtx", "ins", "bst", "pdf", "gz", "synctex",
];

/// Removes generated build files for `req` in `out_dir`, keeping the PDF, SyncTeX, sources, and
/// any source `.bbl` when `outdir` is the root's directory (matching `latexmk -c` safety rules).
pub(crate) fn clean_outputs(req: &BuildRequest) -> io::Result<()> {
    let (root_dir, stem) = root_parts(&req.root)?;
    let out_dir = resolve(&root_dir, Path::new(&req.outdir));
    if !out_dir.is_dir() {
        return Ok(());
    }
    let in_root_dir = outdir_is_root_dir(req);
    let fls_path = out_dir.join(file_name(stem, "fls"));

    // First remove `OUTPUT` entries recorded by the last build's `.fls` (such as `\include`d
    // `chapters/intro.aux`), staying strictly inside `out_dir` and never touching protected files.
    if let Some(fls) = lemma_core::read_regular_prefix(&fls_path, MAX_LOG_BYTES) {
        let pwd = fls
            .lines()
            .find_map(|l| l.strip_prefix("PWD "))
            .map_or_else(|| root_dir.clone(), PathBuf::from);
        for output in fls.lines().filter_map(|l| l.strip_prefix("OUTPUT ")) {
            let path = resolve(&pwd, Path::new(output));
            if !path.starts_with(&out_dir) || path == req.root {
                continue;
            }
            if is_protected(&path, in_root_dir) {
                continue;
            }
            let _ = fs::remove_file(&path);
        }
    }

    for ext in CLEAN_EXTS {
        let _ = fs::remove_file(out_dir.join(file_name(stem, ext)));
    }
    let _ = fs::remove_file(out_dir.join(file_name(stem, "synctex(busy)")));
    if !in_root_dir {
        let _ = fs::remove_file(out_dir.join(file_name(stem, "bbl")));
    }
    Ok(())
}

/// Removes rsT-specific state files (`<stem>.rstex-*`, `<stem>.rstex.log`) after a `latexmk -c`
/// clean so switching between compilers never leaves stale rsT driver state behind.
pub(crate) fn clean_rstex_state_files(req: &BuildRequest) {
    let Ok((root_dir, stem)) = root_parts(&req.root) else {
        return;
    };
    let out_dir = resolve(&root_dir, Path::new(&req.outdir));
    for ext in [
        "rstex-state",
        "rstex-tools",
        "rstex-fls",
        "rstex.log",
        "rstex.stderr",
        "pdf.rstex-tmp",
    ] {
        let _ = fs::remove_file(out_dir.join(file_name(stem, ext)));
    }
}

fn is_protected(path: &Path, in_root_dir: bool) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if PROTECTED_EXTS.iter().any(|p| ext.eq_ignore_ascii_case(p)) {
        return true;
    }
    in_root_dir && ext.eq_ignore_ascii_case("bbl")
}

/// Whether `req` is eligible for `rstex` (pdfLaTeX only; LuaLaTeX, XeLaTeX and `latexmkrc`
/// projects always use `latexmk`).
pub(crate) fn supports_engine(engine: Engine) -> bool {
    engine == Engine::PdfLatex
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Compiler;
    use std::time::Duration;

    fn req() -> BuildRequest {
        BuildRequest {
            root: PathBuf::from("/home/u/thesis/main.tex"),
            engine: Engine::PdfLatex,
            outdir: ".build".into(),
            mirror_dirs: Vec::new(),
            timeout: Duration::from_secs(180),
            compiler: Compiler::Rstex,
            rstex: PathBuf::from("rstex"),
            latexmk: PathBuf::from("latexmk"),
        }
    }

    #[test]
    fn command_line_matches_lemma_rstex_contract() {
        let (args, env) = command_line(&req(), false);
        let args: Vec<String> = args
            .into_iter()
            .map(|a| a.into_string().expect("utf-8"))
            .collect();
        assert_eq!(
            args,
            [
                "-progname=pdflatex",
                "--until-stable",
                "-synctex=1",
                "-interaction=nonstopmode",
                "-file-line-error",
                "-recorder",
                "-output-directory=.build",
                "./main.tex",
            ]
        );
        assert_eq!(
            env,
            [
                ("max_print_line".to_owned(), "10000".to_owned()),
                ("error_line".to_owned(), "254".to_owned()),
                ("half_error_line".to_owned(), "238".to_owned()),
            ]
        );
        let (_, forced_env) = command_line(&req(), true);
        assert!(forced_env.contains(&("RSTEX_NO_SHORTCUT".to_owned(), "1".to_owned())));
    }

    #[test]
    fn parses_tool_requests_including_spaces() {
        let stderr = "\
rstex: building the format pdflatex
rstex: until-stable: tool=bibtex reason=citations-changed file=.build/my thesis.aux
rstex: until-stable: tool=makeindex reason=idx-changed file=.build/my thesis.idx
rstex: until-stable: passes=1 result=tool
";
        let tools = parse_tool_requests(stderr);
        assert_eq!(
            tools,
            vec![
                ToolRequest {
                    tool: AuxTool::Bibtex,
                    reason: "citations-changed".into(),
                    file: ".build/my thesis.aux".into(),
                },
                ToolRequest {
                    tool: AuxTool::Makeindex,
                    reason: "idx-changed".into(),
                    file: ".build/my thesis.idx".into(),
                },
            ]
        );
    }

    #[test]
    fn parses_limit_and_format_errors() {
        let limit = "rstex: until-stable: pass=4 changed=1 file=.build/main.aux\n\
                     rstex: until-stable: passes=5 result=limit file=.build/main.aux\n";
        assert_eq!(parse_limit_file(limit), Some(".build/main.aux"));
        assert_eq!(
            parse_limit_file("rstex: until-stable: passes=1 result=stable\n"),
            None
        );

        let fmt = "rstex: the format pdflatex did not build: see /tmp/fmt.log\n";
        assert_eq!(
            parse_format_error(fmt),
            Some("rstex: the format pdflatex did not build: see /tmp/fmt.log")
        );
    }

    #[test]
    fn builds_tool_commands_relative_to_outdir() {
        let root_dir = Path::new("/proj");
        let out_dir = Path::new("/proj/.build");
        let (prog, args, env) = tool_command(AuxTool::Bibtex, ".build/main.aux", root_dir, out_dir);
        assert_eq!(prog, "bibtex");
        assert_eq!(args, [OsString::from("main")]);
        assert!(
            env.iter()
                .any(|(k, v)| k == "BIBINPUTS" && v.to_string_lossy().starts_with("/proj"))
        );
        assert!(
            env.iter()
                .any(|(k, v)| k == "BSTINPUTS" && v.to_string_lossy().starts_with("/proj"))
        );

        let (prog, args, _) = tool_command(AuxTool::Biber, ".build/main.bcf", root_dir, out_dir);
        assert_eq!(prog, "biber");
        assert_eq!(
            args,
            [OsString::from("--quiet"), OsString::from("main.bcf")]
        );

        let (prog, args, _) = tool_command(AuxTool::Makeindex, "main.idx", root_dir, root_dir);
        assert_eq!(prog, "makeindex");
        assert_eq!(args, [OsString::from("-q"), OsString::from("main.idx")]);
    }
}
