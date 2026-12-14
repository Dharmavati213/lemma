//! Build pipeline: root/engine detection, rsT/latexmk runners, queue, log/blg parsing, chktex, explanations.

macro_rules! pub_types {
    () => {};
    ($(#[$m:meta])* $v:vis enum $n:ident { $($b:tt)* } $($r:tt)*) => {
        $(#[$m])* $v enum $n { $($b)* }
        pub_types!($($r)*);
    };
    ($(#[$m:meta])* $v:vis struct $n:ident { $($fv:vis $f:ident : $t:ty),* $(,)? } $($r:tt)*) => {
        $(#[$m])* $v struct $n { $($fv $f: $t),* }
        pub_types!($($r)*);
    };
}
pub(crate) use pub_types;

pub mod chktex;
mod detect;
pub mod explain;
pub mod preamble;
mod process;
mod request;
pub mod rstex;
mod texlog;

pub use detect::{
    Engine, RootGuess, RootSource, detect_engine, detect_engine_from_source, detect_root,
};
pub use process::{Build, BuildOutcome, BuildStatus, Canceller, PdfStamp};
pub use request::{
    BuildQueue, BuildRequest, Compiler, LOG_ENV, clean_command_line, command_line,
    copy_pdf_beside_root,
};
pub use rstex::{command_line as rstex_command_line, resolve_rstex};
pub use texlog::{LogReport, locate_runaway, locate_runaways, parse_blg, parse_log};

use lemma_core::{DiagSource, Diagnostic, Severity};
use std::path::{Path, PathBuf};

pub(crate) fn norm(p: &Path) -> PathBuf {
    lemma_core::path::normalize_lexical(p)
}
pub(crate) fn resolve(base: &Path, p: &Path) -> PathBuf {
    norm(&base.join(p))
}
pub(crate) fn with_tex(p: PathBuf) -> PathBuf {
    if p.extension().is_some() {
        return p;
    }
    let mut n = p.into_os_string();
    n.push(".tex");
    PathBuf::from(n)
}
pub(crate) fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}
pub(crate) fn log_env() -> Vec<(String, String)> {
    LOG_ENV
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}
pub(crate) fn diag(
    path: PathBuf,
    line: Option<u32>,
    severity: Severity,
    message: String,
    context: Option<String>,
    source: DiagSource,
) -> Diagnostic {
    Diagnostic {
        path,
        line,
        severity,
        message,
        context,
        source,
    }
}

#[cfg(test)]
pub(crate) fn test_req(
    root: impl Into<PathBuf>,
    engine: Engine,
    compiler: Compiler,
) -> BuildRequest {
    BuildRequest {
        root: root.into(),
        engine,
        outdir: ".build".into(),
        mirror_dirs: Vec::new(),
        timeout: std::time::Duration::from_secs(20),
        compiler,
        rstex: "rstex".into(),
        latexmk: "latexmk".into(),
    }
}
