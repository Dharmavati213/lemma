//! Main-thread agent file tools (`ReadFile`, `Edit`, `Write`, ACP `ReadText`/`WriteText`).

use crate::document::DocRef;
use crate::workspace::{self, Workspace};
use crate::{review_ui, saver};
use gio::prelude::*;
use lemma_agent::{EditorRequest, ToolContent, ToolReply};
use lemma_core::{LineIndex, Origin, PathError, TextEdit, agent_text, fnv1a64};
use lemma_review::{EditError, minimal_edits, str_replace};
use std::{
    borrow::Cow,
    fmt::{self, Write as _},
    future::Future,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    rc::Rc,
};

pub const DEFAULT_READ_LIMIT: u32 = 2000;
pub const MAX_LINE_CHARS: usize = 2000;
pub const READ_MAX_BYTES: usize = 256 << 10;
pub const READ_WHOLE_MAX: u64 = 8 << 20;
pub const LIVE_TEXT_MAX: u64 = 64 << 20;
const COUNT_AHEAD: u64 = 16 << 20;
const CONTEXT_LINES: u32 = 3;
const MAX_QUOTED_LINES: usize = 120;

macro_rules! def_types { ($($it:item)*) => { $($it)* }; }
macro_rules! one_liners { ($($it:item)*) => { $($it)* }; }

def_types! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ToolError {
        OutsideRoot, Path(String), Missing(String), NotAFile(String), Special(String),
        Read(String), CreateDir(String), ChangedOnDisk(String), NotFound, NotUnique(usize),
        EmptyOldString, Unchanged, OffsetPastEnd { offset: u32, lines: usize },
        Apply(String), Unsupported(&'static str), Protected(String),
    }
    type Target = (PathBuf, String);
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ToolError as E;
        match self {
            E::OutsideRoot => f.write_str("path outside project root"),
            E::Path(m) | E::Read(m) | E::CreateDir(m) => f.write_str(m),
            E::NotFound => f.write_str(
                "old_string not found — the user may have edited this region; call read_file",
            ),
            E::EmptyOldString => f.write_str(
                "old_string is empty; use write to create a file or replace its whole content",
            ),
            E::Unchanged => {
                f.write_str("old_string and new_string are identical; nothing to change")
            }
            E::Missing(r) => write!(f, "file does not exist: {r}"),
            E::NotAFile(r) => write!(f, "{r} is a directory, not a file"),
            E::Special(r) => write!(
                f,
                "{r} is not a regular file (a named pipe, a socket or a device); it was not read or written"
            ),
            E::ChangedOnDisk(r) => write!(
                f,
                "{r} was changed by another program while the editor holds changes to it that are not saved or not yet reviewed; it was not edited"
            ),
            E::NotUnique(n) => write!(
                f,
                "old_string matches {n} times; add context or set replace_all"
            ),
            E::OffsetPastEnd { offset, lines } => write!(
                f,
                "offset {offset} is past the end of the file ({lines} lines)"
            ),
            E::Apply(m) => write!(f, "could not apply the edit: {m}"),
            E::Unsupported(t) => write!(f, "{t} is not handled by the file tools"),
            E::Protected(r) => write!(
                f,
                "{r} may not be written with Lemma's tools: latexmk runs latexmkrc files as code at every build, and other programs read hidden files and directories (such as .git) as configuration; ask the user to make this change"
            ),
        }
    }
}

impl std::error::Error for ToolError {}
impl From<EditError> for ToolError {
    one_liners! {
        fn from(e: EditError) -> Self { match e { EditError::NotFound => Self::NotFound, EditError::NotUnique(n) => Self::NotUnique(n), EditError::Empty => Self::EmptyOldString } }
    }
}

