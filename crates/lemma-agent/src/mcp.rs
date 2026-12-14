//! In-process MCP server (JSON-RPC 2.0, newline-delimited) over a Unix socket (loopback TCP on Windows).

use super::{EditorRequest, ToolCall, ToolContent, ToolReply, lock};
use crate::transport::{self, Listener, Stream};
use serde::Deserialize;
use serde_json::{Map, Value, json as j};
use std::collections::{HashMap, VecDeque};
#[cfg(unix)]
use std::os::{
    fd::AsRawFd,
    unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    net::Shutdown,
    path::{Path, PathBuf},
};

pub const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18"];
pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
pub const SERVER_NAME: &str = "lemma";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const COMPILE_GRACE: Duration = Duration::from_secs(20);
pub const RENDER_GRACE: Duration = Duration::from_secs(10);
pub const DEFAULT_BUILD_TIMEOUT: Duration = Duration::from_secs(180);
pub const TIMEOUT_TEXT: &str = "editor did not answer in time";
pub const TOOL_NAMES: [&str; 10] = [
    "read_file",
    "edit",
    "write",
    "list_files",
    "outline",
    "compile",
    "get_diagnostics",
    "get_selection",
    "render_page",
    "get_review_state",
];
pub const MAX_CONNECTIONS: usize = 64;
pub const MAX_IN_FLIGHT: usize = 32;
pub const MAX_MESSAGE_BYTES: usize = 32 << 20;
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const POLL_SLICE: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    pub tool: Duration,
    pub compile: Duration,
    pub handshake: Duration,
}
impl Timeouts {
    pub fn for_build_timeout(build: Duration) -> Self {
        Self {
            tool: TOOL_TIMEOUT,
            compile: build.saturating_add(COMPILE_GRACE),
            handshake: HANDSHAKE_TIMEOUT,
        }
    }
    pub fn for_request(&self, req: &EditorRequest) -> Duration {
        match req {
            EditorRequest::Compile => self.compile,
            EditorRequest::RenderPage { .. } => {
                self.compile.saturating_add(RENDER_GRACE).max(self.tool)
            }
            _ => self.tool,
        }
    }
}
impl Default for Timeouts {
    fn default() -> Self {
        Self::for_build_timeout(DEFAULT_BUILD_TIMEOUT)
    }
}

const RO_NOTE: &str = "This tool changes nothing: files change only through edit and write, and the user reviews every change you make as red/green hunks.";
const PATH_REL: &str = "absolute, or relative to the project root, with / between its names on every system, as in chapters/intro.tex; on Windows \\ is accepted too";

