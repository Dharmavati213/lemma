//! rsT (`rstex`) compiler integration: discovery, `--until-stable`, tool handback, and cleanup.
use crate::process::{MAX_LOG_BYTES, file_name, root_parts};
use crate::request::{outdir_is_root_dir, root_arg};
use crate::{BuildRequest, Engine, diag, log_env, norm, resolve};
use lemma_core::{DiagSource, Diagnostic, Severity};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::{fs, io};

pub(crate) const STATUS_TOOL: i32 = 10;
pub(crate) const STATUS_LIMIT: i32 = 11;
pub(crate) const MAX_TOOL_ROUNDS: usize = 5;

crate::pub_types! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum AuxTool { Bibtex, Biber, Makeindex }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ToolRequest { pub tool: AuxTool, pub reason: String, pub file: String }
}

impl AuxTool {
    pub fn program_name(self) -> &'static str {
        match self {
            Self::Bibtex => "bibtex",
            Self::Biber => "biber",
            Self::Makeindex => "makeindex",
        }
    }
    fn parse(name: &str) -> Option<Self> {
        match name {
            "bibtex" => Some(Self::Bibtex),
            "biber" => Some(Self::Biber),
            "makeindex" => Some(Self::Makeindex),
            _ => None,
        }
    }
    pub fn succeeded(self, code: Option<i32>) -> bool {
        matches!((self, code), (Self::Bibtex, Some(0 | 1)) | (_, Some(0)))
    }
}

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

pub fn command_line(req: &BuildRequest, forced: bool) -> (Vec<OsString>, Vec<(String, String)>) {
    let mut outdir = OsString::from("-output-directory=");
    outdir.push(&req.outdir);
    let mut args: Vec<OsString> =
        "-progname=pdflatex --until-stable -synctex=1 -interaction=nonstopmode -file-line-error -recorder"
            .split(' ')
            .map(OsString::from)
            .collect();
    args.extend([outdir, root_arg(req)]);
    let mut env = log_env();
    if forced {
        env.push(("RSTEX_NO_SHORTCUT".into(), "1".into()));
    }
    (args, env)
}

pub(crate) fn parse_tool_requests(stderr: &str) -> Vec<ToolRequest> {
    stderr
        .lines()
        .filter_map(|line| {
            let (name, rest) = line
                .strip_prefix("rstex: until-stable: tool=")?
                .split_once(" reason=")?;
            let (reason, file) = rest.split_once(" file=")?;
            let tool = AuxTool::parse(name)?;
            (!file.is_empty()).then(|| ToolRequest {
                tool,
                reason: reason.into(),
                file: file.into(),
            })
        })
        .collect()
}
pub(crate) fn parse_limit_file(stderr: &str) -> Option<&str> {
    stderr.lines().rev().find_map(|l| {
        let (_, f) = l
            .strip_prefix("rstex: until-stable: passes=")?
            .split_once(" result=limit file=")?;
        let f = f.trim();
        (!f.is_empty()).then_some(f)
    })
}
pub(crate) fn parse_format_error(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .find(|l| l.starts_with("rstex: the format ") && l.contains("did not build"))
}

pub(crate) fn tool_command(
    tool: AuxTool,
    file: &str,
    root_dir: &Path,
    out_dir: &Path,
) -> (OsString, Vec<OsString>, Vec<(OsString, OsString)>) {
    let rel = relative_to(&resolve(root_dir, Path::new(file)), out_dir);
    let args = match tool {
        AuxTool::Bibtex => {
            let s = rel.to_string_lossy();
            vec![OsString::from(s.strip_suffix(".aux").unwrap_or(&s))]
        }
        AuxTool::Biber => vec![OsString::from("--quiet"), rel.into_os_string()],
        AuxTool::Makeindex => vec![OsString::from("-q"), rel.into_os_string()],
    };
    let sep = if cfg!(windows) { ";" } else { ":" };
    let env = ["BIBINPUTS", "BSTINPUTS"]
        .into_iter()
        .map(|var| {
            let mut val = root_dir.as_os_str().to_owned();
            val.push(sep);
            if let Some(existing) = std::env::var_os(var) {
                val.push(existing);
            }
            (OsString::from(var), val)
        })
        .collect();
    (OsString::from(tool.program_name()), args, env)
}

