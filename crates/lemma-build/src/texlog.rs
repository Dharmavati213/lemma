//! TeX `.log` parsing, runaway argument location, and biber/BibTeX `.blg` parsing.
use crate::{diag, is_digits, norm, resolve, with_tex};
use lemma_core::{DiagSource, Diagnostic, Severity};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

crate::pub_types! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct LogReport { pub diagnostics: Vec<Diagnostic>, pub rerun: bool, pub output: Option<(PathBuf, u32)>, pub fatal: bool }
    #[derive(Default)]
    struct PState {
        files: Vec<PathBuf>, known: HashMap<String, Option<usize>>, stack: Vec<Option<usize>>,
        root: Option<usize>, job: Option<PathBuf>, report: LogReport,
        runaway: Option<String>, unlocated_error: Option<usize>, saw_error: bool,
    }
}

const DEFAULT_WRAP: usize = 79;
const ERROR_LOOKAHEAD: usize = 12;
const WARNING_LOOKAHEAD: usize = 5;
const MIN_NEEDLE: usize = 8;
const FILE_EXTS: &str = "tex sty cls ltx def cfg clo fd bbl aux toc lof lot out nav snm vrb bib lbx cbx bbx dbx ldf tikz pgf lua";
const RERUN_PHRASES: &str = "Rerun to get|Rerun LaTeX|Label(s) may have changed|Please (re)run|Please rerun|Citation(s) may have changed|Table widths have changed";
const SUMMARY_PREFIXES: &str = "There were undefined references|There were undefined citations|There were multiply-defined labels|Some font shapes were not available";

pub fn parse_log(log: &str, workdir: &Path, exists: &dyn Fn(&Path) -> bool) -> LogReport {
    let lines = logical_lines(log);
    let mut p = Parser {
        workdir,
        exists,
        s: PState::default(),
    };
    let mut i = 0;
    while i < lines.len() {
        i = p.step(&lines, i);
    }
    let mut seen = HashSet::new();
    p.s.report.diagnostics.retain(|d| {
        seen.insert((
            d.path.clone(),
            d.line,
            d.severity,
            d.message.clone(),
            d.context.clone(),
        ))
    });
    p.s.report
}

fn logical_lines(log: &str) -> Vec<Cow<'_, str>> {
    let raw: Vec<&str> = log.lines().collect();
    let (mut full, mut long) = (0usize, 0usize);
    for l in raw.get(1..).unwrap_or_default() {
        full += usize::from(fills_wrap(l));
        long += usize::from(l.len() > DEFAULT_WRAP + 1);
    }
    if !(full >= 3 && long * 4 <= full) {
        return raw.into_iter().map(Cow::Borrowed).collect();
    }
    let (mut out, mut it): (Vec<Cow<'_, str>>, _) =
        (Vec::with_capacity(raw.len()), raw.into_iter());
    while let Some(first) = it.next() {
        let after_ctx = out.last().is_some_and(|l| {
            parse_line_number(l).is_some() || (l.starts_with('<') && l.contains("> "))
        });
        if !fills_wrap(first) || after_ctx {
            out.push(Cow::Borrowed(first));
            continue;
        }
        let (mut joined, mut last) = (first.to_owned(), first);
        while fills_wrap(last) {
            let Some(next) = it.next() else { break };
            joined.push_str(next);
            last = next;
        }
        out.push(Cow::Owned(joined));
    }
    out
}
fn fills_wrap(l: &str) -> bool {
    l.len() == DEFAULT_WRAP
        || (l.len() > DEFAULT_WRAP
            && l.len() <= DEFAULT_WRAP * 4
            && l.chars().count() == DEFAULT_WRAP)
}
fn path_prefix_len(l: &str) -> Option<usize> {
    let b = l.as_bytes();
    if l.starts_with("../")
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'/' | b'\\'))
    {
        Some(3)
    } else if l.starts_with("./") {
        Some(2)
    } else if l.starts_with('/') {
        Some(1)
    } else {
        None
    }
}

fn parse_error_header(line: &str) -> Option<(Option<&str>, Option<u32>, &str)> {
    fn dcs(s: &str) -> Option<(Option<u32>, &str)> {
        let (d, m) = s.split_once(": ")?;
        is_digits(d).then(|| (d.parse().ok(), m))
    }
    if let Some(msg) = line.strip_prefix("! ") {
        return Some((None, None, msg));
    }
    if !line[..line.rfind(": ")?].contains(':') {
        return None;
    }
    if let Some(p) = path_prefix_len(line) {
        return line[p..].match_indices(':').find_map(|(r, _)| {
            let pos = p + r;
            dcs(&line[pos + 1..]).map(|(lno, msg)| (Some(&line[..pos]), lno, msg))
        });
    }
    let first = line.chars().next()?;
    if first.is_whitespace() || matches!(first, ':' | '/' | '(') {
        return None;
    }
    let pos = line.find(':')?;
    let file = &line[..pos];
    let ext = file.rsplit_once('.')?.1;
    FILE_EXTS
        .split(' ')
        .any(|e| e == ext)
        .then(|| dcs(&line[pos + 1..]).map(|(l, m)| (Some(file), l, m)))?
}

