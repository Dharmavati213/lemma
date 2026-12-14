//! Main-thread MCP tool handlers (`EditorRequest` -> `ToolReply`) and render worker thread.

use super::bridge::{self, ToolRecord};
use crate::build_ui::{BuildController, Reason};
use crate::diagnostics_panel::Problem;
use crate::fsutil::clean_path;
use crate::ui::SignalGroup;
use crate::window::WindowState;
use crate::workspace::{self, normalize};
use crate::{agent_edits, review_ui, saver};
use gtk::prelude::*;
use lemma_agent::{EditorRequest, PromptBlock, ToolCall, ToolContent, ToolReply};
use lemma_build::{BuildOutcome, BuildStatus};
use lemma_core::{PathError, Severity, agent_path, agent_text};
use lemma_review::{DiffLimit, review_diff};
use lemma_syntax::{FileIndex, IncludeKind, ProjectIndex, index_file, parse_magic};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write as _,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Condvar, Mutex, mpsc},
    time::{Duration, Instant, SystemTime},
};

macro_rules! def_types { ($($it:item)*) => { $($it)* }; }
macro_rules! one_liners { ($($it:item)*) => { $($it)* }; }

pub const LIST_FILES_MAX: usize = 500;
pub const SELECTION_MAX_CHARS: usize = 20_000;
pub const COMPILE_MAX_ERRORS: usize = 20;
pub const DIAGNOSTICS_MAX: usize = 200;
pub const RENDER_SCALE: f64 = 1.5;
pub const RENDER_MAX_HEIGHT: i32 = 1600;
pub const RENDER_MAX_WIDTH: i32 = 2400;
pub const REVIEW_STATE_FILE_CHANGES: usize = 50;
pub const REVIEW_STATE_FILE_BYTES: usize = 12 << 10;
pub const REVIEW_STATE_BYTES: usize = 48 << 10;
pub const REVIEW_STATE_LISTED_FILES: usize = 100;

const GRAPH_MAX_FILES: usize = 300;
const WALK_MAX_FILES: usize = 5_000;
const WALK_MAX_DIRS: usize = 1_000;
const CURSOR_CONTEXT_LINES: u32 = 5;
const FEEDBACK_OPEN: &str = "<review_feedback>\n";
const FEEDBACK_CLOSE: &str = "</review_feedback>";
const RENDER_IDLE: Duration = Duration::from_secs(30);
const RENDER_CACHE_BYTES: usize = 2 << 20;

def_types! {
    struct WakeTimer(Rc<RefCell<Option<glib::SourceId>>>);
    struct Graph(PathBuf, Vec<(PathBuf, Option<Arc<FileIndex>>)>, Vec<PathBuf>);
    type SelInfo = ((u32, u32), (u32, u32), String, usize);
    type EdCtx = (PathBuf, String, u32, u32, u32, Option<SelInfo>);
    struct Rendered(Vec<u8>, i32, i32, i32, PathBuf, Option<(u64, SystemTime)>);
    struct RenderJob(PathBuf, u32, PathBuf, async_channel::Sender<Result<Rendered, String>>);
    struct Worker(mpsc::Sender<RenderJob>, Option<std::thread::JoinHandle<()>>, Arc<(Mutex<bool>, Condvar)>);
    struct OpenPdf((PathBuf, u64, Option<SystemTime>), poppler::Document, VecDeque<(u32, Vec<u8>, i32, i32)>);
}

static RENDER_WORKER: Mutex<Option<Worker>> = Mutex::new(None);

impl WakeTimer {
    one_liners! {
        fn new(delay: Duration, tx: async_channel::Sender<()>) -> Self { let slot: Rc<RefCell<Option<glib::SourceId>>> = Rc::default(); let s = slot.clone(); slot.replace(Some(glib::timeout_add_local_once(delay, move || { s.take(); _ = tx.try_send(()); }))); Self(slot) }
    }
}
impl Drop for WakeTimer {
    one_liners! {
        fn drop(&mut self) { if let Some(id) = self.0.take() { id.remove(); } }
    }
}