fn relative_to(path: &Path, base: &Path) -> PathBuf {
    let (path, base) = (norm(path), norm(base));
    if let Ok(s) = path.strip_prefix(&base) {
        return s.to_path_buf();
    }
    let (pc, bc): (Vec<_>, Vec<_>) = (path.components().collect(), base.components().collect());
    let common = pc.iter().zip(&bc).take_while(|(a, b)| a == b).count();
    if common == 0
        || bc[common..]
            .iter()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return path;
    }
    let mut out = PathBuf::new();
    bc[common..].iter().for_each(|_| out.push(".."));
    pc[common..].iter().for_each(|c| out.push(c.as_os_str()));
    out
}

pub(crate) fn rstex_failure(
    root: PathBuf,
    code: Option<i32>,
    stderr: &str,
    tail: Option<String>,
) -> Diagnostic {
    let (msg, ctx) = if let Some(line) = parse_format_error(stderr) {
        (
            "rsT could not build its TeX format".into(),
            Some(line.into()),
        )
    } else if code == Some(STATUS_LIMIT) {
        let d =
            parse_limit_file(stderr).map_or_else(String::new, |f| format!(" ({f} kept changing)"));
        (
            format!("Document did not settle after maximum passes{d}"),
            tail,
        )
    } else {
        let m = code.map_or_else(
            || "rstex was killed by a signal".into(),
            |c| format!("rstex failed with exit code {c}"),
        );
        (m, tail)
    };
    diag(root, None, Severity::Error, msg, ctx, DiagSource::Tex)
}

pub(crate) fn tool_failure(
    root: PathBuf,
    tool: AuxTool,
    missing: bool,
    code: Option<i32>,
    tail: Option<String>,
) -> Diagnostic {
    let name = tool.program_name();
    let msg = if missing {
        format!("{name} was not found: install it with your TeX distribution")
    } else {
        code.map_or_else(
            || format!("{name} was killed by a signal"),
            |c| format!("{name} failed with exit code {c}"),
        )
    };
    diag(root, None, Severity::Error, msg, tail, DiagSource::Tex)
}

const RSTEX_STATE_EXTS: &str =
    "rstex-state rstex-tools rstex-fls rstex.log rstex.stderr pdf.rstex-tmp";
const EXTRA_CLEAN_EXTS: &str = "bbl-SAVE-ERROR bcf-SAVE-ERROR latexmk.log";
const KEEP_SUFFIXES: &str = ".bbl .dvi .ps .rstex-tmp .synctex .synctex.gz .xdv";
const PROTECTED_EXTS: &str = "tex bib sty cls ltx dtx ins bst pdf gz synctex";