fn parse_line_number(line: &str) -> Option<(Option<u32>, &str)> {
    let (n, pre) = line.strip_prefix("l.")?.split_once(' ')?;
    is_digits(n).then(|| (n.parse().ok(), pre))
}
fn parse_continuation(line: &str) -> Option<&str> {
    let (name, rest) = line.strip_prefix('(')?.split_once(')')?;
    let ok = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@_.-".contains(&b));
    (ok && rest.starts_with(char::is_whitespace)).then(|| rest.trim_start())
}
fn split_pkg_prefix(line: &str) -> Option<(&str, &str)> {
    ["Package", "Class", "Module"].into_iter().find_map(|cls| {
        let (name, after) = line.strip_prefix(cls)?.strip_prefix(' ')?.split_once(' ')?;
        (!name.is_empty() && !name.contains(char::is_whitespace))
            .then_some((&line[..cls.len() + 1 + name.len()], after))
    })
}

fn parse_warning(line: &str) -> Option<(Option<&str>, Severity, &str)> {
    fn kind(s: &str) -> Option<(Severity, &str)> {
        s.strip_prefix("Warning: ")
            .or_else(|| s.strip_prefix("warning: "))
            .map(|m| (Severity::Warning, m))
            .or_else(|| s.strip_prefix("Error: ").map(|m| (Severity::Error, m)))
    }
    if !line.starts_with(['P', 'C', 'M', 'L']) || !line.contains(": ") {
        return None;
    }
    if let Some((pfx, after)) = split_pkg_prefix(line) {
        let (sev, msg) = kind(after)?;
        return Some((Some(pfx), sev, msg));
    }
    let rest = line.strip_prefix("LaTeX")?;
    let rest = rest.strip_prefix('3').unwrap_or(rest).strip_prefix(' ')?;
    if let Some((sev, msg)) = kind(rest) {
        return Some((None, sev, msg));
    }
    let (sub, after) = rest.split_once(' ')?;
    (!sub.is_empty() && sub.bytes().all(|b| b.is_ascii_alphabetic()))
        .then(|| kind(after).map(|(s, m)| (None, s, m)))?
}

fn parse_badbox(line: &str) -> Option<(Option<u32>, &str)> {
    let rest = line
        .strip_prefix("Overfull \\")
        .or_else(|| line.strip_prefix("Underfull \\"))?;
    let (inside, after) = rest
        .strip_prefix("hbox (")
        .or_else(|| rest.strip_prefix("vbox ("))?
        .split_once(") ")?;
    let ok = inside.strip_prefix("badness ").map_or_else(
        || {
            inside
                .strip_prefix('-')
                .unwrap_or(inside)
                .split_once("pt too ")
                .is_some_and(|(n, u)| {
                    !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                        && matches!(u, "wide" | "high" | "deep")
                })
        },
        is_digits,
    );
    if !ok {
        return None;
    }
    if let Some(r) = after
        .strip_prefix("in paragraph at lines ")
        .or_else(|| after.strip_prefix("in alignment at lines "))
    {
        let n1 = r.bytes().take_while(u8::is_ascii_digit).count();
        let r2 = r[n1..].strip_prefix("--")?;
        let n2 = r2.bytes().take_while(u8::is_ascii_digit).count();
        return (n1 > 0 && n2 > 0)
            .then(|| (r[..n1].parse().ok(), &line[..line.len() - r2.len() + n2]));
    }
    if let Some(r) = after.strip_prefix("detected at line ") {
        let n = r.bytes().take_while(u8::is_ascii_digit).count();
        return (n > 0).then(|| (r[..n].parse().ok(), &line[..line.len() - r.len() + n]));
    }
    const ACTIVE: &str = "has occurred while \\output is active";
    after
        .starts_with(ACTIVE)
        .then(|| (None, &line[..line.len() - after.len() + ACTIVE.len()]))
}

fn parse_engine_warning(line: &str) -> Option<(usize, &str, &str)> {
    for (at, _) in line.match_indices(" warning") {
        let Some(eng) = ["pdfTeX", "LuaTeX", "XeTeX"]
            .into_iter()
            .find(|e| line[..at].ends_with(e))
        else {
            continue;
        };
        let rest = &line[at + 8..];
        if let Some(msg) = rest.strip_prefix(": ") {
            return Some((at - eng.len(), eng, msg));
        }
        if let Some((in_p, msg)) = rest.strip_prefix(" (").and_then(|r| r.split_once("): "))
            && !in_p.contains(')')
        {
            return Some((at - eng.len(), eng, msg));
        }
    }
    let rest = line.strip_prefix("warning")?;
    let (in_p, msg) = rest
        .starts_with(char::is_whitespace)
        .then(|| rest.trim_start().strip_prefix('(')?.split_once("): "))??;
    (!in_p.contains(')')).then_some((0, "LuaTeX", msg))
}

fn parse_output(line: &str) -> Option<(&str, u32)> {
    let (file, tail) = line
        .strip_prefix("Output written on ")?
        .strip_suffix(").")?
        .rsplit_once(" (")?;
    let (pages, rest) = tail.split_once(" page")?;
    let rest = rest.strip_prefix('s').unwrap_or(rest);
    let ok = !file.is_empty()
        && is_digits(pages)
        && (rest.is_empty()
            || rest
                .strip_prefix(", ")
                .and_then(|r| r.strip_suffix(" bytes"))
                .is_some_and(is_digits));
    ok.then(|| (file.trim_matches('"'), pages.parse().unwrap_or(0)))
}