one_liners! {
    pub fn apply(ws: &Rc<Workspace>, call: u64, req: EditorRequest) -> impl Future<Output = ToolReply> + use<> { let (reply, ws) = (perform(ws, call, req), ws.clone()); async move { let mut r = reply.await; if let Some(fb) = review_ui::drain_feedback(&ws) && let Some(ToolContent::Text(t)) = r.content.first_mut() { _ = write!(t, "\n\n{fb}"); } r } }
    pub(crate) fn perform(ws: &Rc<Workspace>, call: u64, req: EditorRequest) -> impl Future<Output = ToolReply> + use<> { let ws = ws.clone(); async move { let (text, is_error) = match run_req(&ws, call, req).await { Ok(t) => (t, false), Err(e) => (e.to_string(), true) }; ToolReply { content: vec![ToolContent::Text(text)], is_error } } }
    fn err_read((p, rel): &Target, msg: &str) -> ToolError { ToolError::Read(format!("cannot read {rel}: {}", agent_text(msg, p))) }
    fn resolve(ws: &Workspace, path: &Path, writable: bool) -> Result<Target, ToolError> { let root = ws.root(); let p = root.resolve(path).map_err(|e| match e { PathError::OutsideProject(_) => ToolError::OutsideRoot, PathError::Io(m) => ToolError::Path(m) })?; let rel = root.agent_name(&p); if writable && is_protected(Path::new(&rel)) { return Err(ToolError::Protected(rel)); } Ok((p, rel)) }
    pub fn is_protected(rel: &Path) -> bool { rel.components().any(|c| { let n = c.as_os_str().to_string_lossy(); let open = n.split(':').next().unwrap_or_default().trim_end_matches(['.', ' ']); n.starts_with('.') || open.eq_ignore_ascii_case("latexmkrc") }) }
    fn uses_crlf(s: &str) -> bool { let c = s.matches("\r\n").count(); c > 0 && c * 2 >= s.matches('\n').count() }
    fn to_crlf(s: &str) -> Cow<'_, str> { if s.contains('\n') { Cow::Owned(s.replace("\r\n", "\n").replace('\n', "\r\n")) } else { Cow::Borrowed(s) } }
    fn release_unused(ws: &Workspace, doc: &DocRef) { if !doc.is_open() && doc.review.borrow().is_none() { ws.release(doc); } }
    fn numbered(s: &str, rel: &str, o: Option<u32>, l: Option<u32>) -> Result<String, ToolError> { numbered_reader(s.as_bytes(), rel, o, l, u64::MAX, false) }
    fn push_numbered(out: &mut String, n: usize, line: &str) { let line = line.strip_suffix('\r').unwrap_or(line); match line.char_indices().nth(MAX_LINE_CHARS) { Some((c, _)) => _ = writeln!(out, "{n:>6}\t{}… [line truncated]", &line[..c]), None => _ = writeln!(out, "{n:>6}\t{line}") } }
    fn changed_lines(edits: &[TextEdit], index: &LineIndex) -> Vec<(u32, u32)> { let (mut shift, mut out) = (0isize, Vec::with_capacity(edits.len())); for e in edits.iter().rev() { let s = e.range.start.saturating_add_signed(shift); let end = s + e.text.len(); let first = index.line_of(s); out.push((first, if end > s { index.line_of(end - 1) } else { first })); shift += e.delta(); } out }
    fn excerpt(index: &LineIndex, changed: &[(u32, u32)], line: impl Fn(u32) -> String) -> String { let mut lines = index.line_count(); if lines > 1 && index.line_range(lines - 1).is_empty() { lines -= 1; } let last = lines - 1; let mut regions: Vec<(u32, u32)> = Vec::new(); for &(lo, hi) in changed { let r = (lo.saturating_sub(CONTEXT_LINES), (hi + CONTEXT_LINES).min(last)); match regions.last_mut() { Some(p) if r.0 <= p.1 + 1 => p.1 = p.1.max(r.1), _ => regions.push(r) } } let (mut out, mut quoted) = (String::new(), 0); for (i, &(lo, hi)) in regions.iter().enumerate() { if i > 0 { out.push_str("   ...\n"); } for n in lo..=hi { if quoted == MAX_QUOTED_LINES { out.push_str("   ... (more changes; call read_file to see them)\n"); return out; } push_numbered(&mut out, n as usize + 1, &line(n)); quoted += 1; } } out }
    async fn stat_file(t: &Target) -> Result<Option<u64>, ToolError> { match gio::File::for_path(&t.0).query_info_future("standard::type,standard::size", gio::FileQueryInfoFlags::NONE, glib::Priority::DEFAULT).await { Ok(i) if i.file_type() == gio::FileType::Directory => Err(ToolError::NotAFile(t.1.clone())), Ok(i) if i.file_type() == gio::FileType::Special => Err(ToolError::Special(t.1.clone())), Ok(i) => Ok(Some(u64::try_from(i.size()).unwrap_or(0))), Err(e) if e.matches(gio::IOErrorEnum::NotFound) => Ok(None), Err(e) => Err(err_read(t, e.message())) } }
    async fn read_disk(t: &Target, size: u64) -> Result<String, ToolError> { if size > LIVE_TEXT_MAX { return Err(ToolError::Read(format!("cannot read {}: it is {} MiB, and a file that is not open in the editor is read whole only up to {} MiB", t.1, size >> 20, LIVE_TEXT_MAX >> 20))); } let (b, _) = gio::File::for_path(&t.0).load_contents_future().await.map_err(|e| err_read(t, e.message()))?; saver::decode(&b, None).map(|d| d.text).map_err(|e| ToolError::Read(format!("cannot read {}: {e}", t.1))) }
    async fn load_doc(ws: &Rc<Workspace>, t: &Target) -> Result<Option<DocRef>, ToolError> {
        if let Some(doc) = current_doc(ws, t).await? { return Ok(Some(doc)); }
        if stat_file(t).await?.is_none() { return Ok(None); }
        ws.get_or_load(&t.0).await.map(Some).map_err(|e| ToolError::Read(agent_text(&e, &t.0)))
    }
}