pub fn tool_definitions() -> Value {
    static CACHE: OnceLock<Value> = OnceLock::new();
    CACHE.get_or_init(|| {
        let s = |d: String| j!({"type": "string", "description": d});
        let i = |d: &str| j!({"type": "integer", "minimum": 1, "description": d});
        let anns = [
            j!({"readOnlyHint": true, "openWorldHint": false}),
            j!({"readOnlyHint": false, "openWorldHint": false}),
            j!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false}),
        ];
        type Spec = (&'static str, &'static str, String, Value, &'static [&'static str], usize);
        let specs: [Spec; 10] = [
            ("read_file", "Read file",
             "Reads a file of the LaTeX project as it is in the editor right now: the live buffer, including the user's unsaved typing and your pending changes. The user reviews every change you make as red/green hunks and may have accepted, rejected or modified some since you last looked. Use this instead of the built-in Read for project files.\n\nUsage:\n- file_path is an absolute path or a path relative to the project root. Paths outside the project root are refused.\n- By default it reads up to 2000 lines from the start of the file. For a long file you can pass offset (the 1-based line to start from) and limit (the number of lines), but reading the whole file is usually better.\n- Lines longer than 2000 characters are truncated.\n- Results use cat -n format: spaces, the line number and a tab, then the text of the line. The prefix is not part of the file.\n- Re-read a region before editing it again: the user may have changed it.".into(),
             j!({"file_path": s(format!("The path of the file to read: {PATH_REL}")), "offset": i("The line number to start reading from (1-based). Only provide if the file is too large to read at once"), "limit": i("The number of lines to read (default 2000). Only provide if the file is too large to read at once")}),
             &["file_path"], 0),
            ("edit", "Edit file",
             "Performs an exact string replacement in a file of the LaTeX project. The change goes into the editor buffer and to disk at once, and the user reviews it as red/green hunks that they accept or reject one by one.\n\nUsage:\n- Read the file with read_file first. When you copy text from read_file output, preserve the exact indentation (tabs/spaces) as it appears AFTER the line number prefix (spaces + line number + tab); never include any part of the prefix in old_string or new_string.\n- The edit FAILS if old_string does not occur in the file (the user may have edited that region: call read_file again) or occurs more than once. Add surrounding context to make it unique, or set replace_all to change every occurrence, e.g. to rename a label or macro.\n- Prefer small, focused edits over rewriting large regions: every change becomes a hunk the user has to review.\n- Tool results may carry a <review_feedback> block with the user's decisions on earlier hunks. Do not re-apply a change the user rejected unless they ask for it.\n- Paths outside the project root are refused.".into(),
             j!({"file_path": s(format!("The path of the file to modify: {PATH_REL}")), "old_string": s("The text to replace".into()), "new_string": s("The text to replace it with (must be different from old_string)".into()), "replace_all": {"type": "boolean", "default": false, "description": "Replace all occurrences of old_string (default false)"}}),
             &["file_path", "old_string", "new_string"], 1),
            ("write", "Write file",
             "Writes a whole file of the LaTeX project, creating it and its directories if needed. The new content goes into the editor buffer and to disk at once, and the user reviews the difference from the previous content as red/green hunks (a new file is a single hunk they can reject).\n\nUsage:\n- This overwrites an existing file. Read it with read_file first, and prefer edit for changes to an existing file: it is cheaper and gives smaller hunks.\n- Only create files the task needs.\n- file_path is an absolute path or a path relative to the project root. Paths outside the project root are refused.".into(),
             j!({"file_path": s(format!("The path of the file to write: {PATH_REL}")), "content": s("The content to write to the file".into())}),
             &["file_path", "content"], 1),
            ("list_files", "List project files", format!("Lists the files of the LaTeX project: first the files of the document (the root document, then the files it includes), then the other files under the project root, at most 500 in all. Build output, files TeX generates, .git and hidden directories are left out. Paths are relative to the project root and written with / on every system, ready for \\input{{…}} and for the other tools. {RO_NOTE}"), j!({}), &[], 0),
            ("outline", "Document outline", format!("Returns the structure of the document from the editor's live text: sectioning commands, theorem-like environments, labels and included files, with 1-based line numbers. Without file_path it covers every file of the document, starting at the root document. {RO_NOTE}"), j!({"file_path": s(format!("Only outline this file ({PATH_REL})"))}), &[], 0),
            ("compile", "Compile", "Compiles the project with the editor's own latexmk build (the build the user runs), waits until it finishes, and returns the status, up to 20 errors as file:line: message, the number of warnings and the page count. Use this instead of running latexmk or pdflatex in a shell, and get_diagnostics for the full list. The build writes only into its output directory; the user reviews every change you make to project files as red/green hunks.".into(), j!({}), &[], 2),
            ("get_diagnostics", "Build diagnostics", format!("Returns the errors and warnings of the last build as file:line: message, for the whole project or only for file_path. Run compile first if you changed files since the last build. {RO_NOTE}"), j!({"file_path": s(format!("Only report the diagnostics of this file ({PATH_REL})"))}), &[], 0),
            ("get_selection", "Editor selection", format!("Returns where the user is in the editor: the current file, the cursor's line and column, and the selected text (at most 20000 characters). Use it when the user says \"this\", \"here\" or \"the selection\". {RO_NOTE}"), j!({}), &[], 0),
            ("render_page", "Render PDF page", format!("Renders one page of the compiled PDF as a PNG image (1.5x scale, at most 1600 px tall) so you can check the typeset result: a formula, table, figure or page layout. The reply also names a PNG copy of the image on disk. Compile first if the PDF is out of date. {RO_NOTE}"), j!({"page": i("The page number (1-based)")}), &["page"], 0),
            ("get_review_state", "Review state", "Returns the changes still waiting for the user's review, as a unified diff per file, plus the user's recent decisions (hunks accepted, rejected or edited). A large review is cut: at most 50 changes per file and about 48 KB of diff in all; the rest is counted with the lines it spans, which read_file shows. The user reviews every change you make as red/green hunks; check this before redoing work, and do not re-apply rejected changes unless asked. This tool changes nothing.".into(), j!({}), &[], 0),
        ];
        Value::Array(specs.into_iter().map(|(name, title, desc, props, req, a)| {
            let mut schema = j!({"type": "object", "properties": props, "additionalProperties": false});
            if !req.is_empty() { schema["required"] = j!(req); }
            j!({"name": name, "title": title, "description": desc, "inputSchema": schema, "annotations": anns[a]})
        }).collect())
    }).clone()
}

fn preview(v: &Value) -> String {
    let s = v.to_string();
    if s.len() <= 60 {
        s
    } else {
        format!("{}…", &s[..s.floor_char_boundary(60)])
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CallArgs {
    file_path: Option<Value>,
    offset: Option<Value>,
    limit: Option<Value>,
    old_string: Option<Value>,
    new_string: Option<Value>,
    replace_all: Option<Value>,
    content: Option<Value>,
    page: Option<Value>,
}

fn req_str(v: Option<Value>, t: &str, k: &str) -> Result<String, String> {
    match v.filter(|v| !v.is_null()) {
        None => Err(format!("{t}: missing required argument \"{k}\"")),
        Some(Value::String(s)) => Ok(s),
        Some(o) => Err(format!(
            "{t}: argument \"{k}\" must be a string, got {}",
            preview(&o)
        )),
    }
}
fn check_path(s: String, t: &str, k: &str) -> Result<PathBuf, String> {
    ret_if!(s.trim().is_empty() => Err(format!("{t}: argument \"{k}\" is empty")));
    ret_if!(s.contains('\0') => Err(format!("{t}: argument \"{k}\" contains a NUL character")));
    Ok(PathBuf::from(s))
}
fn opt_path(v: Option<Value>, t: &str, k: &str) -> Result<Option<PathBuf>, String> {
    match v.filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(Value::String(s)) => check_path(s, t, k).map(Some),
        Some(o) => Err(format!(
            "{t}: argument \"{k}\" must be a string (a file path), got {}",
            preview(&o)
        )),
    }
}
fn opt_u32(
    v: Option<Value>,
    t: &str,
    k: &str,
    min: u32,
    what: &str,
) -> Result<Option<u32>, String> {
    let v = some_or!(v.filter(|v| !v.is_null()) => Ok(None));
    let n = match &v {
        Value::Number(n) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.fract() == 0.0 && f.abs() < 1e18)
                    .map(|f| f as i128)
            }),
        Value::String(s) => s.trim().parse::<i128>().ok(),
        _ => None,
    };
    if let Some(n) = n
        && (i128::from(min)..=i128::from(u32::MAX)).contains(&n)
    {
        return Ok(Some(n as u32));
    }
    let d = if min == 0 {
        format!("a non-negative integer ({what})")
    } else {
        format!("an integer of at least {min} ({what})")
    };
    Err(format!(
        "{t}: argument \"{k}\" must be {d}, got {}",
        preview(&v)
    ))
}