pub(crate) fn clean_outputs(req: &BuildRequest) -> io::Result<()> {
    let (root_dir, stem) = root_parts(&req.root)?;
    let out_dir = resolve(&root_dir, Path::new(&req.outdir));
    if !out_dir.is_dir() {
        return Ok(());
    }
    let in_root = outdir_is_root_dir(req);
    if let Some(fls) =
        lemma_core::read_regular_prefix(&out_dir.join(file_name(stem, "fls")), MAX_LOG_BYTES)
    {
        let pwd = fls
            .lines()
            .find_map(|l| l.strip_prefix("PWD "))
            .map_or_else(|| root_dir.clone(), PathBuf::from);
        for output in fls.lines().filter_map(|l| l.strip_prefix("OUTPUT ")) {
            let p = resolve(&pwd, Path::new(output));
            let prot = p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                PROTECTED_EXTS.split(' ').any(|x| e.eq_ignore_ascii_case(x))
                    || (in_root && e.eq_ignore_ascii_case("bbl"))
            });
            if p.starts_with(&out_dir) && p != req.root && !prot {
                let _ = fs::remove_file(&p);
            }
        }
    }
    let exts = lemma_core::path::TEX_ARTIFACT_SUFFIXES
        .iter()
        .filter(|s| !KEEP_SUFFIXES.split(' ').any(|k| k == **s))
        .filter_map(|s| s.strip_prefix('.'))
        .chain(EXTRA_CLEAN_EXTS.split(' '))
        .chain(RSTEX_STATE_EXTS.split(' '));
    for ext in exts {
        let _ = fs::remove_file(out_dir.join(file_name(stem, ext)));
    }
    if !in_root {
        let _ = fs::remove_file(out_dir.join(file_name(stem, "bbl")));
    }
    Ok(())
}

pub(crate) fn clean_rstex_state_files(req: &BuildRequest) {
    let Ok((root_dir, stem)) = root_parts(&req.root) else {
        return;
    };
    let out_dir = resolve(&root_dir, Path::new(&req.outdir));
    for ext in RSTEX_STATE_EXTS.split(' ') {
        let _ = fs::remove_file(out_dir.join(file_name(stem, ext)));
    }
}
pub(crate) fn supports_engine(engine: Engine) -> bool {
    engine == Engine::PdfLatex
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compiler, test_req};

    #[test]
    fn command_line_protocol_and_tools() {
        let req = test_req("/home/u/thesis/main.tex", Engine::PdfLatex, Compiler::Rstex);
        let (args, env) = command_line(&req, false);
        let strs: Vec<_> = args.into_iter().map(|a| a.into_string().unwrap()).collect();
        let want: Vec<_> = "-progname=pdflatex --until-stable -synctex=1 -interaction=nonstopmode -file-line-error -recorder -output-directory=.build ./main.tex".split(' ').collect();
        assert!(strs == want && env.len() == 3);
        assert!(
            command_line(&req, true)
                .1
                .contains(&("RSTEX_NO_SHORTCUT".into(), "1".into()))
        );
        let stderr = "rstex: until-stable: tool=bibtex reason=citations-changed file=.build/my thesis.aux\n\
                      rstex: until-stable: tool=makeindex reason=idx-changed file=.build/my thesis.idx\n";
        let mk = |tool, r: &str, f: &str| ToolRequest {
            tool,
            reason: r.into(),
            file: f.into(),
        };
        assert_eq!(
            parse_tool_requests(stderr),
            [
                mk(AuxTool::Bibtex, "citations-changed", ".build/my thesis.aux"),
                mk(AuxTool::Makeindex, "idx-changed", ".build/my thesis.idx")
            ]
        );
        assert_eq!(
            parse_limit_file("rstex: until-stable: passes=5 result=limit file=.build/main.aux\n"),
            Some(".build/main.aux")
        );
        assert_eq!(
            parse_format_error("rstex: the format pdflatex did not build: see /tmp/f\n"),
            Some("rstex: the format pdflatex did not build: see /tmp/f")
        );
        let (root, out) = (Path::new("/proj"), Path::new("/proj/.build"));
        let (p, a, env) = tool_command(AuxTool::Bibtex, ".build/main.aux", root, out);
        assert!(
            p == "bibtex"
                && a == [OsString::from("main")]
                && env
                    .iter()
                    .any(|(k, v)| k == "BIBINPUTS" && v.to_string_lossy().starts_with("/proj"))
        );
        assert_eq!(
            tool_command(AuxTool::Biber, ".build/main.bcf", root, out).1,
            [OsString::from("--quiet"), "main.bcf".into()]
        );
        assert_eq!(
            tool_command(AuxTool::Makeindex, "main.idx", root, root).1,
            [OsString::from("-q"), "main.idx".into()]
        );
    }
}