async fn current_doc(ws: &Rc<Workspace>, t: &Target) -> Result<Option<DocRef>, ToolError> {
    let Some(mut doc) = ws.get(&t.0) else {
        return Ok(None);
    };
    if doc.is_open() {
        return Ok(Some(doc));
    }
    let (mut disk, mut prev) = (None, None);
    for step in 0..4 {
        disk = match workspace::load_file(&t.0).await {
            Ok((b, _)) => Some(b),
            Err(e) if e.matches(gio::IOErrorEnum::NotFound) => None,
            Err(e) if e.matches(gio::IOErrorEnum::NotRegularFile) => {
                return Err(ToolError::Special(t.1.clone()));
            }
            Err(e) => return Err(err_read(t, e.message())),
        };
        match ws.get(&t.0) {
            Some(s) if !s.is_open() && (step == 0 || Rc::ptr_eq(&s, &doc)) => doc = s,
            other => return Ok(other),
        }
        let h = disk.as_ref().map(|b| fnv1a64(&[&b[..]]));
        if h.is_some_and(|h| doc.is_own_write(h)) || (step > 0 && h == prev) {
            break;
        }
        prev = h;
    }
    let fresh = match &disk {
        Some(b) => {
            doc.is_own_write(fnv1a64(&[&b[..]]))
                || (!doc.is_dirty()
                    && saver::decode(b, doc.charset().as_deref())
                        .is_ok_and(|d| doc.with_text(|s| s == d.text)))
        }
        None => doc.is_dirty() || review_ui::is_new_file(&doc),
    };
    if fresh {
        return Ok(Some(doc));
    }
    if doc.is_dirty() || doc.review.borrow().as_ref().is_some_and(|r| !r.is_clean()) {
        return Err(ToolError::ChangedOnDisk(t.1.clone()));
    }
    tracing::info!(
        "{} changed on disk; dropping its stale closed document",
        t.1
    );
    review_ui::drop_review(&doc);
    ws.release(&doc);
    Ok(None)
}