pub fn parse_tool_call(name: &str, args: &Value) -> Result<EditorRequest, String> {
    let acc: &[&str] = match name {
        "read_file" => &["file_path", "offset", "limit"],
        "edit" => &["file_path", "old_string", "new_string", "replace_all"],
        "write" => &["file_path", "content"],
        "outline" | "get_diagnostics" => &["file_path"],
        "render_page" => &["page"],
        "list_files" | "compile" | "get_selection" | "get_review_state" => &[],
        _ => {
            return Err(format!(
                "unknown tool \"{name}\"; the tools are {}",
                TOOL_NAMES.join(", ")
            ));
        }
    };
    let a = match args {
        Value::Null => CallArgs::default(),
        Value::Object(map) => {
            let mut extra: Vec<&str> = map
                .keys()
                .map(String::as_str)
                .filter(|k| !acc.contains(k))
                .collect();
            if !extra.is_empty() {
                extra.sort_unstable();
                let list = extra
                    .iter()
                    .map(|k| format!("\"{k}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                ret_if!(acc.is_empty() => Err(format!("{name} takes no arguments, got {list}")));
                let s = ["s", ""][(extra.len() == 1) as usize];
                return Err(format!(
                    "{name}: unexpected argument{s} {list}; {name} takes {}",
                    acc.join(", ")
                ));
            }
            CallArgs::deserialize(args).map_err(|e| format!("{name}: {e}"))?
        }
        o => {
            return Err(format!(
                "{name}: arguments must be a JSON object, got {}",
                preview(o)
            ));
        }
    };
    let rp = |v| check_path(req_str(v, name, "file_path")?, name, "file_path");
    Ok(match name {
        "read_file" => EditorRequest::ReadFile {
            path: rp(a.file_path)?,
            offset: opt_u32(a.offset, name, "offset", 0, "a 1-based line number")?,
            limit: opt_u32(a.limit, name, "limit", 1, "a number of lines")?,
        },
        "edit" => EditorRequest::Edit {
            path: rp(a.file_path)?,
            old_string: req_str(a.old_string, name, "old_string")?,
            new_string: req_str(a.new_string, name, "new_string")?,
            replace_all: match a.replace_all.filter(|v| !v.is_null()) {
                None => false,
                Some(Value::Bool(b)) => b,
                Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("true") => true,
                Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("false") => false,
                Some(o) => {
                    return Err(format!(
                        "{name}: argument \"replace_all\" must be true or false, got {}",
                        preview(&o)
                    ));
                }
            },
        },
        "write" => EditorRequest::Write {
            path: rp(a.file_path)?,
            content: req_str(a.content, name, "content")?,
        },
        "list_files" => EditorRequest::ListFiles,
        "outline" => EditorRequest::Outline {
            path: opt_path(a.file_path, name, "file_path")?,
        },
        "compile" => EditorRequest::Compile,
        "get_diagnostics" => EditorRequest::Diagnostics {
            path: opt_path(a.file_path, name, "file_path")?,
        },
        "get_selection" => EditorRequest::Selection,
        "render_page" => {
            let p = opt_u32(a.page, name, "page", 1, "a 1-based page number")?;
            let page = p.ok_or_else(|| format!("{name}: missing required argument \"page\""))?;
            EditorRequest::RenderPage { page }
        }
        "get_review_state" => EditorRequest::ReviewState,
        _ => unreachable!(),
    })
}

fn ok_resp(id: &Value, r: Value) -> Value {
    j!({"jsonrpc": "2.0", "id": id, "result": r})
}
fn err_resp(id: &Value, c: i64, m: impl Into<String>) -> Value {
    j!({"jsonrpc": "2.0", "id": id, "error": {"code": c, "message": m.into()}})
}

type CallFn<'a> = &'a mut dyn FnMut(&Value, Option<&Map<String, Value>>);

fn handle_msg(
    msg: &Value,
    mut call: Option<CallFn<'_>>,
    mut cancel: Option<&mut dyn FnMut(&Value)>,
) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        let w = ["not a JSON object", "batches are not supported"][msg.is_array() as usize];
        return Some(err_resp(
            &Value::Null,
            -32600,
            format!("Invalid Request: {w}"),
        ));
    };
    let id = obj.get("id");
    let vid = id.filter(|v| v.is_string() || v.is_i64() || v.is_u64());
    let inv = |w: &str| {
        err_resp(
            vid.unwrap_or(&Value::Null),
            -32600,
            format!("Invalid Request: {w}"),
        )
    };
    let m = some_or!(obj.get("method") => (!(obj.contains_key("result") || obj.contains_key("error"))).then(|| inv("no method")));
    ret_if!(obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") => Some(inv("jsonrpc must be \"2.0\"")));
    let method = some_or!(m.as_str() => Some(inv("method must be a string")));
    ret_if!(id.is_some() && vid.is_none() => Some(inv("id must be a string or an integer")));
    let params = match obj.get("params") {
        None => None,
        Some(Value::Object(p)) => Some(p),
        Some(_) => {
            return Some(err_resp(
                vid.unwrap_or(&Value::Null),
                -32602,
                "Invalid params: params must be an object",
            ));
        }
    };
    let Some(id) = vid else {
        if method == "notifications/cancelled"
            && let Some(r) = params.and_then(|p| p.get("requestId"))
            && let Some(f) = cancel.as_mut()
        {
            f(r);
        }
        return None;
    };
    Some(match method {
        "server/discover" | "ping" => ok_resp(id, j!({})),
        "initialize" => match params
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str)
        {
            Some(req) => {
                let ver = PROTOCOL_VERSIONS
                    .iter()
                    .copied()
                    .find(|&v| v == req)
                    .unwrap_or(LATEST_PROTOCOL_VERSION);
                let r = j!({"protocolVersion": ver, "capabilities": {"tools": {}}, "serverInfo": {"name": SERVER_NAME, "version": VERSION}});
                ok_resp(id, r)
            }
            None => err_resp(
                id,
                -32602,
                "Invalid params: initialize needs a protocolVersion string",
            ),
        },
        "tools/list" => ok_resp(id, j!({"tools": tool_definitions()})),
        "tools/call" => match call.as_mut() {
            Some(f) => {
                f(id, params);
                return None;
            }
            None => err_resp(
                id,
                -32603,
                "tools/call is handled by the editor's MCP server, not by handle_basic",
            ),
        },
        other => err_resp(id, -32601, format!("Method not found: {other}")),
    })
}