one_liners! {
    pub fn tool_name(req: &EditorRequest) -> &'static str { use EditorRequest as R; match req { R::ReadFile { .. } => "read_file", R::Edit { .. } => "edit", R::Write { .. } => "write", R::ListFiles => "list_files", R::Outline { .. } => "outline", R::Compile => "compile", R::Diagnostics { .. } => "get_diagnostics", R::Selection => "get_selection", R::RenderPage { .. } => "render_page", R::ReviewState => "get_review_state", R::ReadText { .. } => "fs/read_text_file", R::WriteText { .. } => "fs/write_text_file" } }
    pub fn error_reply(msg: &str) -> ToolReply { ToolReply { content: vec![ToolContent::Text(msg.to_owned())], is_error: true } }
    pub fn reply_text(reply: &ToolReply) -> String { reply_text_prefix(reply, usize::MAX).0 }
    pub(crate) fn take_feedback(state: &WindowState) -> Option<String> { let mut lines = state.agent_controller().map(|c| c.bridge().take_undelivered_feedback()).unwrap_or_default(); if let Some(b) = review_ui::drain_feedback(&state.workspace) { lines.push_str(strip_fb(&b)); } (!lines.is_empty()).then(|| format!("{FEEDBACK_OPEN}{lines}{FEEDBACK_CLOSE}")) }
    pub(crate) fn requeue_feedback(state: &WindowState, fb: String) { if let Some(c) = state.agent_controller() { c.bridge().keep_undelivered_feedback(strip_fb(&fb)); } }
    fn strip_fb(b: &str) -> &str { b.strip_prefix(FEEDBACK_OPEN).and_then(|s| s.strip_suffix(FEEDBACK_CLOSE)).unwrap_or(b) }
    fn add_text(reply: &mut ToolReply, more: &str) { for c in &mut reply.content { if let ToolContent::Text(t) = c { t.push_str(more); return; } } reply.content.push(ToolContent::Text(more.trim_start().to_owned())); }
    fn txt(s: String) -> Vec<ToolContent> { vec![ToolContent::Text(s)] }
    fn rel(state: &WindowState, p: &Path) -> String { state.workspace.root().agent_name(p) }
    fn plural(n: usize, one: &str, many: &str) -> String { if n == 1 { format!("1 {one}") } else { format!("{n} {many}") } }
    fn resolve_path(state: &WindowState, p: &Path) -> Result<PathBuf, String> { state.workspace.root().resolve(p).map_err(|e| match e { PathError::OutsideProject(_) => "path outside project root".into(), PathError::Io(m) => m }) }
    pub(crate) fn runtime_dir(state: &WindowState) -> PathBuf { state.paths.as_ref().map_or_else(|| glib::user_runtime_dir().join("lemma"), |p| p.runtime_dir.clone()) }
    pub(crate) fn create_private_dir(dir: &Path) -> Result<(), String> { crate::fsutil::private_dir_builder().create(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?; #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let m = std::fs::metadata(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?.permissions().mode(); if m & 0o777 != 0o700 { std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("cannot make {} private: {e}", dir.display()))?; } } Ok(()) }
    pub(crate) fn output_dirs(state: &WindowState) -> Vec<PathBuf> { let root = state.workspace.root().path().to_path_buf(); let dir = clean_path(&root.join(&state.config.build.outdir)); if dir == root || !dir.starts_with(&root) { Vec::new() } else { vec![dir] } }
    fn prob_loc(state: &WindowState, p: &Problem) -> String { let r = rel(state, &p.path); p.line.map_or(r.clone(), |l| format!("{r}:{l}")) }
    fn selection(state: &WindowState) -> Result<String, String> { let (_, r, line, col, _, sel) = editor_ctx(state).ok_or("No file is open in the editor")?; let mut out = format!("File: {r}\nCursor: line {line}, column {col}\n"); match &sel { Some(s) => push_sel(s, &mut out), None => out.push_str("No text is selected.\n") } Ok(out) }
    pub fn shutdown_render_worker(timeout: Duration) { let Some(Worker(tx, handle, done)) = RENDER_WORKER.lock().unwrap_or_else(|e| e.into_inner()).take() else { return }; drop(tx); let Some(h) = handle else { return }; let (l, cv) = &*done; let fin = *cv.wait_timeout_while(l.lock().unwrap_or_else(|e| e.into_inner()), timeout, |f| !*f).unwrap_or_else(|e| e.into_inner()).0; if fin || h.is_finished() { let _ = h.join(); } }
    pub(crate) fn remove_render_copies(copies: &[(PathBuf, (u64, SystemTime))]) { for (p, (sz, mtime)) in copies { if std::fs::metadata(p).is_ok_and(|m| m.len() == *sz && m.modified().ok() == Some(*mtime)) { let _ = std::fs::remove_file(p); } } }
    fn push_sel((s, e, text, chars): &SelInfo, out: &mut String) {
        _ = writeln!(out, "Selected text ({}, from line {}, column {} to line {}, column {}):", plural(*chars, "character", "characters"), s.0, s.1, e.0, e.1);
        out.push_str(text);
        if !text.ends_with('\n') { out.push('\n'); }
        if *chars > SELECTION_MAX_CHARS { _ = writeln!(out, "[the selection is cut after {SELECTION_MAX_CHARS} characters; call read_file for the rest]"); }
    }
    fn editor_ctx(state: &WindowState) -> Option<EdCtx> { let ed = state.active_editor()?; let (doc, buf) = (ed.document(), ed.buffer()); let pos = |it: &gtk::TextIter| -> (u32, u32) { let (line, col) = doc.line_index().position(doc.byte_offset(it)); let ch = doc.line_text(line).and_then(|t| t.get(..col as usize).map(|s| s.chars().count())).unwrap_or(col as usize); (line + 1, u32::try_from(ch).unwrap_or(u32::MAX).saturating_add(1)) }; let (line, col) = pos(&buf.iter_at_mark(&buf.get_insert())); let sel = buf.selection_bounds().map(|(s, e)| { let t = buf.text(&s, &e, true); let n = t.chars().count(); let cut = t.char_indices().nth(SELECTION_MAX_CHARS).map_or_else(|| t.to_string(), |(i, _)| t[..i].to_owned()); (pos(&s), pos(&e), cut, n) }); let mut lc = doc.line_index().line_count(); if lc > 1 && doc.line_text(lc - 1).is_some_and(|t| t.is_empty()) { lc -= 1; } Some((doc.path().into(), rel(state, doc.path()), line, col, lc, sel)) }
    pub(crate) fn editor_resource(state: &WindowState) -> Option<PromptBlock> { let (path, r, line, col, lc, sel) = editor_ctx(state)?; let mut out = format!("The user's editor shows {r} ({}); the cursor is on line {line}, column {col}.\n", plural(lc as usize, "line", "lines")); if !path.starts_with(state.workspace.root().path()) { _ = writeln!(out, "Note: this file lies outside the current project root ({}), so file tools cannot edit it until the user switches the project folder to it (Switch Project to Active File) or opens it in its own project window.", agent_path(state.workspace.root().path())); } match &sel { Some(s) => push_sel(s, &mut out), None => { out.push_str("No text is selected. The lines around the cursor:\n"); if let Some(doc) = state.workspace.get(&path) { let (lo, hi) = ((line - 1).saturating_sub(CURSOR_CONTEXT_LINES), (line - 1 + CURSOR_CONTEXT_LINES).min(lc.saturating_sub(1))); for n in lo..=hi { if let Some(t) = doc.line_text(n) { _ = writeln!(out, "{:>6}\t{}", n + 1, t.trim_end_matches('\r')); } } } } } Some(PromptBlock::Resource { uri: glib::filename_to_uri(&path, None).ok()?.to_string(), mime: "text/plain".into(), text: out }) }
    pub fn reply_text_prefix(reply: &ToolReply, limit: usize) -> (String, usize) {
        const MARK: &str = "…";
        let ((mut out, mut bytes, mut trunc, mut first), room) = ((String::new(), 0usize, false, true), limit.saturating_sub(MARK.len()));
        let mut push = |p: &str| {
            bytes += p.len();
            if trunc { return; }
            if bytes <= limit { out.push_str(p); } else { let cut = out.len().min(room); out.truncate(out.floor_char_boundary(cut)); let left = room.saturating_sub(out.len()).min(p.len()); out.push_str(&p[..p.floor_char_boundary(left)]); out.push_str(MARK); trunc = true; }
        };
        for c in &reply.content { if let ToolContent::Text(t) = c { if !first { push("\n\n"); } first = false; push(t); } }
        (out, bytes)
    }
    async fn live_text(state: &WindowState, path: &Path) -> Result<String, String> { if let Some(doc) = state.workspace.get(path) { return Ok(doc.text()); } let name = rel(state, path); let (bytes, _) = workspace::load_file(path).await.map_err(|e| if e.matches(gio::IOErrorEnum::NotFound) { format!("file does not exist: {name}") } else if e.matches(gio::IOErrorEnum::IsDirectory) { format!("{name} is a directory, not a file") } else if e.matches(gio::IOErrorEnum::NotRegularFile) { format!("{name} is not a regular file (a named pipe, a socket or a device)") } else { format!("cannot read {name}: {}", agent_text(e.message(), path)) })?; saver::decode(&bytes, None).map(|d| d.text).map_err(|e| format!("cannot read {name}: {e}")) }
    async fn wait_for_builds(state: &WindowState, build: &BuildController, deadline: Instant) -> bool { if !build.is_busy() { return true; } let (tx, rx) = async_channel::bounded::<()>(1); if let Some(c) = state.agent_controller() { c.bridge().watch_build_finished(state, tx.clone()); } let mut sigs = SignalGroup::new(); let tx_l = tx.clone(); sigs.push(&state.status.build, state.status.build.connect_label_notify(move |_| _ = tx_l.try_send(()))); let _dl = WakeTimer::new(deadline.saturating_duration_since(Instant::now()), tx.clone()); while build.is_busy() { if Instant::now() >= deadline { return false; } let _prep = (!build.is_running()).then(|| WakeTimer::new(Duration::from_millis(20), tx.clone())); _ = rx.recv().await; } true }
    async fn project_graph(state: &WindowState) -> Option<Graph> { let hint = state.build.get().and_then(BuildController::root).or_else(|| state.active_editor().map(|e| e.document().path().into())); let project = state.workspace.root().path().to_path_buf(); let live: HashMap<PathBuf, String> = state.workspace.documents().into_iter().filter(|d| d.path().starts_with(&project)).map(|d| (d.path().into(), d.text())).collect(); gio::spawn_blocking(move || build_graph(hint, &live, &project)).await.ok().flatten() }
    async fn outline(state: &Rc<WindowState>, path: Option<&Path>) -> Result<String, String> {
        if let Some(p) = path {
            let p = resolve_path(state, p)?; let text = live_text(state, &p).await?;
            let idx = gio::spawn_blocking(move || index_file(&text)).await.map_err(|_| "indexing the file failed")?;
            let mut out = String::from("Outline (1-based line numbers):\n"); format_outline(&rel(state, &p), &idx, &mut out); return Ok(out);
        }
        let Graph(groot, files, _) = project_graph(state).await.ok_or("No document is open and no main document was found; pass file_path to outline one file")?;
        let (mut out, root) = (format!("Outline of the document {} and the files it includes (1-based line numbers):\n", rel(state, &groot)), state.workspace.root().path().to_path_buf());
        for (p, idx) in &files { match idx { _ if !clean_path(p).starts_with(&root) => _ = writeln!(out, "{} (outside the project root; not shown)", agent_path(p)), Some(i) => format_outline(&rel(state, p), i, &mut out), None => _ = writeln!(out, "{} (could not be read)", rel(state, p)) } }
        Ok(out)
    }
    async fn compile(state: &Rc<WindowState>) -> Result<String, String> {
        let build = state.build.get().ok_or("Builds are not available in this window")?;
        let fin = state.agent_controller().and_then(|c| c.bridge().builds_finished(state)).ok_or("Builds are not available in this window")?;
        if let Some(c) = state.agent_controller() { bridge::note_compile(c); }
        let before = fin.get(); build.request(Reason::AgentCompile);
        let dl = Instant::now() + Duration::from_secs(state.config.build.timeout_s.saturating_add(20));
        if !wait_for_builds(state, build, dl).await { return Err("The build did not finish in time; call compile again later".into()); }
        if fin.get() == before { return Err(format!("The build did not run: {}", state.status.build.text())); }
        let out = build.last_outcome().ok_or("The build did not report a result")?;
        match &out.status { BuildStatus::Success | BuildStatus::Errors => Ok(build_report(state, build, &out)), BuildStatus::Cancelled => Err("The build was stopped before it finished".into()), BuildStatus::TimedOut => Err(format!("The build was stopped after {} s (build.timeout_s)", state.config.build.timeout_s)), BuildStatus::SpawnFailed(m) => Err(format!("The compiler could not run: {m}")) }
    }
    fn spawn_render_worker() -> Worker {
        let ((tx, rx), done) = (mpsc::channel::<RenderJob>(), Arc::new((Mutex::new(false), Condvar::new())));
        let sig = done.clone();
        let handle = std::thread::Builder::new().name("lemma-render".into()).spawn(move || {
            struct Done(Arc<(Mutex<bool>, Condvar)>);
            impl Drop for Done { fn drop(&mut self) { *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = true; self.0.1.notify_all(); } }
            let (_d, mut open) = (Done(sig), None::<OpenPdf>);
            loop {
                let job = match rx.recv_timeout(RENDER_IDLE) { Ok(j) => j, Err(mpsc::RecvTimeoutError::Timeout) => { open = None; let Ok(j) = rx.recv() else { return }; j } Err(mpsc::RecvTimeoutError::Disconnected) => return };
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render_job(&mut open, &job.0, job.1, &job.2))).unwrap_or_else(|_| { open = None; Err("rendering the page failed".into()) });
                let _ = job.3.send_blocking(res);
            }
        }).inspect_err(|e| tracing::warn!("cannot start the render thread: {e}")).ok();
        Worker(tx, handle, done)
    }
}