async fn run_req(ws: &Rc<Workspace>, call: u64, req: EditorRequest) -> Result<String, ToolError> {
    use EditorRequest as R;
    match req {
        R::ReadFile {
            path,
            offset,
            limit,
        } => {
            let t = resolve(ws, &path, false)?;
            if let Some(doc) = current_doc(ws, &t).await? {
                return doc.with_text(|s| numbered(s, &t.1, offset, limit));
            }
            let sz = stat_file(&t)
                .await?
                .ok_or_else(|| ToolError::Missing(t.1.clone()))?;
            if sz <= READ_WHOLE_MAX {
                return numbered(&read_disk(&t, sz).await?, &t.1, offset, limit);
            }
            let (p, rel) = t;
            let fail = rel.clone();
            gio::spawn_blocking(move || {
                let f = std::fs::File::open(&p)
                    .map_err(|e| ToolError::Read(format!("cannot read {rel}: {e}")))?;
                numbered_reader(
                    BufReader::with_capacity(64 << 10, f),
                    &rel,
                    offset,
                    limit,
                    COUNT_AHEAD,
                    true,
                )
            })
            .await
            .unwrap_or_else(|_| Err(ToolError::Read(format!("cannot read {fail}"))))
        }
        R::ReadText { path, line, limit } => {
            let t = resolve(ws, &path, false)?;
            let text = match current_doc(ws, &t).await? {
                Some(doc) => doc.text(),
                None => {
                    let sz = stat_file(&t)
                        .await?
                        .ok_or_else(|| ToolError::Missing(t.1.clone()))?;
                    read_disk(&t, sz).await?
                }
            };
            if line.is_none() && limit.is_none() {
                return Ok(text);
            }
            let first = line.unwrap_or(1).max(1) as usize;
            let total = text.split_inclusive('\n').count();
            if first > total && !(text.is_empty() && first == 1) {
                return Err(ToolError::OffsetPastEnd {
                    offset: first as u32,
                    lines: total,
                });
            }
            Ok(text
                .split_inclusive('\n')
                .skip(first - 1)
                .take(limit.map_or(usize::MAX, |n| n as usize))
                .collect())
        }
        R::Edit {
            path,
            old_string,
            new_string,
            replace_all,
        } => {
            let t = resolve(ws, &path, true)?;
            if old_string.is_empty() {
                return Err(ToolError::EmptyOldString);
            }
            let doc = load_doc(ws, &t)
                .await?
                .ok_or_else(|| ToolError::Missing(t.1.clone()))?;
            let edits = doc.with_text(|s| {
                if !uses_crlf(s) {
                    return str_replace(s, &old_string, &new_string, replace_all);
                }
                match str_replace(s, &to_crlf(&old_string), &to_crlf(&new_string), replace_all) {
                    Err(EditError::NotFound) => {
                        str_replace(s, &old_string, &new_string, replace_all)
                    }
                    other => other,
                }
            });
            match edits {
                Ok(e) if !e.is_empty() => {
                    apply_doc(&doc, call, &e, false, &t.1, Some("Edited")).await
                }
                r => {
                    release_unused(ws, &doc);
                    Err(r.map_or_else(ToolError::from, |_| ToolError::Unchanged))
                }
            }
        }
        R::Write { path, content } | R::WriteText { path, content } => {
            let t = resolve(ws, &path, true)?;
            let doc = match load_doc(ws, &t).await? {
                Some(doc) => doc,
                None => {
                    if let Some(p) = t.0.parent().map(Path::to_path_buf) {
                        let rel = t.1.clone();
                        gio::spawn_blocking(move || std::fs::create_dir_all(&p))
                            .await
                            .unwrap_or_else(|_| {
                                Err(std::io::Error::other("the directory job panicked"))
                            })
                            .map_err(|e| {
                                ToolError::CreateDir(format!(
                                    "cannot create the directory of {rel}: {e}"
                                ))
                            })?;
                    }
                    let Some(doc) = ws.get(&t.0) else {
                        let doc = ws.create_closed(&t.0);
                        let warn = apply_doc(
                            &doc,
                            call,
                            &[TextEdit::insert(0, &content)],
                            true,
                            &t.1,
                            None,
                        )
                        .await?;
                        let n = if content.is_empty() {
                            0
                        } else {
                            content
                                .strip_suffix('\n')
                                .unwrap_or(&content)
                                .split('\n')
                                .count()
                        };
                        let u = if n == 1 {
                            "1 line".into()
                        } else {
                            format!("{n} lines")
                        };
                        return Ok(format!("Created {} ({u})\n{warn}", t.1));
                    };
                    doc
                }
            };
            let edits = doc.with_text(|s| {
                let rhs = if uses_crlf(s) {
                    to_crlf(&content)
                } else {
                    Cow::Borrowed(content.as_str())
                };
                minimal_edits(s, &rhs)
            });
            if edits.is_empty() {
                release_unused(ws, &doc);
                return Ok(format!("{} already has this content; nothing changed", t.1));
            }
            apply_doc(&doc, call, &edits, false, &t.1, Some("Wrote")).await
        }
        other => Err(ToolError::Unsupported(crate::agent::tools::tool_name(
            &other,
        ))),
    }
}