pub fn handle_basic(msg: &Value) -> Option<Value> {
    handle_msg(msg, None, None)
}

pub fn reply_to_json(r: &ToolReply) -> Value {
    let mut content = Vec::with_capacity(r.content.len());
    for c in &r.content {
        let v = match c {
            ToolContent::Text(t) => j!({"type": "text", "text": t}),
            ToolContent::Png(b) => {
                j!({"type": "image", "data": base64(b), "mimeType": "image/png"})
            }
        };
        content.push(v);
    }
    j!({"content": content, "isError": r.is_error})
}

pub fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let sym = |n: u32| char::from(A[(n & 63) as usize]);
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let (triples, rest) = bytes.as_chunks::<3>();
    for &[a, b, c] in triples {
        let n = u32::from(a) << 16 | u32::from(b) << 8 | u32::from(c);
        out.extend([sym(n >> 18), sym(n >> 12), sym(n >> 6), sym(n)]);
    }
    if let [a] = *rest {
        let n = u32::from(a) << 16;
        out.extend([sym(n >> 18), sym(n >> 12), '=', '=']);
    } else if let [a, b] = *rest {
        let n = u32::from(a) << 16 | u32::from(b) << 8;
        out.extend([sym(n >> 18), sym(n >> 12), sym(n >> 6), '=']);
    }
    out
}

fn err_reply(text: impl Into<String>) -> ToolReply {
    ToolReply {
        content: vec![ToolContent::Text(text.into())],
        is_error: true,
    }
}

static NEXT_CALL: AtomicU64 = AtomicU64::new(1);
pub(crate) fn next_call_id() -> u64 {
    NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Poll `rx` until `dl` expires or `abandoned()` becomes true. Returns `None` if abandoned.
pub(crate) fn wait_reply(
    rx: &mpsc::Receiver<ToolReply>,
    dl: Instant,
    abandoned: impl Fn() -> bool,
) -> Option<Result<ToolReply, &'static str>> {
    loop {
        ret_if!(abandoned() => None);
        let Some(rem) = dl.checked_duration_since(Instant::now()) else {
            return Some(rx.try_recv().map_err(|_| TIMEOUT_TEXT));
        };
        match rx.recv_timeout(rem.min(POLL_SLICE)) {
            Ok(r) => return (!abandoned()).then_some(Ok(r)),
            Err(RecvTimeoutError::Disconnected) => {
                return (!abandoned())
                    .then_some(Err("the editor dropped the request without answering"));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut d = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
        d |= usize::from(std::hint::black_box(x));
    }
    std::hint::black_box(d) == 0
}
fn token_matches(line: &[u8], token: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct H<'a> {
        lemma_token: &'a str,
    }
    serde_json::from_slice::<H<'_>>(line)
        .is_ok_and(|h| constant_time_eq(h.lemma_token.as_bytes(), token))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineRead {
    Line,
    TooLong,
    Eof,
}

pub(crate) fn read_line_capped(
    r: &mut impl BufRead,
    out: &mut Vec<u8>,
    max: usize,
) -> io::Result<LineRead> {
    out.clear();
    let mut long = false;
    loop {
        let buf = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(if long {
                LineRead::TooLong
            } else if out.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line
            });
        }
        let (chunk, used, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (&buf[..i], i + 1, true),
            None => (buf, buf.len(), false),
        };
        if !long {
            if out.len() + chunk.len() > max {
                long = true;
                out.clear();
            } else {
                out.extend_from_slice(chunk);
            }
        }
        r.consume(used);
        ret_if!(done => Ok(if long { LineRead::TooLong } else { LineRead::Line }));
    }
}

#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(windows)]
type FileId = String;
#[cfg(unix)]
fn file_id(path: &Path) -> Option<FileId> {
    fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}
#[cfg(windows)]
fn file_id(path: &Path) -> Option<FileId> {
    fs::read_to_string(path).ok()
}
fn ioe(k: io::ErrorKind, m: impl Into<String>) -> io::Error {
    io::Error::new(k, m.into())
}

fn prepare_socket_dir(socket: &Path) -> io::Result<()> {
    let dir = socket
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .ok_or_else(|| {
            ioe(
                io::ErrorKind::InvalidInput,
                format!("MCP socket {} needs directory", socket.display()),
            )
        })?;
    #[cfg(windows)]
    {
        fs::create_dir_all(dir)
    }
    #[cfg(unix)]
    match fs::metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        }
        Err(e) => Err(e),
        Ok(m) if !m.is_dir() => Err(ioe(
            io::ErrorKind::NotADirectory,
            format!("{} not dir", dir.display()),
        )),
        Ok(m) => {
            let owned = m.uid() == unsafe { libc::geteuid() };
            ret_if!(!owned => Err(ioe(io::ErrorKind::PermissionDenied, format!("{} owned by another user", dir.display()))));
            if m.mode() & 0o777 != 0o700 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
    }
}