pub async fn handle(state: Rc<WindowState>, call: ToolCall) {
    use EditorRequest as R;
    let ToolCall { call, req, reply } = call;
    let (started, tool) = (Instant::now(), tool_name(&req));
    let path = match &req {
        R::ReadFile { path, .. }
        | R::Edit { path, .. }
        | R::Write { path, .. }
        | R::ReadText { path, .. }
        | R::WriteText { path, .. } => Some(path.clone()),
        R::Outline { path } | R::Diagnostics { path } => path.clone(),
        _ => None,
    };
    let mutates = matches!(req, R::Edit { .. } | R::Write { .. } | R::WriteText { .. });
    let acp_fs = matches!(req, R::ReadText { .. } | R::WriteText { .. });
    let ver = |st: &WindowState| {
        let p = st.workspace.root().resolve(path.as_deref()?).ok()?;
        let d = st.workspace.get(&p)?;
        Some((Rc::as_ptr(&d), d.version()))
    };
    let before = mutates.then(|| ver(&state)).flatten();
    let mut ans = match req {
        r @ (R::ReadFile { .. }
        | R::Edit { .. }
        | R::Write { .. }
        | R::ReadText { .. }
        | R::WriteText { .. }) => agent_edits::perform(&state.workspace, call, r).await,
        r => {
            let res = match r {
                R::ListFiles => list_files(&state).await.map(txt),
                R::Outline { path } => outline(&state, path.as_deref()).await.map(txt),
                R::Compile => compile(&state).await.map(txt),
                R::Diagnostics { path } => diagnostics(&state, path.as_deref()).map(txt),
                R::Selection => selection(&state).map(txt),
                R::RenderPage { page } => render_page(&state, page).await,
                R::ReviewState => Ok(txt(review_state(&state))),
                _ => unreachable!(),
            };
            match res {
                Ok(content) => ToolReply {
                    content,
                    is_error: false,
                },
                Err(m) => error_reply(&m),
            }
        }
    };
    if mutates
        && !ans.is_error
        && ver(&state) != before
        && let Some(c) = state.agent_controller()
    {
        bridge::note_file_changed(c);
    }
    let fb = if acp_fs { None } else { take_feedback(&state) };
    if let Some(fb) = &fb {
        let pfx = if tool == "get_review_state" {
            "\nWhat the user did since the last report:\n"
        } else {
            "\n\n"
        };
        add_text(&mut ans, &format!("{pfx}{fb}"));
    } else if tool == "get_review_state" {
        add_text(
            &mut ans,
            "\nThe user has not accepted, rejected or edited anything since the last report.\n",
        );
    }
    let (text, bytes) = reply_text_prefix(&ans, bridge::TOOL_RECORD_TEXT);
    let images = ans
        .content
        .iter()
        .filter(|c| matches!(c, ToolContent::Png(_)))
        .count();
    let rec = ToolRecord {
        call,
        tool,
        path,
        is_error: ans.is_error,
        text,
        bytes,
        images,
        elapsed: started.elapsed(),
    };
    if reply.send(ans).is_err()
        && let Some(fb) = fb
    {
        requeue_feedback(&state, fb);
    }
    if let Some(c) = state.agent_controller() {
        c.bridge().record_tool(rec);
    }
}