fn numbered_reader(
    mut r: impl BufRead,
    rel: &str,
    offset: Option<u32>,
    limit: Option<u32>,
    ahead: u64,
    nul: bool,
) -> Result<String, ToolError> {
    const KEEP: usize = (MAX_LINE_CHARS + 1) * 4;
    let first = offset.unwrap_or(1).max(1) as usize;
    let end = first.saturating_add(limit.unwrap_or(DEFAULT_READ_LIMIT).max(1) as usize);
    let (mut out, mut cut_at, mut line) = (String::new(), None, Vec::new());
    let (mut n, mut cut, mut started, mut empty) = (1usize, false, false, true);
    let (mut read, mut done_at) = (0u64, None);
    let emit = |out: &mut String, cut_at: &mut Option<usize>, n: usize, b: &[u8], cut: bool| {
        if cut_at.is_some() || !(first..end).contains(&n) {
            return;
        }
        let s: Cow<'_, str> = match std::str::from_utf8(b) {
            Ok(t) => Cow::Borrowed(t),
            Err(e) if cut && e.error_len().is_none() => {
                Cow::Borrowed(std::str::from_utf8(&b[..e.valid_up_to()]).unwrap_or_default())
            }
            Err(_) => saver::decode(b, None)
                .map_or_else(|_| String::from_utf8_lossy(b), |d| Cow::Owned(d.text)),
        };
        let at = out.len();
        push_numbered(out, n, &s);
        if at > 0 && out.len() > READ_MAX_BYTES {
            out.truncate(at);
            *cut_at = Some(n);
        }
    };
    let tail = |out: &mut String, cut_at: Option<usize>, total: Option<usize>| {
        let why = cut_at.map_or_else(String::new, |_| {
            format!(
                ", not shown: the answer stops at {} KiB",
                READ_MAX_BYTES >> 10
            )
        });
        let next = cut_at.unwrap_or(end);
        match total {
            None => _ = writeln!(out, "… more lines follow{why} (read on with offset {next})"),
            Some(t) if cut_at.is_some() || end - 1 < t => {
                let rem = cut_at.map_or(t - (end - 1), |c| t + 1 - c);
                _ = writeln!(out, "… {rem} more lines{why} (read on with offset {next})");
            }
            Some(_) => {}
        }
    };
    loop {
        if (cut_at.is_some() || n >= end) && read - *done_at.get_or_insert(read) > ahead {
            tail(&mut out, cut_at, None);
            return Ok(out);
        }
        let chunk = r
            .fill_buf()
            .map_err(|e| ToolError::Read(format!("cannot read {rel}: {e}")))?;
        if chunk.is_empty() {
            break;
        }
        if nul && chunk.contains(&0) {
            return Err(ToolError::Read(format!(
                "cannot read {rel}: it contains NUL characters (is it a binary file?)"
            )));
        }
        empty = false;
        let (len, mut rest) = (chunk.len(), chunk);
        while !rest.is_empty() {
            let nl = rest.iter().position(|&b| b == b'\n');
            let piece = &rest[..nl.unwrap_or(rest.len())];
            if cut_at.is_none() && (first..end).contains(&n) {
                let room = KEEP.saturating_sub(line.len());
                line.extend_from_slice(&piece[..piece.len().min(room)]);
                cut |= piece.len() > room;
            }
            started |= !piece.is_empty();
            if let Some(i) = nl {
                emit(&mut out, &mut cut_at, n, &line, cut);
                (n, cut, started) = (n + 1, false, false);
                line.clear();
                rest = &rest[i + 1..];
            } else {
                rest = &[];
            }
        }
        r.consume(len);
        read += len as u64;
    }
    if empty {
        return Ok(format!("({rel} is empty)"));
    }
    if started {
        emit(&mut out, &mut cut_at, n, &line, cut);
    }
    let total = if started { n } else { n - 1 };
    if first > total {
        return Err(ToolError::OffsetPastEnd {
            offset: u32::try_from(first).unwrap_or(u32::MAX),
            lines: total,
        });
    }
    tail(&mut out, cut_at, Some(total));
    Ok(out)
}