fn bind_socket(socket: &Path) -> io::Result<Listener> {
    #[cfg(unix)]
    let (res, retry, is_sock) = (
        Listener::bind(socket),
        io::ErrorKind::AddrInUse,
        |p: &Path| fs::symlink_metadata(p).map(|m| m.file_type().is_socket()),
    );
    #[cfg(windows)]
    let (res, retry, is_sock) = (
        transport::bind_new(socket),
        io::ErrorKind::AlreadyExists,
        |p: &Path| Ok(transport::read_address(p).is_ok()),
    );
    match res {
        Err(e) if e.kind() == retry => {
            ret_if!(!is_sock(socket)? => Err(ioe(io::ErrorKind::AlreadyExists, format!("{} not a socket", socket.display()))));
            ret_if!(transport::connect(socket).is_ok() => Err(ioe(io::ErrorKind::AddrInUse, format!("already listening on {}", socket.display()))));
            fs::remove_file(socket)?;
            #[cfg(unix)]
            {
                Listener::bind(socket)
            }
            #[cfg(windows)]
            {
                transport::bind_new(socket)
            }
        }
        other => other,
    }
}

struct Shared {
    token: Box<[u8]>,
    tools: async_channel::Sender<ToolCall>,
    timeouts: Mutex<Timeouts>,
    stopping: AtomicBool,
    accept_done: (Mutex<bool>, Condvar),
    conns: Mutex<HashMap<u64, Stream>>,
    pending: Mutex<VecDeque<u64>>,
}
impl Shared {
    fn stopping(&self) -> bool {
        self.stopping.load(SeqCst)
    }
    fn close_all(&self) {
        for s in lock(&self.conns).values() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
    fn end_handshake(&self, id: u64) -> bool {
        let mut p = lock(&self.pending);
        p.iter()
            .position(|&x| x == id)
            .and_then(|i| p.remove(i))
            .is_some()
    }
    fn displace_oldest(&self) -> bool {
        let id = some_or!(lock(&self.pending).pop_front() => false);
        if let Some(s) = lock(&self.conns).get(&id) {
            let _ = s.shutdown(Shutdown::Both);
        }
        true
    }
}

pub struct McpServer {
    pub socket: PathBuf,
    shared: Arc<Shared>,
    listener: Mutex<Option<Arc<Listener>>>,
    accept: Mutex<Option<JoinHandle<()>>>,
    socket_id: Option<FileId>,
}
impl std::fmt::Debug for McpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("socket", &self.socket)
            .field("stopping", &self.shared.stopping())
            .finish_non_exhaustive()
    }
}
impl McpServer {
    pub fn start(
        socket: &Path,
        token: String,
        tools: async_channel::Sender<ToolCall>,
    ) -> io::Result<Self> {
        Self::start_with(socket, token, tools, Timeouts::default())
    }
    pub fn start_with(
        socket: &Path,
        token: String,
        tools: async_channel::Sender<ToolCall>,
        timeouts: Timeouts,
    ) -> io::Result<Self> {
        ret_if!(token.is_empty() => Err(ioe(io::ErrorKind::InvalidInput, "MCP token must not be empty")));
        prepare_socket_dir(socket)?;
        let listener = Arc::new(bind_socket(socket)?);
        let socket_id = file_id(socket);
        let unbind = |e: io::Error| {
            if file_id(socket) == socket_id {
                let _ = fs::remove_file(socket);
            }
            e
        };
        #[cfg(unix)]
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600)).map_err(unbind)?;
        let shared = Arc::new(Shared {
            token: token.into_bytes().into_boxed_slice(),
            tools,
            timeouts: Mutex::new(timeouts),
            stopping: false.into(),
            accept_done: (Mutex::new(false), Condvar::new()),
            conns: Mutex::default(),
            pending: Mutex::default(),
        });
        let (s, l) = (Arc::clone(&shared), Arc::clone(&listener));
        let accept = thread::Builder::new()
            .name("mcp-accept".into())
            .spawn(move || accept_loop(&s, &l))
            .map_err(unbind)?;
        Ok(Self {
            socket: socket.to_path_buf(),
            shared,
            listener: Mutex::new(Some(listener)),
            accept: Mutex::new(Some(accept)),
            socket_id,
        })
    }
    pub fn timeouts(&self) -> Timeouts {
        *lock(&self.shared.timeouts)
    }
    pub fn set_timeouts(&self, timeouts: Timeouts) {
        *lock(&self.shared.timeouts) = timeouts;
    }
    pub fn is_stopped(&self) -> bool {
        self.shared.stopping()
    }
    pub fn stop(&self) {
        self.shared.stopping.store(true, SeqCst);
        if self.shared.tools.capacity().is_some() || self.shared.tools.sender_count() == 1 {
            self.shared.tools.close();
        }
        let listener = lock(&self.listener).clone();
        #[cfg(unix)]
        if let Some(l) = &listener {
            unsafe { libc::shutdown(l.as_raw_fd(), libc::SHUT_RDWR) };
        }
        #[cfg(windows)]
        self.remove_socket();
        self.shared.close_all();
        if let Some(accept) = lock(&self.accept).take() {
            #[cfg(windows)]
            if let Some(addr) = listener.as_ref().and_then(|l| l.local_addr().ok()) {
                let _ = Stream::connect_timeout(&addr, Duration::from_secs(1));
            }
            let (m, cv) = &self.shared.accept_done;
            let done = *cv
                .wait_timeout_while(lock(m), Duration::from_millis(500), |d| !*d)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if !done && file_id(&self.socket) == self.socket_id {
                let _ = transport::connect(&self.socket);
            }
            let _ = accept.join();
        }
        self.remove_socket();
        lock(&self.listener).take();
    }
    fn remove_socket(&self) {
        if self.socket_id.is_some() && file_id(&self.socket) == self.socket_id {
            let _ = fs::remove_file(&self.socket);
        }
    }
}
impl Drop for McpServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(shared: &Arc<Shared>, listener: &Listener) {
    let (mut next_id, mut threads, mut errs) = (0u64, vec![], 0u32);
    loop {
        let stream = match listener.accept() {
            Ok((s, _)) => {
                errs = 0;
                s
            }
            Err(_) if shared.stopping() => break,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => break,
            Err(_) => {
                errs += 1;
                if errs > 100 {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        if shared.stopping() {
            break;
        }
        threads.retain(|t: &JoinHandle<()>| !t.is_finished());
        if threads.len() >= MAX_CONNECTIONS
            && (threads.len() >= 2 * MAX_CONNECTIONS || !shared.displace_oldest())
        {
            continue;
        }
        let Ok(handle) = stream.try_clone() else {
            continue;
        };
        let id = next_id;
        next_id += 1;
        lock(&shared.conns).insert(id, handle);
        lock(&shared.pending).push_back(id);
        if shared.stopping() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let cs = Arc::clone(shared);
        let sp = thread::Builder::new()
            .name(format!("mcp-conn-{id}"))
            .spawn(move || {
                let _ = catch_unwind(AssertUnwindSafe(|| serve_connection(&cs, stream, id)));
                cs.end_handshake(id);
                lock(&cs.conns).remove(&id);
            });
        match sp {
            Ok(t) => threads.push(t),
            Err(_) => {
                shared.end_handshake(id);
                if let Some(s) = lock(&shared.conns).remove(&id) {
                    let _ = s.shutdown(Shutdown::Both);
                }
            }
        }
    }
    *lock(&shared.accept_done.0) = true;
    shared.accept_done.1.notify_all();
    if shared.stopping() {
        shared.close_all();
    }
    for t in threads {
        let _ = t.join();
    }
}

struct Conn(
    Mutex<Stream>,
    AtomicBool,
    Mutex<HashMap<String, Arc<AtomicBool>>>,
);
impl Conn {
    fn send(&self, msg: &impl serde::Serialize) {
        ret_if!(self.1.load(SeqCst));
        let Ok(mut line) = serde_json::to_vec(msg) else {
            return;
        };
        line.push(b'\n');
        let mut out = lock(&self.0);
        if out.write_all(&line).and_then(|()| out.flush()).is_err() {
            self.1.store(true, SeqCst);
            let _ = out.shutdown(Shutdown::Both);
        }
    }
    fn tool_err(&self, id: &Value, msg: impl Into<String>) {
        self.send(&ok_resp(id, reply_to_json(&err_reply(msg))));
    }
}

struct ConnReader(Stream, Option<Instant>, u64, Arc<Shared>);
impl ConnReader {
    fn wait_left(&self) -> io::Result<Option<Duration>> {
        let dl = some_or!(self.1 => Ok(None));
        ret_if!(!lock(&self.3.pending).contains(&self.2) => Err(ioe(io::ErrorKind::ConnectionAborted, "displaced")));
        let left = dl.saturating_duration_since(Instant::now());
        ret_if!(left.is_zero() => Err(ioe(io::ErrorKind::TimedOut, "handshake timeout")));
        Ok(Some(left))
    }
}
impl io::Read for ConnReader {
    #[cfg(unix)]
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(l) = self.wait_left()? {
            self.0.set_read_timeout(Some(l))?;
        }
        self.0.read(buf)
    }
    #[cfg(windows)]
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let t = self.wait_left()?.map_or(POLL_SLICE, |l| l.min(POLL_SLICE));
            self.0.set_read_timeout(Some(t))?;
            match self.0.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    ret_if!(self.3.stopping() => Ok(0));
                }
                other => return other,
            }
        }
    }
}

