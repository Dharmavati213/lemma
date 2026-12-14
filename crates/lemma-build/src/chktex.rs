//! chktex as a lint source.
use crate::diag;
use lemma_core::{DiagSource, Diagnostic, Severity, TextEdit};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const FORMAT: &str = "%l:%c:%d:%n:%k:%m\n";
pub const TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_SILENCED: &[u32] = &[1, 3, 9, 10, 17, 18, 24, 36];

crate::pub_types! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum LintKind { Warning, Error, Message }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct LintWarning { pub line: u32, pub column: u32, pub length: u32, pub number: u32, pub kind: LintKind, pub message: String }
    #[derive(Debug)]
    pub enum RunError { NotFound, TimedOut, Failed(String) }
}

impl LintWarning {
    pub fn is_file_level(&self) -> bool {
        self.length == 0
    }
    pub fn byte_range(&self, line_text: &str) -> Option<std::ops::Range<usize>> {
        if self.is_file_level() {
            return None;
        }
        let len = line_text.len();
        let s = line_text.floor_char_boundary((self.column.max(1) as usize - 1).min(len));
        let e = line_text.ceil_char_boundary(s.saturating_add(self.length as usize).min(len));
        Some(s..e)
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::NotFound => f.write_str("chktex is not installed"),
            RunError::TimedOut => write!(f, "chktex ran longer than {} s", TIMEOUT.as_secs()),
            RunError::Failed(e) => write!(f, "chktex failed: {e}"),
        }
    }
}

pub fn args(name: &str) -> Vec<OsString> {
    [
        "-q",
        "-v0",
        "-I0",
        "-S",
        "TabSize=1",
        "-p",
        name,
        "-f",
        FORMAT,
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}
pub fn run(
    program: &Path,
    text: &str,
    cwd: &Path,
    name: &str,
) -> Result<Vec<LintWarning>, RunError> {
    run_command(command(program, cwd, name), text)
}
pub fn command(program: &Path, cwd: &Path, name: &str) -> Command {
    let mut cmd = lemma_core::process::command(program);
    cmd.args(args(name)).current_dir(cwd);
    cmd
}

pub fn run_command(mut command: Command, text: &str) -> Result<Vec<LintWarning>, RunError> {
    let out =
        lemma_core::process::run_with_timeout(&mut command, Some(text.as_bytes()), TIMEOUT, None)
            .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                RunError::NotFound
            } else {
                RunError::Failed(e.to_string())
            }
        })?;
    if out.timed_out {
        return Err(RunError::TimedOut);
    }
    let warnings = parse(&String::from_utf8_lossy(&out.stdout));
    if warnings.is_empty()
        && !out
            .status
            .is_some_and(|s| matches!(s.code(), Some(0 | 2 | 3)))
    {
        let err = String::from_utf8_lossy(&out.stderr);
        let detail = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        let status = out
            .status
            .map_or_else(|| "unknown status".into(), |s| s.to_string());
        return Err(RunError::Failed(format!("{status} {detail}").trim().into()));
    }
    Ok(warnings)
}

pub fn parse(output: &str) -> Vec<LintWarning> {
    let mut warnings: Vec<_> = output
        .lines()
        .filter_map(|line| {
            let mut f = line.splitn(6, ':');
            let mut num = || f.next()?.trim().parse::<u32>().ok();
            let (line, column, length, number) = (num()?, num()?, num()?, num()?);
            let kind = match f.next()?.trim() {
                "Warning" => LintKind::Warning,
                "Error" => LintKind::Error,
                "Message" => LintKind::Message,
                _ => return None,
            };
            let message = f.next()?.trim().to_owned();
            (line > 0).then_some(LintWarning {
                line,
                column,
                length,
                number,
                kind,
                message,
            })
        })
        .collect();
    warnings.sort_by_key(|w| (w.line, w.column, w.number));
    warnings.dedup();
    warnings
}