struct Parser<'a> {
    workdir: &'a Path,
    exists: &'a dyn Fn(&Path) -> bool,
    s: PState,
}

impl<'a> Parser<'a> {
    fn step(&mut self, lines: &[Cow<'_, str>], i: usize) -> usize {
        let line = lines[i].as_ref();
        if let Some(h) = parse_error_header(line) {
            return self.error(lines, i, h);
        }
        if let Some(what) = line
            .strip_prefix("Runaway ")
            .and_then(|s| s.strip_suffix('?'))
            && matches!(what, "argument" | "definition" | "preamble" | "text")
        {
            let rw = format!(
                "Runaway {what}? {}",
                lines.get(i + 1).map_or("", |t| t.trim_end())
            );
            if lines
                .get(i + 2)
                .is_some_and(|t| parse_error_header(t).is_some())
            {
                self.s.runaway = Some(rw);
            } else {
                let p = self.current_file();
                self.push(
                    Severity::Error,
                    p,
                    None,
                    format!("Runaway {what}?"),
                    Some(rw),
                );
            }
            return (i + 2).min(lines.len());
        }
        if let Some((pkg, sev, msg)) = parse_warning(line) {
            return self.warning(lines, i, pkg, sev, msg);
        }
        if let Some((lno, msg)) = parse_badbox(line) {
            let p = self.current_file();
            self.push(Severity::BadBox, p, lno, msg.to_owned(), None);
            return skip_block(lines, i + 1);
        }
        if line.contains("warning")
            && let Some((start, eng, msg)) = parse_engine_warning(line)
        {
            self.track_files(&line[..start]);
            let (mut lno, mut next) = (None, i + 1);
            for (j, t) in lines
                .iter()
                .enumerate()
                .take((i + 1 + WARNING_LOOKAHEAD).min(lines.len()))
                .skip(i + 1)
            {
                if t.trim().is_empty() || parse_error_header(t).is_some() {
                    break;
                }
                if let Some((l, _)) = parse_line_number(t) {
                    (lno, next) = (l, (j + 2).min(lines.len()));
                    break;
                }
            }
            let p = self.current_file();
            self.push(
                Severity::Warning,
                p,
                lno,
                format!("{eng}: {}", msg.trim()),
                None,
            );
            return next;
        }
        if let Some((file, pages)) = parse_output(line) {
            self.s.report.output = Some((resolve(self.workdir, Path::new(file)), pages));
            return i + 1;
        }
        if emergency_reason(line).is_some() || line.contains("==> Fatal error occurred") {
            self.s.report.fatal = true;
            return i + 1;
        }
        if line == "No pages of output." {
            let p = self.current_file();
            self.push(Severity::Warning, p, None, line.to_owned(), None);
            return i + 1;
        }
        if self.s.job.is_none()
            && let Some(cmd) = line.strip_prefix("**")
        {
            self.s.job = job_file(self.workdir, cmd);
        }
        self.track_files(line);
        i + 1
    }

    fn error(
        &mut self,
        lines: &[Cow<'_, str>],
        i: usize,
        (file, mut line, raw_msg): (Option<&str>, Option<u32>, &str),
    ) -> usize {
        let mut msg = raw_msg.trim().to_owned();
        if msg.starts_with("==> Fatal error occurred") {
            self.s.report.fatal = true;
            return i + 1;
        }
        let mut j = i + 1;
        while let Some(more) = lines.get(j).and_then(|t| parse_continuation(t)) {
            push_words(&mut msg, more);
            j += 1;
        }
        let (mut ctx, mut reason, mut next_hdr, mut ctx_line) = (None, None, None, None);
        let end = (j + ERROR_LOOKAHEAD).min(lines.len());
        while j < end {
            let t = lines[j].as_ref();
            if parse_error_header(t).is_some() {
                next_hdr = Some(j);
                break;
            }
            if let Some((lno, pre)) = parse_line_number(t) {
                let c = tex_context(pre, lines.get(j + 1).map(AsRef::as_ref));
                (line, ctx, ctx_line) = (line.or(lno), Some(c), Some(j));
                break;
            }
            if let Some(why) = emergency_reason(t) {
                reason = Some(why.to_owned());
            }
            j += 1;
        }
        let next = next_hdr.unwrap_or_else(|| skip_block(lines, ctx_line.unwrap_or(i + 1)));
        let path = file.map_or_else(
            || self.current_file(),
            |f| resolve(self.workdir, Path::new(f)),
        );
        let runaway = self.s.runaway.take();
        if msg == "Emergency stop." {
            self.s.report.fatal = true;
            if let Some(k) = self.s.unlocated_error.take() {
                if line.is_some() {
                    let d = &mut self.s.report.diagnostics[k];
                    (d.path, d.line) = (path, line);
                    d.context = d.context.take().or(ctx);
                }
            } else if !self.s.saw_error {
                let m = reason.map_or_else(
                    || "Emergency stop.".into(),
                    |w| format!("Emergency stop ({w})."),
                );
                self.push(Severity::Error, path, line, m, ctx);
            }
            return next;
        }
        let idx = self.s.report.diagnostics.len();
        let clean = if let Some(r) = msg.strip_prefix("LaTeX Error: ") {
            r.to_owned()
        } else if let Some((pfx, after)) = split_pkg_prefix(&msg)
            && let Some(m) = after.strip_prefix("Error: ")
        {
            format!("{pfx}: {m}")
        } else {
            msg
        };
        self.push(Severity::Error, path, line, clean, runaway.or(ctx));
        self.s.unlocated_error = line.is_none().then_some(idx);
        next
    }

    fn warning(
        &mut self,
        lines: &[Cow<'_, str>],
        i: usize,
        pkg: Option<&str>,
        sev: Severity,
        msg: &str,
    ) -> usize {
        let (mut text, mut k) = (msg.trim().to_owned(), i + 1);
        while let Some(t) = lines.get(k).map(AsRef::as_ref) {
            if t.trim().is_empty() {
                break;
            }
            if let Some(more) = parse_continuation(t) {
                push_words(&mut text, more);
            } else if t.starts_with([' ', '\t']) && !t.trim_start().starts_with('(') {
                push_words(&mut text, t);
            } else {
                break;
            }
            k += 1;
        }
        if RERUN_PHRASES.split('|').any(|p| text.contains(p)) {
            self.s.report.rerun = true;
            return k;
        }
        if SUMMARY_PREFIXES.split('|').any(|p| text.starts_with(p)) {
            return k;
        }
        let mut s = text.as_str();
        let line = loop {
            let Some(at) = s.find("on input line ") else {
                break None;
            };
            let r = &s[at + 14..];
            let n = r.bytes().take_while(u8::is_ascii_digit).count();
            if n > 0 {
                break r[..n].parse().ok();
            }
            s = r;
        };
        let message = pkg.map_or_else(|| text.clone(), |p| format!("{p}: {text}"));
        let p = self.current_file();
        self.push(sev, p, line, message, None);
        k
    }

    fn push(
        &mut self,
        sev: Severity,
        path: PathBuf,
        line: Option<u32>,
        msg: String,
        ctx: Option<String>,
    ) {
        self.s.saw_error |= sev == Severity::Error;
        self.s.unlocated_error = None;
        self.s
            .report
            .diagnostics
            .push(diag(path, line, sev, msg, ctx, DiagSource::Tex));
    }

    fn track_files(&mut self, line: &str) {
        let (bytes, mut i) = (line.as_bytes(), 0);
        while i < bytes.len() {
            if bytes[i] == b'(' {
                let rest = &line[i + 1..];
                let (tok, len) = if let Some(q) = rest.strip_prefix('"') {
                    q.find('"').map_or((q, rest.len()), |e| (&q[..e], e + 2))
                } else {
                    let e = rest
                        .find([')', '(', ' ', '[', '{', '"', '<'])
                        .unwrap_or(rest.len());
                    (&rest[..e], e)
                };
                let found = self.file_id(tok).map(|id| (id, len)).or_else(|| {
                    path_prefix_len(rest)?;
                    rest.char_indices()
                        .skip_while(|&(k, _)| k <= len)
                        .filter(|&(_, c)| matches!(c, ')' | '(' | ' ' | '[' | '{' | '"' | '<'))
                        .map(|(k, _)| k)
                        .chain([rest.len()])
                        .filter(|&k| !rest[..k].ends_with(' '))
                        .take(8)
                        .find_map(|k| Some((self.file_id(&rest[..k])?, k)))
                });
                if let Some((id, l)) = found {
                    if self.s.stack.is_empty() && self.s.root.is_none() {
                        self.s.root = Some(id);
                    }
                    self.s.stack.push(Some(id));
                    i += 1 + l;
                    continue;
                }
                self.s.stack.push(None);
            } else if bytes[i] == b')' {
                self.s.stack.pop();
            }
            i += 1;
        }
    }

    fn file_id(&mut self, token: &str) -> Option<usize> {
        if token.is_empty() || !token.contains(['.', '/']) {
            return None;
        }
        if let Some(&id) = self.s.known.get(token) {
            return id;
        }
        let id = (self.exists)(Path::new(token)).then(|| {
            self.s.files.push(resolve(self.workdir, Path::new(token)));
            self.s.files.len() - 1
        });
        self.s.known.insert(token.to_owned(), id);
        id
    }

    fn current_file(&self) -> PathBuf {
        self.s
            .stack
            .iter()
            .rev()
            .find_map(|f| *f)
            .or(self.s.root)
            .map(|id| self.s.files[id].clone())
            .or_else(|| self.s.job.clone())
            .unwrap_or_default()
    }
}

fn emergency_reason(line: &str) -> Option<&str> {
    line.strip_prefix("*** (")?
        .strip_suffix(')')
        .filter(|s| !s.is_empty())
}
fn job_file(workdir: &Path, command: &str) -> Option<PathBuf> {
    let cmd = command.trim();
    let name = cmd.strip_suffix('"').map_or_else(
        || cmd.split_whitespace().last(),
        |q| q.rsplit_once('"').map(|(_, n)| n),
    )?;
    (!name.is_empty() && !name.starts_with(['&', '\\']))
        .then(|| resolve(workdir, &with_tex(PathBuf::from(name))))
}
fn tex_context(pre: &str, after_line: Option<&str>) -> String {
    let after = after_line
        .filter(|t| t.is_empty() || t.starts_with([' ', '\t']))
        .map_or("", str::trim);
    let after = after.strip_suffix("^^M").unwrap_or(after).trim_end();
    format!("{pre} <HERE> {after}").trim_end().to_owned()
}
fn skip_block(lines: &[Cow<'_, str>], from: usize) -> usize {
    (from..lines.len())
        .find(|&k| lines[k].trim().is_empty())
        .unwrap_or(lines.len())
}
fn push_words(message: &mut String, more: &str) {
    let more = more.trim();
    if !more.is_empty() {
        if !message.is_empty() {
            message.push(' ');
        }
        message.push_str(more);
    }
}

// --- Runaway argument location ---

pub fn locate_runaway(runaway_text: &str, sources: &[(PathBuf, String)]) -> Option<(PathBuf, u32)> {
    let needle: String = strip_par(runaway_text.trim().trim_end_matches("\\ETC."))
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if needle.len() < MIN_NEEDLE {
        return None;
    }
    let squashed: Vec<_> = sources.iter().map(|(_, t)| squash_source(t)).collect();
    let mut len = needle.len();
    loop {
        let pfx = &needle[..needle.floor_char_boundary(len)];
        for ((path, _), (text, starts)) in sources.iter().zip(&squashed) {
            if let Some(at) = text.find(pfx) {
                return Some((
                    path.clone(),
                    u32::try_from(starts.partition_point(|&s| s <= at)).unwrap_or(u32::MAX),
                ));
            }
        }
        if len <= MIN_NEEDLE {
            return None;
        }
        len = (len * 2 / 3).max(MIN_NEEDLE);
    }
}

pub fn locate_runaways(report: &mut LogReport, sources: &[(PathBuf, String)]) {
    for d in &mut report.diagnostics {
        if let Some(text) = runaway_text(d)
            && let Some((path, line)) = locate_runaway(text, sources)
        {
            (d.path, d.line) = (path, Some(line));
        }
    }
}
pub(crate) fn runaway_text(d: &Diagnostic) -> Option<&str> {
    Some(
        d.context
            .as_deref()?
            .strip_prefix("Runaway ")?
            .split_once("? ")?
            .1,
    )
}
fn strip_par(mut rest: &str) -> String {
    let mut out = String::with_capacity(rest.len());
    while let Some(at) = rest.find("\\par") {
        let after = &rest[at + 4..];
        out.push_str(&rest[..at]);
        if after.starts_with(|c: char| c.is_ascii_alphabetic()) {
            out.push_str("\\par");
        }
        rest = after;
    }
    out.push_str(rest);
    out
}
fn squash_source(source: &str) -> (String, Vec<usize>) {
    let (mut text, mut starts) = (String::with_capacity(source.len()), Vec::new());
    for line in source.split('\n') {
        starts.push(text.len());
        let mut esc = false;
        for c in line.chars() {
            if c == '%' && !esc {
                break;
            }
            esc = c == '\\' && !esc;
            if !c.is_whitespace() {
                text.push(c);
            }
        }
    }
    (text, starts)
}

// --- Biber / BibTeX .blg parsing ---

pub fn parse_blg(blg: &str, bib_sources: &[PathBuf]) -> Vec<Diagnostic> {
    let (mut out, mut cur, mut lines) = (Vec::new(), None::<PathBuf>, blg.lines().peekable());
    let fb = |c: &Option<PathBuf>| {
        c.clone()
            .or_else(|| bib_sources.first().cloned())
            .unwrap_or_default()
    };
    let mut emit = |p, l, s, m: &str, src| out.push(diag(p, l, s, m.trim().into(), None, src));
    fn line_of(s: &str) -> Option<(Option<u32>, &str)> {
        let (n, f) = s.split_once(" of file ")?;
        (is_digits(n) && !f.is_empty()).then(|| (n.parse().ok(), f))
    }
    while let Some(line) = lines.next() {
        if let Some(f) = line
            .split_once("Found BibTeX data source '")
            .and_then(|(_, r)| r.split_once('\''))
            .map(|(f, _)| f)
            .filter(|f| !f.is_empty())
        {
            cur = Some(source_path(f, bib_sources));
        } else if let Some((sev, msg)) = parse_biber(line) {
            let loc = msg
                .strip_prefix("BibTeX subsystem: ")
                .and_then(|r| r.split_once(", line "))
                .and_then(|(f, r)| r.split_once(", ").map(|(l, m)| (f, l, m)))
                .filter(|(f, l, _)| !f.is_empty() && is_digits(l));
            let (p, l, t) = match loc {
                Some((file, l, rest)) => {
                    let p = if file.contains("biber_tmp_") || file.ends_with(".utf8") {
                        cur.clone()
                            .unwrap_or_else(|| source_path(file, bib_sources))
                    } else {
                        source_path(file, bib_sources)
                    };
                    let m = rest.trim();
                    (p, l.parse().ok(), m.strip_prefix("warning: ").unwrap_or(m))
                }
                None => (fb(&cur), None, msg),
            };
            emit(p, l, sev, t, DiagSource::Biber);
        } else if let Some((_, f)) = line
            .strip_prefix("Database file #")
            .and_then(|r| r.split_once(": "))
            .filter(|(n, f)| is_digits(n) && !f.is_empty())
        {
            cur = Some(source_path(f.trim(), bib_sources));
        } else if let Some(msg) = line.strip_prefix("Warning--") {
            let (p, l) = lines
                .peek()
                .and_then(|n| line_of(n.strip_prefix("--line ")?))
                .map_or_else(
                    || (fb(&cur), None),
                    |(l, f)| (source_path(f.trim(), bib_sources), l),
                );
            emit(p, l, Severity::Warning, msg, DiagSource::Bibtex);
        } else if line.contains("---") {
            if let Some((msg, rest)) = line.split_once("---line ")
                && !msg.is_empty()
                && let Some((l, f)) = line_of(rest)
            {
                emit(
                    source_path(f.trim(), bib_sources),
                    l,
                    Severity::Error,
                    msg,
                    DiagSource::Bibtex,
                );
            } else if let Some((msg, f)) = line.split_once("---while reading file ")
                && !msg.is_empty()
                && !f.is_empty()
            {
                emit(
                    PathBuf::from(f.trim()),
                    None,
                    Severity::Error,
                    msg,
                    DiagSource::Bibtex,
                );
            }
        } else if let Some(f) = line.strip_prefix("I couldn't open ").and_then(|r| {
            ["database file ", "style file ", "auxiliary file "]
                .into_iter()
                .find_map(|p| r.strip_prefix(p))
                .filter(|f| !f.is_empty())
        }) {
            emit(
                source_path(f.trim(), bib_sources),
                None,
                Severity::Error,
                line,
                DiagSource::Bibtex,
            );
        }
    }
    out
}

fn parse_biber(line: &str) -> Option<(Severity, &str)> {
    let (num, rest) = line.strip_prefix('[')?.split_once("] ")?;
    let (loc, rest) = rest.split_once("> ")?;
    let (module, lno) = loc.rsplit_once(':')?;
    if !is_digits(num)
        || !is_digits(lno)
        || module.is_empty()
        || !module
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_:.-".contains(&b))
    {
        return None;
    }
    rest.strip_prefix("WARN - ")
        .map(|m| (Severity::Warning, m))
        .or_else(|| {
            rest.strip_prefix("ERROR - ")
                .or_else(|| rest.strip_prefix("FATAL - "))
                .map(|m| (Severity::Error, m))
        })
}

fn source_path(name: &str, sources: &[PathBuf]) -> PathBuf {
    let written = norm(Path::new(name));
    let mut wb = written.clone().into_os_string();
    wb.push(".bib");
    let wb = PathBuf::from(wb);
    sources
        .iter()
        .find(|s| s.ends_with(&written) || (written.extension().is_none() && s.ends_with(&wb)))
        .or_else(|| {
            written
                .file_name()
                .and_then(|n| sources.iter().find(|s| s.file_name() == Some(n)))
        })
        .cloned()
        .unwrap_or(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(log: &str) -> LogReport {
        parse_log(log, Path::new("/w"), &|p| {
            p.extension()
                .is_some_and(|e| e == "tex" || e == "sty" || e == "aux")
        })
    }
    fn brief(diags: &[Diagnostic]) -> Vec<(String, Option<u32>, Severity, &str)> {
        diags
            .iter()
            .map(|d| {
                (
                    d.path.to_string_lossy().replace('\\', "/"),
                    d.line,
                    d.severity,
                    d.message.as_str(),
                )
            })
            .collect()
    }
    #[test]
    fn logs_runaways_and_blg() {
        macro_rules! rows { ($($p:literal, $l:expr, $s:ident, $m:literal;)*) => { [$(($p.into(), $l, Severity::$s, $m)),*] }; }
        let log = "(./main.tex (/usr/share/x.sty (3.1.11a) )\n(./ch/a.tex\n\nLaTeX Warning: W1 on input line 3.\n\n)\n\nLaTeX Warning: W2 on input line 9.\n\n)\n";
        assert_eq!(
            brief(&parse(log).diagnostics),
            rows! { "/w/ch/a.tex", Some(3), Warning, "W1 on input line 3."; "/w/main.tex", Some(9), Warning, "W2 on input line 9."; }
        );
        let r = parse(
            "(./main.tex (C:/texlive/2026/geometry.sty\nC:/texlive/2026/geometry.sty:1005: Package keyval Error: margn undefined.\nl.1005 \\ProcessOptionsKV[p]{Gm}\n\n)(\"C:\\Program Files\\MiKTeX\\amsmath.sty\"\nC:\\Program Files\\MiKTeX\\amsmath.sty:93: LaTeX Error: Unknown option `foo' for package `amsmath'.\nl.93 \\ProcessOptions\\par\n                        \n\n)\nLaTeX Warning: R1 on input line 9.\n\n)\n",
        );
        assert!(
            r.diagnostics.len() == 3
                && r.diagnostics[0].line == Some(1005)
                && r.diagnostics[1].context.as_deref() == Some("\\ProcessOptions\\par <HERE>")
        );
        #[cfg(unix)]
        assert_eq!(brief(&parse("(./main.tex (./notes: draft/a:b.tex\n./notes: draft/a:b.tex:3: Undefined control sequence.\nl.3 \\foo\n\n/w/12:30/c.tex:7: Package x Error: y:2: z.\nl.7 \\bar\n\n)\n)\n").diagnostics),
            rows! { "/w/notes: draft/a:b.tex", Some(3), Error, "Undefined control sequence."; "/w/12:30/c.tex", Some(7), Error, "Package x: y:2: z."; });
        let files = [
            "main.tex",
            "chap (1).tex",
            "my chapter.tex",
            "fig (a)/x.tex",
        ];
        let exists = |p: &Path| files.iter().any(|f| p == Path::new(".").join(f));
        assert_eq!(parse_log("(./main.tex\nLaTeX Warning: R1 on input line 3.\n\n(./chap (1).tex\nLaTeX Warning: R2 on input line 1.\n\n) (./my chapter.tex\nLaTeX Warning: R3 on input line 1.\n\n) (./fig (a)/x.tex\n./fig (a)/x.tex:1: Undefined control sequence.\nl.1 \\x\n\n)\nLaTeX Warning: R5 on input line 8.\n\n)\n", Path::new("/w"), &exists).diagnostics.len(), 5);
        assert_eq!(parse("(./main.tex\n./main.tex:66: Undefined control sequence.\nl.66 is an \\equivalnce\n                       of categories.\n\n)\n").diagnostics[0].context.as_deref(), Some("is an \\equivalnce <HERE> of categories."));
        assert_eq!(parse("(./main.tex\nRunaway argument?\n{unclosed \\par end. \n./main.tex:4: File ended while scanning use of \\emph .\nl.4 \\input{sec}\n\n)\n").diagnostics[0].context.as_deref(), Some("Runaway argument? {unclosed \\par end."));
        assert_eq!(parse("(./main.tex\n./main.tex:5: Package babel Error: Unknown option `x'.\n(babel)                not found.\nl.5 \\begin{document}\n\n)\n").diagnostics[0].message, "Package babel: Unknown option `x'. not found.");
        let emerg = parse(
            "**doc\n! Emergency stop.\n<*> doc\n\n*** (job aborted, no legal \\end found)\n\nNo pages of output.\n",
        );
        assert!(emerg.fatal && emerg.diagnostics.len() == 2);
        assert_eq!(brief(&parse("(./main.tex [1{/a.map}pdfTeX warning (ext4): dup\nl.18 \\end{document}\n]\n\nwarning  (pdf backend): dup2\n)\n").diagnostics),
            rows! { "/w/main.tex", Some(18), Warning, "pdfTeX: dup"; "/w/main.tex", None, Warning, "LuaTeX: dup2"; });
        assert!(parse("(./main.tex\nLaTeX Warning: Label(s) may have changed. Rerun to get cross-references right.\n\n)\n").rerun);
        assert!(!parse("(./main.tex\nPackage biblatex Warning: Please verify and rerun LaTeX afterwards.\n\n)\n").rerun);
        assert_eq!(parse("(./main.tex\nUnderfull \\vbox (badness 10000) has occurred while \\output is active []\n\nOverfull \\hbox (2.0pt too wide) in alignment at lines 7--9\n []\n\nOverfull \\hbox (2.0pt too wide) in alignment at lines 7--9\n []\n\n)\n").diagnostics.len(), 2);
        let wrap = |l: &str| {
            let mut s = l
                .as_bytes()
                .chunks(DEFAULT_WRAP)
                .map(|c| std::str::from_utf8(c).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            if !l.is_empty() && l.len().is_multiple_of(DEFAULT_WRAP) {
                s.push('\n');
            }
            s
        };
        let logical = [
            "This is pdfTeX",
            "(./main.tex (/a/long/path/to/some/very/long/package/file/name/here/thing.sty)",
            "(./chapters/a-very-long-chapter-file-name-that-goes-on-for-a-while/sec.tex",
            "",
            "Class amsart Warning: Abstract should precede \\maketitle; reported on input line 32.",
            "",
            ")",
            &format!("({})", "x".repeat(77)),
            "LaTeX Warning: Reference `thm:nonexistent' on page 1 undefined on input line 44.",
            "",
            ")",
        ];
        let wlog = logical
            .iter()
            .enumerate()
            .map(|(i, l)| if i == 0 { (*l).to_owned() } else { wrap(l) })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            logical_lines(&wlog)
                .into_iter()
                .map(Cow::into_owned)
                .collect::<Vec<_>>(),
            logical
        );
        macro_rules! out_chk { ($($l:literal => $f:literal, $p:expr;)*) => { $(assert_eq!(parse($l).output, Some((PathBuf::from($f), $p)));)* }; }
        out_chk! {
            "Output written on .build/main.pdf (5 pages, 223399 bytes)." => "/w/.build/main.pdf", 5;
            "Output written on main.xdv (1 page, 9 bytes)." => "/w/main.xdv", 1;
            "Output written on w_xelatex.pdf (5 pages)." => "/w/w_xelatex.pdf", 5;
            "Output written on \"my doc.pdf\" (2 pages, 10 bytes)." => "/w/my doc.pdf", 2;
        }
        assert!(
            tex_context("\\input{x}", Some("         ^^M")) == "\\input{x} <HERE>"
                && job_file(Path::new("/w"), "\"my doc\"") == Some(PathBuf::from("/w/my doc.tex"))
                && job_file(Path::new("/w"), "&pdflatex").is_none()
        );
        let mk = |fs: &[(&str, &str)]| {
            fs.iter()
                .map(|(p, t)| (PathBuf::from(p), (*t).to_owned()))
                .collect::<Vec<_>>()
        };
        macro_rules! rw { ($($fs:expr, $t:literal => $w:expr;)*) => { $({ let w: Option<(&str, u32)> = $w; assert_eq!(locate_runaway($t, &mk($fs)), w.map(|(p, l)| (PathBuf::from(p), l))); })* }; }
        rw! {
            &[("/p/ch.tex", "\\section{O}\n"), ("/p/main.tex", "Intro.\n% {SGA1\nGrothendieck~\\cite{SGA1, in~\\cite{Vistoli}.\n")], "{SGA1, in~\\cite {Vistoli}.\\ETC." => Some(("/p/main.tex", 3));
            &[("/p/main.tex", "a\n\\begin{t}\nis an \\emph{equivalence of categories.\n\\end{t}\n\n\\begin{p}\n")], "{equivalence of categories. \\end {t} \\par \\begin {p} \\ETC." => Some(("/p/main.tex", 3));
            &[("/p/main.tex", "x\n\\footnote{Fifty \\% of all % c\nfootnotes never end.\n")], "{Fifty \\% of all footnotes never end. \\par \\ETC." => Some(("/p/main.tex", 2));
            &[("/p/main.tex", "one\ntwo \\emph{unclosed text here\n\\par more\n")], "{unclosed text here more\\ETC." => Some(("/p/main.tex", 2));
            &[("/p/main.tex", "nothing\n")], "{different text\\ETC." => None;
            &[("/p/main.tex", "nothing\n")], "{ab\\ETC." => None;
        }
        assert_eq!(strip_par("a \\par b \\parbox{x}\\par"), "a  b \\parbox{x}");
        let err = |l, c: &str| {
            diag(
                "/p/main.tex".into(),
                l,
                Severity::Error,
                "File ended.".into(),
                Some(c.into()),
                DiagSource::Tex,
            )
        };
        let mut r = LogReport {
            diagnostics: vec![
                err(
                    Some(4),
                    "Runaway argument? {unclosed text that runs on \\par until the file ends.",
                ),
                err(None, "Runaway argument? {nowhere at all\\ETC."),
                err(Some(9), "x <HERE> y"),
            ],
            ..LogReport::default()
        };
        let srcs = mk(&[
            ("/p/main.tex", "\\input{sec}\n"),
            (
                "/p/sec.tex",
                "Some.\nMore \\emph{unclosed text that runs on\n\nuntil the file ends.\n",
            ),
        ]);
        locate_runaways(&mut r, &srcs);
        let got: Vec<_> = r
            .diagnostics
            .iter()
            .map(|d| (d.path.to_str(), d.line))
            .collect();
        assert_eq!(
            got,
            [
                (Some("/p/sec.tex"), Some(2)),
                (Some("/p/main.tex"), None),
                (Some("/p/main.tex"), Some(9))
            ]
        );

        let blg = "[117] bibtex.pm:1519> INFO - Found BibTeX data source 'refs.bib'\n\
                   [139] Utils.pm:480> ERROR - BibTeX subsystem: /tmp/biber_tmp_aW4R/8fe4.utf8, line 37, syntax error: at end of input\n\
                   [140] Biber.pm:132> WARN - BibTeX subsystem: /tmp/biber_tmp_aW4R/8fe4.utf8, line 35, warning: possible runaway\n\
                   [147] Biber.pm:132> WARN - I didn't find 'Lurie'\n[140] Biber.pm:134> INFO - WARNINGS: 1\n";
        let d = parse_blg(
            blg,
            &[PathBuf::from("/p/other.bib"), PathBuf::from("/p/refs.bib")],
        );
        assert!(d.iter().all(|x| x.source == DiagSource::Biber));
        assert_eq!(
            brief(&d),
            rows! { "/p/refs.bib", Some(37), Error, "syntax error: at end of input"; "/p/refs.bib", Some(35), Warning, "possible runaway"; "/p/refs.bib", None, Warning, "I didn't find 'Lurie'"; }
        );
        assert_eq!(
            brief(&parse_blg("[2] Biber.pm:1> ERROR - Missing!\n", &[])),
            rows! { "", None, Error, "Missing!"; }
        );
        let bt = "Database file #1: refs.bib\nExpected `,'---line 12 of file refs.bib\n : @a{x\nWarning--undef\n--line 20 of file refs.bib\nWarning--no entry\nI couldn't open database file nope.bib\nNo \\citation---while reading file main.aux\n";
        let d2 = parse_blg(bt, &[PathBuf::from("/p/refs.bib")]);
        assert!(d2.iter().all(|x| x.source == DiagSource::Bibtex));
        assert_eq!(
            brief(&d2),
            rows! { "/p/refs.bib", Some(12), Error, "Expected `,'"; "/p/refs.bib", Some(20), Warning, "undef"; "/p/refs.bib", None, Warning, "no entry"; "nope.bib", None, Error, "I couldn't open database file nope.bib"; "main.aux", None, Error, "No \\citation"; }
        );
        let srcs = [
            PathBuf::from("/p/bib/refs.bib"),
            PathBuf::from("/p/more.bib"),
        ];
        for (a, b) in [
            ("bib/refs.bib", "/p/bib/refs.bib"),
            ("./bib/refs", "/p/bib/refs.bib"),
            ("refs.bib", "/p/bib/refs.bib"),
            ("more", "/p/more.bib"),
            ("x/none.bib", "x/none.bib"),
        ] {
            assert_eq!(source_path(a, &srcs), Path::new(b));
        }
    }
}