fn serve_connection(shared: &Arc<Shared>, stream: Stream, id: u64) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let dl = Instant::now() + lock(&shared.timeouts).handshake;
    let cr = ConnReader(read_half, Some(dl), id, Arc::clone(shared));
    let (mut reader, mut line) = (BufReader::with_capacity(64 << 10, cr), vec![]);
    let first = read_line_capped(&mut reader, &mut line, 4096);
    reader.get_mut().1 = None;
    ret_if!(
        !shared.end_handshake(id)
            || !matches!(first, Ok(LineRead::Line))
            || !token_matches(&line, &shared.token)
    );
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let conn = Arc::new(Conn(Mutex::new(stream), false.into(), Mutex::default()));
    let mut calls = vec![];
    loop {
        if line.capacity() > (1 << 20) {
            line = vec![];
        }
        match read_line_capped(&mut reader, &mut line, MAX_MESSAGE_BYTES) {
            Ok(LineRead::Line) => {
                let r = catch_unwind(AssertUnwindSafe(|| {
                    dispatch(shared, &conn, &mut calls, &line)
                }));
                if r.is_err() {
                    conn.send(&err_resp(
                        &Value::Null,
                        -32603,
                        "internal error in the editor's MCP server",
                    ));
                }
            }
            Ok(LineRead::TooLong) => {
                let m = format!("Invalid Request: message longer than {MAX_MESSAGE_BYTES} bytes");
                conn.send(&err_resp(&Value::Null, -32600, m));
            }
            Ok(LineRead::Eof) | Err(_) => break,
        }
        if shared.stopping() || conn.1.load(SeqCst) {
            break;
        }
    }
    for c in calls {
        let _ = c.join();
    }
}