fn build_graph(
    hint: Option<PathBuf>,
    live: &HashMap<PathBuf, String>,
    project: &Path,
) -> Option<Graph> {
    let text_of = |p: &Path| -> Option<String> {
        let k = normalize(p);
        k.starts_with(project).then_some(())?;
        if let Some(t) = live.get(&k) {
            return Some(t.clone());
        }
        saver::decode(&std::fs::read(&k).ok()?, None)
            .ok()
            .map(|d| d.text)
    };
    let root = match hint
        .map(|h| normalize(&h))
        .filter(|h| h.starts_with(project))
    {
        Some(h) => text_of(&h)
            .and_then(|t| parse_magic(&t).root)
            .and_then(|m| h.parent().map(|d| normalize(&d.join(m))))
            .filter(|p| p.is_file() && p.starts_with(project))
            .unwrap_or(h),
        None => {
            let mut cands: Vec<_> = std::fs::read_dir(project)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension() == Some("tex".as_ref()) && p.is_file())
                .collect();
            let is_main = |p: &PathBuf| p.file_name() != Some("main.tex".as_ref());
            cands.sort_by(|a, b| is_main(a).cmp(&is_main(b)).then_with(|| a.cmp(b)));
            cands
                .into_iter()
                .find(|p| text_of(p).is_some_and(|t| index_file(&t).has_documentclass))?
        }
    };
    let (mut idx, mut seen) = (ProjectIndex::default(), HashSet::new());
    loop {
        let mut added = false;
        for f in idx.project_files(&root) {
            if seen.len() < GRAPH_MAX_FILES
                && seen.insert(f.clone())
                && let Some(t) = text_of(&f)
            {
                idx.update_file(f, Arc::new(index_file(&t)));
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    let files: Vec<_> = idx
        .project_files(&root)
        .into_iter()
        .map(|p| (p.clone(), idx.files.get(&p).cloned()))
        .collect();
    let root_dir = root.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut bibs = Vec::new();
    for inc in files
        .iter()
        .flat_map(|(_, i)| i.iter().flat_map(|x| &x.includes))
    {
        let name = match inc.kind {
            IncludeKind::Bibliography if Path::new(&inc.target).extension().is_none() => {
                format!("{}.bib", inc.target)
            }
            IncludeKind::Bibliography | IncludeKind::BibResource => inc.target.clone(),
            _ => continue,
        };
        let p = clean_path(&root_dir.join(name));
        if p.is_file() && !bibs.contains(&p) {
            bibs.push(p);
        }
    }
    Some(Graph(root, files, bibs))
}

async fn list_files(state: &Rc<WindowState>) -> Result<String, String> {
    let (root, skip) = (state.workspace.root().clone(), output_dirs(state));
    let graph = project_graph(state).await;
    let doc_files: Vec<(PathBuf, &'static str)> =
        graph.as_ref().map_or_else(Vec::new, |Graph(gr, fs, bs)| {
            let note = |p: &PathBuf, i: &Option<Arc<FileIndex>>| {
                if p == gr {
                    " (root document)"
                } else if i.is_none() {
                    " (missing)"
                } else {
                    ""
                }
            };
            fs.iter()
                .map(|(p, i)| (p.clone(), note(p, i)))
                .chain(bs.iter().map(|p| (p.clone(), "")))
                .filter(|(p, _)| p.starts_with(root.path()))
                .collect()
        });
    gio::spawn_blocking(move || {
        let walk = workspace::walk_project(root.path(), &skip, WALK_MAX_FILES, WALK_MAX_DIRS);
        let (mut listed, mut count, mut omitted) = (HashSet::new(), 0usize, 0usize);
        let mut out = format!("Project root: {}\n", agent_path(root.path()));
        let mut add = |dst: &mut String, p: PathBuf, note: &str| -> bool {
            if !listed.insert(p.clone()) {
                return false;
            }
            if count == LIST_FILES_MAX {
                omitted += 1;
                return false;
            }
            count += 1;
            _ = writeln!(dst, "{}{note}", root.agent_name(&p));
            true
        };
        if !doc_files.is_empty() {
            out.push_str("Files of the document (the root document first):\n");
        }
        let mut has_graph = false;
        for (p, note) in &doc_files {
            has_graph |= add(&mut out, normalize(p), note);
        }
        let mut others = String::new();
        for p in walk.files {
            if !p
                .file_name()
                .is_some_and(|n| lemma_core::path::is_tex_artifact_name(&n.to_string_lossy()))
            {
                add(&mut others, p, "");
            }
        }
        if !others.is_empty() {
            out.push_str(if has_graph {
                "Other files:\n"
            } else {
                "Files:\n"
            });
            out.push_str(&others);
        }
        if count == 0 {
            out.push_str("The project has no files yet.\n");
        }
        if omitted > 0 || walk.truncated {
            let n = if omitted > 0 {
                format!("{omitted} ")
            } else {
                String::new()
            };
            _ = writeln!(
                out,
                "(the list stops at {LIST_FILES_MAX} entries; {n}more files are not listed)"
            );
        }
        out
    })
    .await
    .map_err(|_| "listing the project failed".into())
}

fn format_outline(name: &str, idx: &FileIndex, out: &mut String) {
    const LVLS: &str = "part,chapter,section,subsection,subsubsection,paragraph,subparagraph";
    _ = writeln!(out, "{name}");
    let top = idx.outline.iter().map(|i| i.level).min().unwrap_or(0);
    let mut rows: Vec<(u32, u8, Option<u8>, String)> = Vec::new();
    for i in &idx.outline {
        let (st, env) = (
            if i.starred { "*" } else { "" },
            i.env.as_deref().unwrap_or("theorem"),
        );
        let txt = if i.level < 7 {
            let lv = LVLS
                .split(',')
                .nth(usize::from(i.level))
                .unwrap_or("section");
            format!("\\{lv}{st}{{{}}}", i.title)
        } else if i.title.is_empty() {
            format!("\\begin{{{env}{st}}}")
        } else {
            format!("\\begin{{{env}{st}}}[{}]", i.title)
        };
        rows.push((i.line, 0, (i.level < 7).then(|| i.level - top), txt));
    }
    for l in &idx.labels {
        let mut s = format!("\\label{{{}}}", l.name);
        if let Some(e) = &l.env {
            _ = write!(s, "  (in {e})");
        }
        rows.push((l.line, 1, None, s));
    }
    for inc in &idx.includes {
        let cmd = match inc.kind {
            IncludeKind::Input => "input",
            IncludeKind::Include => "include",
            IncludeKind::Subfile => "subfile",
            IncludeKind::Import => "import",
            _ => continue,
        };
        rows.push((inc.line, 2, None, format!("\\{cmd}{{{}}}", inc.target)));
    }
    rows.sort_by_key(|e| (e.0, e.1));
    if rows.is_empty() {
        return out.push_str("  (no sections, theorems, labels or includes)\n");
    }
    let mut depth = 0u8;
    for (line, _, lv, t) in rows {
        if let Some(l) = lv {
            depth = l;
        }
        let ind = usize::from(depth) * 2 + usize::from(lv.is_none()) * 2;
        _ = writeln!(out, "{:>6}  {:ind$}{t}", line + 1, "");
    }
}

fn build_report(state: &WindowState, build: &BuildController, o: &BuildOutcome) -> String {
    let probs = build.diagnostics().problems_for_agent();
    let errs: Vec<_> = probs
        .iter()
        .filter(|p| p.severity == Severity::Error)
        .collect();
    let cnt = |s| probs.iter().filter(|p| p.severity == s).count();
    let (warns, boxes, s) = (
        cnt(Severity::Warning),
        cnt(Severity::BadBox),
        o.elapsed.as_secs_f64(),
    );
    let mut out = if o.status == BuildStatus::Success && errs.is_empty() {
        format!("Build succeeded in {s:.1} s.")
    } else {
        format!(
            "Build failed with {} in {s:.1} s.",
            plural(errs.len().max(1), "error", "errors")
        )
    };
    match &o.report.output {
        Some((pdf, pages)) => {
            let n = pdf
                .file_name()
                .map_or_else(|| agent_path(pdf), |n| n.to_string_lossy().into_owned());
            _ = write!(
                out,
                " {n} has {}.",
                plural(*pages as usize, "page", "pages")
            );
        }
        None => out.push_str(" No PDF was written."),
    }
    _ = writeln!(
        out,
        " {}, {}.",
        plural(warns, "warning", "warnings"),
        plural(boxes, "bad box", "bad boxes")
    );
    if !errs.is_empty() {
        out.push_str("Errors:\n");
        for p in errs.iter().take(COMPILE_MAX_ERRORS) {
            _ = writeln!(out, "{}: {}", prob_loc(state, p), p.message);
        }
        if errs.len() > COMPILE_MAX_ERRORS {
            _ = writeln!(
                out,
                "… and {} more errors.",
                errs.len() - COMPILE_MAX_ERRORS
            );
        }
    } else if o.status == BuildStatus::Errors {
        out.push_str("The compiler reported a failure without a TeX error; see get_diagnostics.\n");
    }
    if warns + boxes > 0 || errs.len() > COMPILE_MAX_ERRORS {
        out.push_str("Call get_diagnostics for every problem with its context.\n");
    }
    out
}

fn diagnostics(state: &Rc<WindowState>, path: Option<&Path>) -> Result<String, String> {
    let build = state
        .build
        .get()
        .ok_or("Builds are not available in this window")?;
    let file = path.map(|p| resolve_path(state, p)).transpose()?;
    let probs = build.diagnostics().problems_for_agent();
    if build.last_outcome().is_none() && probs.is_empty() {
        return Ok("No build has run in this session yet; call compile first.".into());
    }
    let shown: Vec<_> = probs
        .iter()
        .filter(|p| file.as_ref().is_none_or(|f| normalize(&p.path) == *f))
        .collect();
    let scope = file
        .as_ref()
        .map(|f| format!(" in {}", rel(state, f)))
        .unwrap_or_default();
    if shown.is_empty() {
        return Ok(format!(
            "No errors, warnings or bad boxes{scope} in the last build."
        ));
    }
    let cnt = |s| shown.iter().filter(|p| p.severity == s).count();
    let mut out = format!(
        "{}, {}, {}{scope} in the last build (line numbers refer to the current text):\n",
        plural(cnt(Severity::Error), "error", "errors"),
        plural(cnt(Severity::Warning), "warning", "warnings"),
        plural(cnt(Severity::BadBox), "bad box", "bad boxes")
    );
    for p in shown.iter().take(DIAGNOSTICS_MAX) {
        let sev = match p.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::BadBox => "bad box",
            Severity::Info => "info",
        };
        _ = writeln!(out, "{}: {sev}: {}", prob_loc(state, p), p.message);
        if let Some(ctx) = &p.context {
            for l in ctx.lines().filter(|l| !l.trim().is_empty()) {
                _ = writeln!(out, "    {l}");
            }
        }
    }
    if shown.len() > DIAGNOSTICS_MAX {
        _ = writeln!(
            out,
            "… and {} more (pass file_path to see one file's)",
            shown.len() - DIAGNOSTICS_MAX
        );
    }
    Ok(out)
}

async fn render_page(state: &Rc<WindowState>, page: u32) -> Result<Vec<ToolContent>, String> {
    if page == 0 {
        return Err("Pages are numbered from 1".into());
    }
    let mut still = false;
    if let Some(b) = state.build.get() {
        let dl =
            Instant::now() + Duration::from_secs(state.config.build.timeout_s.saturating_add(10));
        still = !wait_for_builds(state, b, dl).await;
    }
    let pdf = match state.build.get() {
        Some(b) => match b
            .last_outcome()
            .and_then(|o| o.pdf)
            .or_else(|| state.pdf.get().and_then(|p| p.requested_pdf()))
        {
            Some(p) => Some(p),
            None => b.show_existing_pdf().await.ok(),
        },
        None => None,
    }
    .ok_or(if still {
        "There is no PDF yet and a build is still running; call render_page again when it has finished"
    } else {
        "There is no PDF yet; call compile first"
    })?;
    let (dir, name) = (runtime_dir(state), rel(state, &pdf));
    let (tx, rx) = async_channel::bounded(1);
    let mut job = RenderJob(pdf, page, dir, tx);
    let mut sent = false;
    for _ in 0..2 {
        let mut slot = RENDER_WORKER.lock().unwrap_or_else(|e| e.into_inner());
        match slot.get_or_insert_with(spawn_render_worker).0.send(job) {
            Ok(()) => {
                sent = true;
                break;
            }
            Err(e) => {
                *slot = None;
                job = e.0;
            }
        }
    }
    if !sent {
        return Err(format!(
            "{name}: rendering the page failed: the render thread does not start"
        ));
    }
    let Rendered(png, width, height, pages, copy, stamp) = rx
        .recv()
        .await
        .unwrap_or_else(|_| Err("rendering the page failed".into()))
        .map_err(|e| format!("{name}: {e}"))?;
    if let Some(c) = state.agent_controller()
        && let Some(st) = stamp
    {
        c.bridge().note_render_copy(copy.clone(), st);
    }
    let mut note = format!(
        "Page {page} of {pages} of {name}, rendered at {width}×{height} pixels. A copy of the image is at {}.",
        agent_path(&copy)
    );
    if still {
        note.push_str(" A build is still running: this is the PDF from before it; call render_page again when it has finished to see the new one.");
    }
    Ok(vec![ToolContent::Png(png), ToolContent::Text(note)])
}

fn render_job(
    open: &mut Option<OpenPdf>,
    pdf: &Path,
    page: u32,
    dir: &Path,
) -> Result<Rendered, String> {
    let meta = std::fs::metadata(pdf).map_err(|e| format!("cannot read the PDF: {e}"))?;
    let stamp = (pdf.to_path_buf(), meta.len(), meta.modified().ok());
    if open.as_ref().is_none_or(|o| o.0 != stamp) {
        *open = None;
        let bytes = std::fs::read(pdf).map_err(|e| format!("cannot read the PDF: {e}"))?;
        let doc = poppler::Document::from_bytes(&glib::Bytes::from_owned(bytes), None)
            .map_err(|e| format!("cannot open the PDF (a build may be writing it): {e}"))?;
        *open = Some(OpenPdf(stamp, doc, VecDeque::new()));
    }
    let OpenPdf(_, doc, cache) = open.as_mut().expect("opened");
    let pages = doc.n_pages();
    let (_, png, width, height) = match cache.iter().position(|p| p.0 == page) {
        Some(i) => {
            let hit = cache.remove(i).expect("found");
            cache.push_back(hit.clone());
            hit
        }
        None => {
            let idx = i32::try_from(page - 1).unwrap_or(i32::MAX);
            let src = (idx < pages)
                .then(|| doc.page(idx))
                .flatten()
                .ok_or_else(|| {
                    format!(
                        "page {page} does not exist: the PDF has {}",
                        plural(usize::try_from(pages).unwrap_or(0), "page", "pages")
                    )
                })?;
            let (w_pt, h_pt) = src.size();
            if w_pt <= 0.0 || h_pt <= 0.0 {
                return Err(format!("page {page} has no size"));
            }
            let sc = RENDER_SCALE
                .min(f64::from(RENDER_MAX_HEIGHT) / h_pt)
                .min(f64::from(RENDER_MAX_WIDTH) / w_pt);
            let w = ((w_pt * sc).round() as i32).clamp(1, RENDER_MAX_WIDTH);
            let h = ((h_pt * sc).round() as i32).clamp(1, RENDER_MAX_HEIGHT);
            let re = |e: cairo::Error| format!("cannot render page {page}: {e}");
            let surf = cairo::ImageSurface::create(cairo::Format::Rgb24, w, h).map_err(re)?;
            {
                let cr = cairo::Context::new(&surf).map_err(re)?;
                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.paint().map_err(re)?;
                cr.scale(sc, sc);
                src.render(&cr);
            }
            surf.flush();
            let mut png = Vec::new();
            surf.write_to_png(&mut png)
                .map_err(|e| format!("cannot encode page {page}: {e}"))?;
            let item = (page, png, w, h);
            cache.push_back(item.clone());
            while cache.len() > 1
                && cache.iter().map(|p| p.1.len()).sum::<usize>() > RENDER_CACHE_BYTES
            {
                cache.pop_front();
            }
            item
        }
    };
    create_private_dir(dir).map_err(|e| agent_text(&e, dir))?;
    let copy = dir.join(format!("page-{page}.png"));
    std::fs::write(&copy, &png).map_err(|e| format!("cannot write {}: {e}", agent_path(&copy)))?;
    let fstamp = std::fs::metadata(&copy)
        .ok()
        .and_then(|m| Some((m.len(), m.modified().ok()?)));
    Ok(Rendered(png, width, height, pages, copy, fstamp))
}

fn review_state(state: &WindowState) -> String {
    let ws = &state.workspace;
    for d in review_ui::reviewed_documents(ws) {
        review_ui::recompute_if_stale(&d);
    }
    let docs = review_ui::reviewed_documents(ws);
    if docs.is_empty() {
        return "No pending changes: the user has accepted or rejected all of them.\n".into();
    }
    let (files, hunks) = review_ui::summary(ws);
    let mut out = format!(
        "{} awaiting review in {}. Unified diff of the text the user accepted (---) and the current text (+++):\n",
        plural(hunks, "change", "changes"),
        plural(files, "file", "files")
    );
    let (mut unshown, mut bytes) = (Vec::new(), 0usize);
    for doc in docs {
        let name = rel(state, doc.path());
        let r = doc.review.borrow();
        let Some(r) = r.as_ref() else { continue };
        let ch = r.hunks();
        if bytes >= REVIEW_STATE_BYTES {
            if let (Some(a), Some(b)) = (ch.first(), ch.last()) {
                unshown.push((
                    name,
                    ch.len(),
                    a.cur_lines.start + 1..=b.cur_lines.end.max(b.cur_lines.start + 1),
                ));
            }
            continue;
        }
        let left = REVIEW_STATE_BYTES - bytes;
        let lim = DiffLimit {
            changes: REVIEW_STATE_FILE_CHANGES,
            bytes: REVIEW_STATE_FILE_BYTES.min(left),
        };
        let (diff, rem) = doc.with_text(|cur| review_diff(&name, r.baseline(), cur, ch, lim));
        if let Some(lo) = &rem
            && diff.is_empty()
            && left < REVIEW_STATE_FILE_BYTES
        {
            bytes = REVIEW_STATE_BYTES;
            unshown.push((name, lo.changes, lo.lines.clone()));
            continue;
        }
        bytes += diff.len();
        out.push_str(&diff);
        if !diff.is_empty() && !diff.ends_with('\n') {
            out.push('\n');
        }
        if let Some(lo) = rem {
            let (n, a, b) = (lo.changes, lo.lines.start(), lo.lines.end());
            let (w, more, tail) = (
                if n == 1 { "change" } else { "changes" },
                if diff.is_empty() { "" } else { "more " },
                if diff.is_empty() {
                    ", too long to quote here: read_file shows them"
                } else {
                    ": read_file shows them"
                },
            );
            _ = writeln!(out, "… {n} {more}{w} in {name}, lines {a}–{b}{tail}");
        }
    }
    if !unshown.is_empty() {
        let tot: usize = unshown.iter().map(|(_, n, _)| n).sum();
        let nf = if unshown.len() == 1 { "file" } else { "files" };
        _ = writeln!(
            out,
            "… {} more {nf} with {}, not shown (the reply's limit); read_file shows them:",
            unshown.len(),
            plural(tot, "change", "changes")
        );
        for (name, n, lines) in unshown.iter().take(REVIEW_STATE_LISTED_FILES) {
            _ = writeln!(
                out,
                "  {name}: {}, lines {}–{}",
                plural(*n, "change", "changes"),
                lines.start(),
                lines.end()
            );
        }
        if unshown.len() > REVIEW_STATE_LISTED_FILES {
            _ = writeln!(
                out,
                "  … and {} more",
                plural(unshown.len() - REVIEW_STATE_LISTED_FILES, "file", "files")
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[rustfmt::skip]
    fn prefix_outline_graph_and_paths() {
        let mk = |parts: &[&str]| ToolReply { content: parts.iter().map(|p| ToolContent::Text((*p).into())).chain([ToolContent::Png(vec![0; 64])]).collect(), is_error: false };
        let short = mk(&["Edited main.tex", "<review_feedback>\n</review_feedback>"]);
        let whole = reply_text(&short);
        assert_eq!((reply_text_prefix(&short, 2048), reply_text_prefix(&short, whole.len())), ((whole.clone(), whole.len()), (whole.clone(), whole.len())));
        let long = mk(&["ab", &"é".repeat(2000)]);
        assert_eq!((reply_text_prefix(&long, 11), reply_text_prefix(&long, 6)), (("ab\n\néé…".into(), 4004), ("ab\n…".into(), 4004)));
        let (p, b) = reply_text_prefix(&long, 2048);
        assert!(p.len() <= 2048 && p.len() >= 2045 && p.ends_with("é…") && b == 4004);
        let src = "\\section{Intro}\\label{sec:intro}\n\\begin{theorem}[Main]\n\\label{thm:main}\n\\end{theorem}\n\\subsection*{Aside}\n\\input{chapters/a}\n";
        let (mut out, mut empty) = (String::new(), String::new());
        format_outline("main.tex", &index_file(src), &mut out);
        format_outline("x.tex", &index_file("text\n"), &mut empty);
        assert_eq!(out, "main.tex\n     1  \\section{Intro}\n     1    \\label{sec:intro}\n     2    \\begin{theorem}[Main]\n     3    \\label{thm:main}  (in theorem)\n     5    \\subsection*{Aside}\n     6      \\input{chapters/a}\n");
        assert_eq!(empty, "x.tex\n  (no sections, theorems, labels or includes)\n");
        let dir = crate::fsutil::private_temp_dir("lemma-graph-").unwrap();
        std::fs::create_dir_all(dir.join("chapters")).unwrap();
        let dir = lemma_core::canonicalize(&dir).unwrap();
        std::fs::write(dir.join("main.tex"), "\\documentclass{article}\n\\addbibresource{refs.bib}\n\\begin{document}\n\\input{chapters/a}\n\\end{document}\n").unwrap();
        std::fs::write(dir.join("refs.bib"), "@book{x}\n").unwrap();
        std::fs::write(dir.join("chapters/a.tex"), "on disk\n").unwrap();
        std::fs::write(dir.join("chapters/b.tex"), "\\section{B}\n").unwrap();
        let live = HashMap::from([(dir.join("chapters/a.tex"), "% !TEX root = ../main.tex\n\\input{chapters/b}\n".into())]);
        let Graph(gr, gf, gb) = build_graph(Some(dir.join("chapters/a.tex")), &live, &dir).unwrap();
        let fs: Vec<_> = gf.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!((gr, fs, gb), (dir.join("main.tex"), vec![dir.join("main.tex"), dir.join("chapters/a.tex"), dir.join("chapters/b.tex")], vec![dir.join("refs.bib")]));
        assert_eq!(build_graph(None, &HashMap::new(), &dir).unwrap().0, dir.join("main.tex"));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((clean_path(Path::new("/p/./out/../build")), plural(1, "page", "pages"), plural(3, "page", "pages")), (PathBuf::from("/p/build"), "1 page".into(), "3 pages".into()));
    }
}