pub fn is_shown(number: u32, disabled: &[u32], enabled: &[u32]) -> bool {
    !disabled.contains(&number)
        && (!DEFAULT_SILENCED.contains(&number) || enabled.contains(&number))
}
pub fn to_diagnostic(w: &LintWarning, path: &Path) -> Diagnostic {
    let sev = if w.kind == LintKind::Message {
        Severity::Info
    } else {
        Severity::Warning
    };
    diag(
        PathBuf::from(path),
        Some(w.line),
        sev,
        w.message.clone(),
        Some(code_label(w.number)),
        DiagSource::Lint,
    )
}
pub fn code_label(number: u32) -> String {
    format!("chktex {number}")
}
pub fn code_of(context: Option<&str>) -> Option<u32> {
    context?.strip_prefix("chktex ")?.trim().parse().ok()
}

pub fn suppress_on_line(line_text: &str, line_start: usize, number: u32) -> Option<TextEdit> {
    let content = line_text.strip_suffix('\r').unwrap_or(line_text);
    let comment = lemma_core::comment_start(content);
    if let Some(at) = comment
        && content[at..].match_indices("chktex").any(|(i, m)| {
            let r = content[at + i + m.len()..].trim_start();
            r[..r.bytes().take_while(u8::is_ascii_digit).count()].parse::<u32>() == Ok(number)
        })
    {
        return None;
    }
    let trimmed = content.trim_end_matches([' ', '\t']).len();
    let text = if comment.is_some_and(|at| content[at..].contains("chktex")) {
        format!(" chktex {number}")
    } else if comment.is_none() && trimmed == 0 {
        format!("% chktex {number}")
    } else {
        format!(" % chktex {number}")
    };
    Some(TextEdit {
        range: line_start + trimmed..line_start + content.len(),
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_ranges_filters_and_suppression() {
        let w = parse(
            "3:13:1:12:Warning:A\n3:11:1:26:Warning:B\njunk\n2:1:4:9:Error:C\n9:1:0:17:Warning:D\n",
        );
        let got: Vec<_> = w
            .iter()
            .map(|w| (w.line, w.column, w.length, w.number, w.kind))
            .collect();
        let want = [
            (2, 1, 4, 9, LintKind::Error),
            (3, 11, 1, 26, LintKind::Warning),
            (3, 13, 1, 12, LintKind::Warning),
            (9, 1, 0, 17, LintKind::Warning),
        ];
        assert!(got == want && w[3].is_file_level());
        let mk = |column, length| LintWarning {
            line: 1,
            column,
            length,
            number: 1,
            kind: LintKind::Warning,
            message: String::new(),
        };
        for (c, l, r) in [
            (10, 1, Some(9..10)),
            (2, 1, Some(0..2)),
            (40, 3, Some(10..10)),
            (1, 0, None),
        ] {
            assert_eq!(mk(c, l).byte_range("Ünï (a)x"), r);
        }
        assert!(!is_shown(18, &[], &[]) && is_shown(18, &[], &[18]) && !is_shown(18, &[18], &[18]));
        assert!(is_shown(2, &[], &[]) && !is_shown(2, &[2], &[]));
        let d = to_diagnostic(&w[1], Path::new("/p/main.tex"));
        assert!(
            d.source == DiagSource::Lint && d.line == Some(3) && d.severity == Severity::Warning
        );
        assert!(code_of(d.context.as_deref()) == Some(26) && code_of(Some("x")).is_none());
        macro_rules! sup { ($($l:literal => $w:expr;)*) => { $({
            let got = suppress_on_line($l, 100, 18).map(|e| { let mut t = $l.to_owned(); TextEdit { range: e.range.start - 100..e.range.end - 100, text: e.text }.apply(&mut t); t });
            assert_eq!(got.as_deref(), $w, "{:?}", $l);
        })* }; }
        sup! {
            "a \"x\" b" => Some("a \"x\" b % chktex 18"); "a \"x\" b   " => Some("a \"x\" b % chktex 18");
            "a \"x\" b % note" => Some("a \"x\" b % note % chktex 18"); "a \"x\" b % chktex 3" => Some("a \"x\" b % chktex 3 chktex 18");
            "a \"x\" b % chktex 18" => None; "a % chktex 3 chktex 18" => None;
            "50\\% of \"x\"" => Some("50\\% of \"x\" % chktex 18"); "a\\\\% c" => Some("a\\\\% c % chktex 18");
            "a \"x\"\r" => Some("a \"x\" % chktex 18\r"); "" => Some("% chktex 18");
        }
    }
}