fn replace_lone_surrogates(line: &[u8]) -> Option<Vec<u8>> {
    let unit = |at: usize| -> Option<u16> {
        let d = line.get(at..at + 6)?.strip_prefix(br"\u")?;
        d.iter()
            .all(u8::is_ascii_hexdigit)
            .then(|| u16::from_str_radix(std::str::from_utf8(d).ok()?, 16).ok())
            .flatten()
    };
    let (mut out, mut copied, mut i) = (None::<Vec<u8>>, 0, 0);
    while i < line.len() {
        if line[i] != b'\\' {
            i += 1;
            continue;
        }
        let Some(code) = unit(i) else {
            i += 2;
            continue;
        };
        let lone = matches!(code, 0xD800..=0xDBFF if !matches!(unit(i + 6), Some(0xDC00..=0xDFFF)))
            || (0xDC00..=0xDFFF).contains(&code);
        if lone {
            let buf = out.get_or_insert_with(|| Vec::with_capacity(line.len()));
            buf.extend_from_slice(&line[copied..i]);
            buf.extend_from_slice(br"\ufffd");
            (copied, i) = (i + 6, i + 6);
        } else {
            i += [6, 12][(0xD800..=0xDBFF).contains(&code) as usize];
        }
    }
    let mut out = out?;
    out.extend_from_slice(&line[copied..]);
    Some(out)
}

fn dispatch(shared: &Arc<Shared>, conn: &Arc<Conn>, calls: &mut Vec<JoinHandle<()>>, line: &[u8]) {
    ret_if!(line.iter().all(u8::is_ascii_whitespace));
    let (msg, repaired): (Value, bool) = match serde_json::from_slice(line) {
        Ok(m) => (m, false),
        Err(e) => match replace_lone_surrogates(line).and_then(|l| serde_json::from_slice(&l).ok())
        {
            Some(m) => (m, true),
            None => {
                conn.send(&err_resp(&Value::Null, -32700, format!("Parse error: {e}")));
                return;
            }
        },
    };
    let mut on_call = |id: &Value, params: Option<&Map<String, Value>>| {
        if repaired {
            let t = params
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tools/call");
            conn.tool_err(id, format!("{t}: the arguments contain an unpaired UTF-16 surrogate escape (half of a character such as an emoji), which is not valid Unicode text; send them again with whole characters"));
        } else {
            start_tool_call(shared, conn, calls, id, params);
        }
    };
    let mut on_cancel = |req: &Value| {
        if let Some(f) = lock(&conn.2).get(&req.to_string()) {
            f.store(true, SeqCst);
        }
    };
    if let Some(reply) = handle_msg(&msg, Some(&mut on_call), Some(&mut on_cancel)) {
        conn.send(&reply);
    }
}