async fn apply_doc(
    doc: &DocRef,
    call: u64,
    edits: &[TextEdit],
    new_file: bool,
    rel: &str,
    verb: Option<&str>,
) -> Result<String, ToolError> {
    review_ui::start_review(doc, new_file);
    doc.apply_edits(edits, Origin::Agent { call })
        .map_err(|e| ToolError::Apply(e.to_string()))?;
    review_ui::recompute(doc);
    let save = doc.save();
    let mut out = match verb {
        Some(v) => {
            let idx = doc.line_index();
            let ch = changed_lines(edits, &idx);
            let ex = if doc.gtk_lines_match() {
                excerpt(&idx, &ch, |n| doc.line_text(n).unwrap_or_default())
            } else {
                doc.with_text(|t| excerpt(&idx, &ch, |n| t[idx.line_range(n)].to_owned()))
            };
            let lo = ch.iter().map(|r| r.0).min().unwrap_or(0) + 1;
            let hi = ch.iter().map(|r| r.1).max().unwrap_or(0) + 1;
            let span = if lo == hi {
                format!("line {lo}")
            } else {
                format!("lines {lo}–{hi}")
            };
            format!("{v} {rel}: {span}\n{ex}")
        }
        None => String::new(),
    };
    if let Err(e) = save.await {
        let msg = agent_text(&e.to_string(), doc.path());
        _ = writeln!(
            out,
            "Warning: the change is in the editor, but saving {rel} failed: {msg}"
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nf(p: &Path, o: Option<u32>, l: Option<u32>, ahead: u64) -> Result<String, ToolError> {
        let f = std::fs::File::open(p).unwrap();
        numbered_reader(
            BufReader::with_capacity(64 << 10, f),
            "x.tex",
            o,
            l,
            ahead,
            true,
        )
    }

    #[test]
    #[rustfmt::skip]
    fn numbered_and_streaming() {
        let (long, n) = ("é".repeat(MAX_LINE_CHARS + 5), |s, o, l| numbered(s, "x.tex", o, l));
        assert_eq!(n("a\nb\nc\n", None, None).unwrap(), "     1\ta\n     2\tb\n     3\tc\n");
        assert_eq!(n("a\nb\nc\n", Some(2), Some(1)).unwrap(), "     2\tb\n… 1 more lines (read on with offset 3)\n");
        assert_eq!((n("no newline", None, None).unwrap(), n("", None, None).unwrap()), ("     1\tno newline\n".into(), "(x.tex is empty)".into()));
        assert_eq!(n("a\nb\nc\n", Some(9), None), Err(ToolError::OffsetPastEnd { offset: 9, lines: 3 }));
        let t = n(&long, None, None).unwrap();
        assert!(t.ends_with("… [line truncated]\n") && t.matches('é').count() == MAX_LINE_CHARS);
        let dir = std::env::temp_dir().join(format!("lemma-rf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.tex");
        let many: String = (1..=5000).map(|i| format!("line {i} {}\n", "x".repeat(100))).collect();
        let (a, b) = (format!("a\n{long}\nb"), format!("{long}\r\n"));
        for s in ["a\nb\nc\n", "no newline", "\n", "\n\n", "", "alpha\r\nbeta\r\n", &a, &b, &many] {
            std::fs::write(&f, s).unwrap();
            for (o, l) in [(None, None), (Some(2), Some(1)), (Some(3), None), (Some(9), None), (Some(4000), Some(3000)), (None, Some(5000))] {
                assert_eq!(nf(&f, o, l, COUNT_AHEAD), n(s, o, l));
            }
        }
        let out = n(&many, None, Some(5000)).unwrap();
        let last = out.lines().last().unwrap();
        let next: usize = last.strip_suffix(')').unwrap().rsplit(' ').next().unwrap().parse().unwrap();
        assert!(out.len() <= READ_MAX_BYTES + 200 && last.starts_with(&format!("… {} more lines, not shown: the answer stops at 256 KiB", 5001 - next)));
        assert!(nf(&f, None, Some(5000), 0).unwrap().contains("… more lines follow, not shown: the answer stops at 256 KiB"));
        std::fs::write(&f, b"caf\xe9\nok\n").unwrap();
        assert_eq!(nf(&f, None, None, COUNT_AHEAD).unwrap(), "     1\tcafé\n     2\tok\n");
        std::fs::write(&f, b"a\nb\0c\n").unwrap();
        assert!(matches!(nf(&f, None, None, COUNT_AHEAD), Err(ToolError::Read(e)) if e.contains("NUL")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[rustfmt::skip]
    fn edits_excerpts_protected_and_crlf() {
        let edits = vec![TextEdit::delete(9..12), TextEdit { range: 3..5, text: "x\ny".into() }];
        let mut s = String::from("l0\nl1\nl2\nl3\n");
        lemma_core::apply_all(&mut s, &edits);
        assert_eq!(changed_lines(&edits, &LineIndex::new(&s)), vec![(1, 2), (4, 4)]);
        let ex = |t: &str, c: &[(u32, u32)]| { let i = LineIndex::new(t); excerpt(&i, c, |n| t[i.line_range(n)].to_owned()) };
        let t30: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        let nums: Vec<_> = ex(&t30, &[(9, 9), (12, 12), (25, 25)]).lines().map(|l| l.split('\t').next().unwrap().trim().to_owned()).collect();
        assert_eq!(nums.join(","), "7,8,9,10,11,12,13,14,15,16,...,23,24,25,26,27,28,29");
        for (t, c) in [("a\nb\n", (1, 1)), ("a\nb", (1, 1)), ("a\r\nb\r\n", (1, 1)), ("a\nb\n", (2, 2))] { assert_eq!(ex(t, &[c]), "     1\ta\n     2\tb\n"); }
        assert_eq!(ex("", &[(0, 0)]), "     1\t\n");
        let bad = "latexmkrc .latexmkrc chapters/latexmkrc LatexMkRc .git/config .git/hooks/pre-commit .envrc sub/.hidden/file.tex latexmkrc. latexmkrc::$DATA chapters/latexmkrc:x";
        assert!(bad.split(' ').all(|r| is_protected(Path::new(r))) && is_protected(Path::new("latexmkrc ")) && is_protected(Path::new("LatexMkRc. .")));
        let ok = "main.tex chapters/intro.tex latexmkrc.tex refs.bib my.latexmkrc latexmkrc.d/main.tex";
        assert!(ok.split(' ').all(|r| !is_protected(Path::new(r))));
        assert!(uses_crlf("a\r\nb\r\n") && uses_crlf("a\r\nb\r\nc\n") && !uses_crlf("a\nb\nc\r\n") && !uses_crlf("x") && to_crlf("a\nb\r\nc") == "a\r\nb\r\nc" && matches!(to_crlf("x"), Cow::Borrowed(_)));
        assert!(ToolError::NotFound.to_string().contains("call read_file") && ToolError::NotUnique(3).to_string().contains("matches 3 times") && ToolError::OutsideRoot.to_string() == "path outside project root");
    }
}