fn start_tool_call(
    shared: &Arc<Shared>,
    conn: &Arc<Conn>,
    calls: &mut Vec<JoinHandle<()>>,
    id: &Value,
    params: Option<&Map<String, Value>>,
) {
    let name = some_or!(params.and_then(|p| p.get("name")).and_then(Value::as_str) => {
        conn.send(&err_resp(id, -32602, "Invalid params: tools/call needs a tool name string"));
    });
    ret_if!(!TOOL_NAMES.contains(&name) => conn.send(&err_resp(id, -32602, format!("Unknown tool: {name}"))));
    let args = params
        .and_then(|p| p.get("arguments"))
        .unwrap_or(&Value::Null);
    let req = match parse_tool_call(name, args) {
        Ok(r) => r,
        Err(msg) => {
            conn.tool_err(id, msg);
            return;
        }
    };
    calls.retain(|c| !c.is_finished());
    ret_if!(lock(&conn.2).len() >= MAX_IN_FLIGHT => conn.tool_err(id, "too many tool calls at once; wait for the running ones to finish"));
    let dl = Instant::now() + lock(&shared.timeouts).for_request(&req);
    let (call, (reply, reply_rx)) = (next_call_id(), mpsc::sync_channel(1));
    ret_if!(shared.stopping());
    if shared
        .tools
        .send_blocking(ToolCall { call, req, reply })
        .is_err()
    {
        if !shared.stopping() {
            conn.tool_err(
                id,
                "the editor is not accepting tool calls (the agent is stopping)",
            );
        }
        return;
    }
    let (key, flag) = (id.to_string(), Arc::new(AtomicBool::new(false)));
    lock(&conn.2).insert(key.clone(), Arc::clone(&flag));
    let (s, c, id_owned, f2) = (
        Arc::clone(shared),
        Arc::clone(conn),
        id.clone(),
        Arc::clone(&flag),
    );
    let sp = thread::Builder::new()
        .name(format!("mcp-call-{call}"))
        .spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                wait_reply(&reply_rx, dl, || f2.load(SeqCst) || s.stopping())
            }));
            let mut inflight = lock(&c.2);
            if inflight.get(&key).is_some_and(|f| Arc::ptr_eq(f, &f2)) {
                inflight.remove(&key);
            }
            drop(inflight);
            match outcome {
                Ok(Some(Ok(r))) => c.send(&ok_resp(&id_owned, reply_to_json(&r))),
                Ok(Some(Err(m))) => c.tool_err(&id_owned, m),
                Ok(None) => {}
                Err(_) => c.tool_err(&id_owned, "internal error in the editor's MCP server"),
            }
        });
    match sp {
        Ok(h) => calls.push(h),
        Err(e) => {
            lock(&conn.2).remove(&id.to_string());
            conn.tool_err(
                id,
                format!("the editor's MCP server is out of threads: {e}"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};

    fn lines(input: &[u8], max: usize, cap: usize) -> Vec<(LineRead, Vec<u8>)> {
        let (mut r, mut out, mut got) = (
            BufReader::with_capacity(cap, Cursor::new(input.to_vec())),
            vec![],
            vec![],
        );
        while let Ok(k) = read_line_capped(&mut r, &mut out, max) {
            if k == LineRead::Eof {
                break;
            }
            got.push((k, out.clone()));
        }
        got
    }

    #[test]
    fn lines_tokens_surrogates_and_classify() {
        let lr = |b: &[u8]| (LineRead::Line, b.to_vec());
        let tl = (LineRead::TooLong, vec![]);
        assert_eq!(
            lines(b"ab\ncdefgh\n\nlast", 100, 2),
            [lr(b"ab"), lr(b"cdefgh"), lr(b""), lr(b"last")]
        );
        assert_eq!(
            lines(b"12345\n123456\nok\n1234567", 6, 3),
            [lr(b"12345"), lr(b"123456"), lr(b"ok"), tl.clone()]
        );
        assert_eq!(lines(b"1234567\nok\n", 6, 64), [tl, lr(b"ok")]);
        assert!(constant_time_eq(b"", b"") && constant_time_eq(b"abc", b"abc"));
        for (a, b) in [
            (&b"abc"[..], &b"abd"[..]),
            (b"abc", b"ab"),
            (b"ab", b"abc"),
            (b"", b"a"),
            (b"ab\0", b"ab"),
        ] {
            assert!(!constant_time_eq(a, b));
        }
        let tok = b"0123456789abcdef0123456789abcdef";
        for ok in [
            br#"{"lemma_token":"0123456789abcdef0123456789abcdef"}"#.as_slice(),
            br#" { "lemma_token" : "0123456789abcdef0123456789abcdef" } "#,
        ] {
            assert!(token_matches(ok, tok));
        }
        for bad in [
            &br#"{"lemma_token":"0123456789abcdef0123456789abcdeF"}"#[..],
            br#"{"lemma_token":""}"#,
            br#"{"lemma_token":12}"#,
            br#"{"token":"x"}"#,
            b"",
            br#"["x"]"#,
        ] {
            assert!(!token_matches(bad, tok));
        }
        let fix =
            |s: &str| replace_lone_surrogates(s.as_bytes()).map(|v| String::from_utf8(v).unwrap());
        for (src, want) in [
            (r#"{"a":"x \ud83d y"}"#, r#"{"a":"x \ufffd y"}"#),
            (r#""\uDE00""#, r#""\ufffd""#),
            (r#""\ud83d\ud83d\ude00""#, r#""\ufffd\ud83d\ude00""#),
        ] {
            assert_eq!(fix(src).as_deref(), Some(want));
        }
        for ok in [
            r#"{"a":"plain"}"#,
            r#""\ud83d\ude00 \u00e9 \n \" \\""#,
            r#""\\ud83d""#,
            r#""\u12""#,
            "\\",
        ] {
            assert_eq!(fix(ok), None);
        }
        let parsed: Value =
            serde_json::from_str(&fix(r#"{"id":7,"s":"\udc00\ud800"}"#).unwrap()).unwrap();
        assert_eq!(parsed, j!({"id": 7, "s": "\u{fffd}\u{fffd}"}));
        let (a, b) = (next_call_id(), next_call_id());
        assert!(a > 0 && b > a);
        assert!(handle_basic(&j!({"jsonrpc":"2.0","id":"x","method":"ping"})).is_some());
        assert!(handle_basic(&j!({"jsonrpc":"2.0","method":"n","params":{}})).is_none());
        assert!(handle_basic(&j!({"jsonrpc":"2.0","id":3,"result":{}})).is_none());
        for bad in [
            j!({"jsonrpc":"2.0","id":1.5,"method":"m"}),
            j!({"jsonrpc":"1.0","id":1,"method":"m"}),
            j!({"jsonrpc":"2.0","id":1,"method":"m","params":[1]}),
        ] {
            assert!(handle_basic(&bad).unwrap().get("error").is_some());
        }
    }

    #[test]
    fn connection_handshake_timeout_success_and_displacement() {
        let mk = |hs| {
            let (tx, rx) = async_channel::unbounded();
            let to = Timeouts {
                handshake: hs,
                ..Timeouts::default()
            };
            let sh = Arc::new(Shared {
                token: b"secret-token".to_vec().into_boxed_slice(),
                tools: tx,
                timeouts: Mutex::new(to),
                stopping: false.into(),
                accept_done: (Mutex::new(false), Condvar::new()),
                conns: Mutex::default(),
                pending: Mutex::new(VecDeque::from([0])),
            });
            (sh, rx)
        };
        let ((sh, _rx), (srv, mut cli), t0) = (
            mk(Duration::from_millis(150)),
            transport::pair().unwrap(),
            Instant::now(),
        );
        let t = thread::spawn(move || serve_connection(&sh, srv, 0));
        cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        cli.write_all(b"{\"lemma_token\":\"secret").unwrap();
        assert_eq!(cli.read(&mut [0u8; 8]).unwrap_or(0), 0);
        t.join().unwrap();
        assert!(
            t0.elapsed() >= Duration::from_millis(150) && t0.elapsed() < Duration::from_secs(5)
        );

        let ((sh, _rx), (srv, cli)) = (mk(Duration::from_secs(5)), transport::pair().unwrap());
        let t = thread::spawn(move || serve_connection(&sh, srv, 0));
        let mut w = cli.try_clone().unwrap();
        let req = b"{\"lemma_token\":\"secret-token\"}\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
        w.write_all(req).unwrap();
        let mut line = String::new();
        BufReader::new(cli).read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            j!({"jsonrpc": "2.0", "id": 1, "result": {}})
        );
        w.shutdown(Shutdown::Write).unwrap();
        t.join().unwrap();

        let ((sh, _rx), (srv, mut cli)) = (mk(Duration::from_secs(5)), transport::pair().unwrap());
        assert!(sh.displace_oldest() && !sh.displace_oldest());
        let t = thread::spawn(move || serve_connection(&sh, srv, 0));
        cli.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let _ = cli.write_all(req);
        assert_eq!(cli.read(&mut [0u8; 8]).unwrap_or(0), 0);
        t.join().unwrap();
    }
}
