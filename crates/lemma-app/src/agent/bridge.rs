//! Agent process lifecycle, turn bookkeeping, MCP/ACP pumps, idle-stop & session resume.

use super::{
    AgentController, AgentState, PromptBlock, PromptOrigin, SentPrompt, history, install, panel,
    tools, watcher,
};
use crate::{
    build_ui::Reason,
    hooks::{HookId, Hooks},
    review_ui,
    settings::ConfigFile,
    testmode,
    window::WindowState,
    workspace::{self, TurnSnapshot},
};
use lemma_agent::{
    AcpFlavor, AgentCmd, AgentConfig, AgentEvent, ConfigOpt, StopReason, ToolCall,
    mcp::{McpServer, Timeouts},
};
use lemma_config::{AgentBackend, AgentCfg, Paths};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    fmt,
    future::Future,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime},
};

macro_rules! def_types { ($($it:item)*) => { $($it)* }; }
macro_rules! one_liners { ($($it:item)*) => { $($it)* }; }

pub const APPEND: &str = "You are working inside Lemma, a LaTeX editor. The user reviews every \
change you make as red/green hunks. Make ALL file changes with mcp__lemma__edit or \
mcp__lemma__write; never write files with Bash or other tools. mcp__lemma__read_file returns the \
live editor buffer, including unsaved changes. Build with mcp__lemma__compile and read errors with \
mcp__lemma__get_diagnostics instead of running latexmk. Tool results may contain a \
<review_feedback> block listing hunks the user accepted, rejected or modified; do not re-apply \
rejected changes unless asked. Follow the project's existing macros and style.";

pub const GENERIC_APPEND: &str = "You are working inside Lemma, a LaTeX editor. The user \
reviews every change you make as red/green hunks. Lemma provides an MCP server named \"lemma\" \
whose tools work on the live editor buffers: prefer its edit and write tools for changing files \
and its read_file tool for reading them (it includes unsaved changes). Never change files with \
shell commands (sed, redirections, scripts). Build with its compile tool and read errors with \
its get_diagnostics tool instead of running latexmk. Tool results may contain a \
<review_feedback> block listing hunks the user accepted, rejected or modified; do not re-apply \
rejected changes unless asked. Follow the project's existing macros and style.";

pub const START_TIMEOUT: Duration = Duration::from_secs(60);
pub const AFTER_TURN_GRACE: Duration = Duration::from_secs(10);
pub const LATE_BUILD_DELAY: Duration = Duration::from_millis(300);
pub const CANCEL_GRACE: Duration = Duration::from_secs(3);
pub const HELD_PROMPT_TIMEOUT: Duration = Duration::from_secs(30);
pub const NOTIFICATION_ID: &str = "lemma-agent-turn-ended";
pub const TOOL_RECORD_TEXT: usize = 2048;
pub const EFFORT_OPTIONS: &[&str] = &["effort", "reasoning_effort"];

const MCP_BRIDGE: &str = "lemma-mcp";
const TOOL_RECORDS_KEPT: usize = 64;
const EVENT_DURATIONS_KEPT: usize = 4096;
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 107;
const STOPPED: &str = "The agent was stopped";
const WINDOW_GONE: &str = "The window was closed";

def_types! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ToolRecord {
        pub call: u64, pub tool: &'static str, pub path: Option<PathBuf>, pub is_error: bool,
        pub text: String, pub bytes: usize, pub images: usize, pub elapsed: Duration,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct OpenTurn(u32, bool, bool, bool);
    #[derive(Clone, Default)]
    struct Prefs(String, String, String);
    #[derive(Clone)]
    struct Resume(String, PathBuf, AgentBackend, Prefs);
    struct Session {
        generation: u64, cwd: PathBuf, cmd: async_channel::Sender<AgentCmd>,
        outbox: async_channel::Sender<AgentCmd>, mcp: Option<McpServer>, flavor: AcpFlavor,
        backend: AgentBackend, process: bool, loadable: Option<String>, conversation: bool, prefs: Prefs,
    }
    #[derive(Default)]
    struct Timer(Rc<RefCell<Option<glib::SourceId>>>);
    struct Snapshot(u32, Rc<TurnSnapshot>, Rc<HashMap<PathBuf, String>>);
    type SnapshotCell = Rc<RefCell<Option<Snapshot>>>;
    type HeldPrompt = (u32, Vec<PromptBlock>, Option<String>);
    struct Resolved(PathBuf, Vec<OsString>, Vec<(OsString, OsString)>, PathBuf, PathBuf, String, AcpFlavor);
    #[derive(Default)]
    pub struct Bridge {
        generation: Cell<u64>, session: RefCell<Option<Session>>,
        waiters: RefCell<Vec<async_channel::Sender<Result<(), String>>>>,
        start_timer: Timer, held_timer: Timer, cancel_timer: Timer, snapshot_timer: Timer,
        idle_timer: Timer, late_build: Timer, preparing: Cell<Option<u64>>,
        prepare_tokens: Cell<u64>, stale_turn_ends: Cell<u32>, held: RefCell<Option<HeldPrompt>>,
        undelivered_feedback: RefCell<String>, render_copies: RefCell<Vec<(PathBuf, (u64, SystemTime))>>,
        hooks_installed: Cell<bool>, cancel_requested: Cell<bool>, turn: Cell<Option<OpenTurn>>,
        cancel_grace: Cell<Option<Duration>>, mcp_timeouts: Cell<Option<Timeouts>>,
        last_turn_end: Cell<Option<Instant>>, grace: Cell<Option<Duration>>, snapshot: SnapshotCell,
        records: RefCell<VecDeque<ToolRecord>>, tool_hooks: Hooks<dyn Fn(&ToolRecord)>,
        durations: RefCell<VecDeque<(&'static str, Duration)>>,
        builds_finished: RefCell<Option<Rc<Cell<u64>>>>,
        build_waiters: Rc<RefCell<Vec<async_channel::Sender<()>>>>,
        idle_after: Cell<Option<Duration>>, resume: RefCell<Option<Resume>>,
        pending_permissions: RefCell<HashSet<u64>>,
    }
}

impl Prefs {
    one_liners! {
        fn configured(c: &AgentCfg) -> Self { Self((if c.default_mode == "plan" { "plan" } else { "default" }).into(), c.model_for(c.backend).into(), c.effort_for(c.backend).into()) }
        fn of(mode: &str, opts: &[ConfigOpt]) -> Self { let cur = |ids: &[&str]| ids.iter().find_map(|id| opts.iter().find(|o| o.id == *id)).map_or_else(String::new, |o| o.current.clone()); Self(mode.into(), cur(&["model"]), cur(EFFORT_OPTIONS)) }
    }
}

impl Session {
    one_liners! {
        fn continuable(&self, b: AgentBackend) -> Option<&String> { self.loadable.as_ref().filter(|_| self.backend == b) }
        fn shut_down(mut self) { tracing::info!("stopping agent session {}", self.generation); let _ = self.cmd.try_send(AgentCmd::Shutdown); self.cmd.close(); self.outbox.close(); if let Some(mcp) = self.mcp.take() { drop(gio::spawn_blocking(move || mcp.stop())); } }
    }
}

impl Timer {
    one_liners! {
        fn clear(&self) { if let Some(id) = self.0.take() { id.remove(); } }
        fn is_set(&self) -> bool { self.0.borrow().is_some() }
        fn arm(&self, delay: Duration, f: impl FnOnce() + 'static) { self.clear(); let slot = Rc::downgrade(&self.0); self.0.replace(Some(glib::timeout_add_local_once(delay, move || { if let Some(s) = slot.upgrade() { s.take(); } f(); }))); }
    }
}

impl fmt::Debug for Bridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bridge")
            .field("generation", &self.generation.get())
            .field("session", &self.session.borrow().is_some())
            .field("turn", &self.turn.get())
            .finish_non_exhaustive()
    }
}

impl Bridge {
    one_liners! {
        pub fn has_session(&self) -> bool { self.session.borrow().is_some() }
        pub fn is_preparing(&self) -> bool { self.preparing.get().is_some() }
        pub fn tool_records(&self) -> Vec<ToolRecord> { self.records.borrow().iter().cloned().collect() }
        pub fn connect_tool_done(&self, f: impl Fn(&ToolRecord) + 'static) -> HookId { self.tool_hooks.add(Rc::new(f)) }
        pub fn disconnect_tool_done(&self, id: HookId) { self.tool_hooks.remove(id); }
        pub fn event_durations(&self) -> Vec<(&'static str, Duration)> { self.durations.borrow().iter().copied().collect() }
        pub fn set_after_turn_grace(&self, g: Duration) { self.grace.set(Some(g)); }
        pub fn set_cancel_grace(&self, g: Duration) { self.cancel_grace.set(Some(g)); }
        pub fn set_idle_stop(&self, a: Option<Duration>) { self.idle_after.set(a); }
        pub fn idle_stop_pending(&self) -> bool { self.idle_timer.is_set() }
        pub fn resumable_session(&self) -> Option<String> { self.resume.borrow().as_ref().map(|r| r.0.clone()) }
        pub fn open_turn(&self) -> Option<u32> { self.turn.get().map(|t| t.0) }
        pub(crate) fn take_undelivered_feedback(&self) -> String { self.undelivered_feedback.take() }
        pub(crate) fn keep_undelivered_feedback(&self, s: &str) { self.undelivered_feedback.borrow_mut().insert_str(0, s); }
        pub fn set_mcp_timeouts(&self, t: Option<Timeouts>) { self.mcp_timeouts.set(t); if let Some(t) = t && let Some(s) = self.session.borrow().as_ref() && let Some(m) = &s.mcp { m.set_timeouts(t); } }
        pub(crate) fn note_render_copy(&self, path: PathBuf, stamp: (u64, SystemTime)) { let mut c = self.render_copies.borrow_mut(); c.retain(|(p, _)| *p != path); c.push((path, stamp)); }
        pub(crate) fn record_tool(&self, rec: ToolRecord) { { let mut r = self.records.borrow_mut(); if r.len() == TOOL_RECORDS_KEPT { r.pop_front(); } r.push_back(rec.clone()); } for f in self.tool_hooks.snapshot() { f(&rec); } }
        pub(crate) fn builds_finished(&self, st: &WindowState) -> Option<Rc<Cell<u64>>> { if let Some(c) = self.builds_finished.borrow().as_ref() { return Some(c.clone()); } let counter = Rc::new(Cell::new(0u64)); let (cnt, ws) = (counter.clone(), self.build_waiters.clone()); st.build.get()?.connect_finished(move |_| { cnt.set(cnt.get() + 1); ws.borrow_mut().retain(|tx| { let _ = tx.try_send(()); !tx.is_closed() }); }); self.builds_finished.replace(Some(counter.clone())); Some(counter) }
        pub(crate) fn watch_build_finished(&self, st: &WindowState, tx: async_channel::Sender<()>) { if self.builds_finished(st).is_some() { let mut w = self.build_waiters.borrow_mut(); w.retain(|c| !c.is_closed()); w.push(tx); } }
        fn send(&self, cmd: AgentCmd) -> bool { self.session.borrow().as_ref().is_some_and(|s| s.outbox.try_send(cmd).is_ok()) }
        fn resolve_waiters(&self, res: &Result<(), String>) { for w in self.waiters.take() { let _ = w.try_send(res.clone()); } }
        fn teardown(&self) -> u64 { let g = self.generation.get() + 1; self.generation.set(g); self.start_timer.clear(); self.cancel_timer.clear(); self.idle_timer.clear(); if let Some(s) = self.session.take() { s.shut_down(); } self.pending_permissions.borrow_mut().clear(); g }
        fn install_session(&self, (generation, cwd, flavor, backend, process): (u64, PathBuf, AcpFlavor, AgentBackend, bool), cmd: async_channel::Sender<AgentCmd>, mcp: Option<McpServer>) { let (outbox, q) = async_channel::unbounded(); let dst = cmd.clone(); glib::spawn_future_local(async move { while let Ok(m) = q.recv().await { if dst.send(m).await.is_err() { break; } } }); self.session.replace(Some(Session { generation, cwd, cmd, outbox, mcp, flavor, backend, process, loadable: None, conversation: false, prefs: Prefs::default() })); }
    }
}

one_liners! {
    fn names_of(b: AgentBackend) -> (&'static str, &'static str, &'static str) { use AgentBackend::*; match b { Claude => ("Claude", "Claude", "Claude Code"), Api => ("Claude (API)", "Claude", "Anthropic API"), Pi => ("Pi", "Pi", "Pi"), Codex => ("Codex", "Codex", "Codex"), Grok => ("Grok Build", "Grok", "Grok Build"), Gemini => ("Gemini CLI", "Gemini", "Gemini CLI"), OpenCode => ("OpenCode", "OpenCode", "OpenCode"), Copilot => ("Copilot", "Copilot", "GitHub Copilot"), Custom => ("Custom agent", "Custom agent", "Custom agent") } }
    fn custom_or(b: AgentBackend, cfg: &AgentCfg, fallback: &'static str) -> String { cfg.acp(b).map(|t| t.name.trim()).filter(|n| !n.is_empty()).unwrap_or(fallback).into() }
    pub fn backend_name(b: AgentBackend, cfg: &AgentCfg) -> String { custom_or(b, cfg, names_of(b).0) }
    pub fn agent_label(b: AgentBackend, cfg: &AgentCfg) -> String { custom_or(b, cfg, names_of(b).1) }
    pub fn picker_label(b: AgentBackend, cfg: &AgentCfg) -> String { custom_or(b, cfg, names_of(b).2) }
    pub fn acp_flavor(b: AgentBackend) -> AcpFlavor { if matches!(b, AgentBackend::Claude | AgentBackend::Api) { AcpFlavor::Claude } else { AcpFlavor::Generic } }
    fn label_of(c: &AgentController) -> String { c.window().map_or_else(|| "The agent".into(), |s| agent_label(panel::backend(&s), &s.config.agent)) }
    fn root_of(st: &WindowState) -> PathBuf { st.workspace.root().path().into() }
    pub fn attach_channel(c: &Rc<AgentController>, cmd: async_channel::Sender<AgentCmd>) { let gen_id = c.bridge().teardown(); let (cwd, b) = c.window().map_or_else(|| (PathBuf::new(), AgentBackend::Claude), |s| (root_of(&s), s.config.agent.backend)); c.bridge().install_session((gen_id, cwd, acp_flavor(b), b, b != AgentBackend::Api), cmd, None); forget_held(c); c.set_state(AgentState::Starting); }
    fn socket_pid(name: &str) -> Option<u32> { let (pid, n) = name.strip_prefix("mcp-")?.strip_suffix(".sock")?.split_once('-')?; n.parse::<u64>().ok()?; pid.parse().ok() }
    pub fn remove_stale_sockets(dir: &Path) { let Ok(entries) = std::fs::read_dir(dir) else { return }; for e in entries.flatten() { if let Some(pid) = e.file_name().to_str().and_then(socket_pid) && pid != std::process::id() && !process_exists(pid) && is_socket(&e) { let _ = std::fs::remove_file(e.path()); } } }
    fn fail_start(c: &AgentController, msg: String) { tracing::warn!("the agent did not start: {msg}"); c.bridge().teardown(); c.set_state(AgentState::Failed(msg.clone())); c.bridge().resolve_waiters(&Err(msg)); }
    pub fn stop(c: &AgentController) { let b = c.bridge(); b.teardown(); b.resume.replace(None); b.resolve_waiters(&Err(STOPPED.into())); b.preparing.set(None); forget_held(c); if close_turn(c, StopReason::Cancelled) { c.emit_event(&AgentEvent::TurnEnded(StopReason::Cancelled)); } c.set_state(AgentState::Stopped); tools::remove_render_copies(&b.render_copies.take()); b.records.borrow_mut().clear(); }
    fn forget_held(c: &AgentController) { let b = c.bridge(); b.stale_turn_ends.set(0); b.held_timer.clear(); if let Some((_, _, fb)) = b.held.take() { keep_feedback(c, fb); } }
    fn keep_feedback(c: &AgentController, fb: Option<String>) { if let (Some(fb), Some(st)) = (fb, c.window()) { tools::requeue_feedback(&st, fb); } }
    pub fn event_kind(ev: &AgentEvent) -> &'static str { use AgentEvent as E; match ev { E::Ready { .. } => "ready", E::MessageChunk(_) => "message_chunk", E::ThoughtChunk(_) => "thought_chunk", E::ToolCall { .. } => "tool_call", E::ToolUpdate { .. } => "tool_call_update", E::Plan(_) => "plan", E::Commands(_) => "available_commands", E::ModeChanged(_) => "mode", E::ConfigChanged(_) => "config", E::Permission { .. } => "permission", E::PermissionWithdrawn { .. } => "permission_withdrawn", E::TurnEnded(_) => "turn_ended", E::Error(_) => "error", E::Exited(_) => "exited", E::Usage { .. } => "usage", E::Cost { .. } => "cost", E::Notice(_) => "notice" } }
    fn send_prompt(c: &AgentController, blocks: Vec<PromptBlock>, fb: Option<String>) -> Result<(), String> {
        let b = c.bridge();
        if !b.send(AgentCmd::Prompt(blocks)) { keep_feedback(c, fb); end_turn_locally(c, StopReason::Cancelled); return Err(format!("{} is not running", label_of(c))); }
        if let Some(s) = b.session.borrow_mut().as_mut() { s.conversation = true; }
        if let Some(mut open) = b.turn.get() { open.1 = true; b.turn.set(Some(open)); }
        Ok(())
    }
    fn release_held(c: &AgentController) {
        let b = c.bridge(); b.held_timer.clear();
        let Some((turn, blocks, fb)) = b.held.take() else { return };
        if b.open_turn() != Some(turn) { return keep_feedback(c, fb); }
        if let Err(m) = send_prompt(c, blocks, fb) { c.emit_event(&AgentEvent::Error(m)); }
    }
    pub async fn start_turn(c: &Rc<AgentController>, blocks: Vec<PromptBlock>, origin: PromptOrigin) -> Result<(u32, Vec<PromptBlock>), String> { prepare_turn(c, blocks, origin).await.map(|(t, b, _)| (t, b)) }
    fn end_turn_locally(c: &AgentController, reason: StopReason) { c.bridge().cancel_timer.clear(); if close_turn(c, reason) { c.emit_event(&AgentEvent::TurnEnded(reason)); } }
    pub fn notification_text(st: &WindowState, reason: StopReason) -> (String, String) { let n = agent_label(panel::backend(st), &st.config.agent); let title = match reason { StopReason::EndTurn | StopReason::Cancelled => format!("{n} finished"), StopReason::MaxTokens => format!("{n} stopped: the reply reached its length limit"), StopReason::MaxTurnRequests => format!("{n} stopped: the turn reached its step limit"), StopReason::Refusal => format!("{n} declined the request") }; let body = match review_ui::summary(&st.workspace) { (_, 0) => "No changes to review".into(), (_, 1) => "1 change to review".into(), (1, h) => format!("{h} changes to review in 1 file"), (f, h) => format!("{h} changes to review in {f} files") }; (title, body) }
    pub fn note_file_changed(c: &AgentController) { let b = c.bridge(); if let Some(mut t) = b.turn.get() { (t.2, t.3) = (true, true); return b.turn.set(Some(t)); } let Some(st) = c.window() else { return }; if !in_agent_window(c) || !st.config.build.on_agent_turn_end { return; } let weak = Rc::downgrade(&st); b.late_build.arm(LATE_BUILD_DELAY, move || if let Some(st) = weak.upgrade() { st.request_build(Reason::AgentTurnEnd); }); }
    pub fn late_build_pending(c: &AgentController) -> bool { c.bridge().late_build.is_set() }
    pub fn note_compile(c: &AgentController) { if let Some(mut t) = c.bridge().turn.get() { t.3 = false; c.bridge().turn.set(Some(t)); } }
    pub fn in_agent_window(c: &AgentController) -> bool { let b = c.bridge(); let grace = b.grace.get().unwrap_or(AFTER_TURN_GRACE); b.turn.get().is_some() || b.last_turn_end.get().is_some_and(|e| e.elapsed() < grace) }
    pub fn turn_snapshot(c: &AgentController) -> Option<Rc<TurnSnapshot>> { c.bridge().snapshot.borrow().as_ref().map(|s| s.1.clone()) }
    pub fn turn_start_text(c: &AgentController, path: &Path) -> Option<String> { let snap = c.bridge().snapshot.borrow(); let Snapshot(_, files, docs) = snap.as_ref()?; files.files.get(path).or_else(|| docs.get(path)).cloned() }
    fn idle_after(c: &AgentController) -> Option<Duration> { c.bridge().idle_after.get().or_else(|| { let m = c.window()?.config.agent.idle_stop_min; (m > 0).then(|| Duration::from_secs(u64::from(m) * 60)) }) }
    fn can_idle_stop(c: &AgentController) -> bool { let b = c.bridge(); c.state() == AgentState::Idle && b.preparing.get().is_none() && b.pending_permissions.borrow().is_empty() }
    pub fn permission(c: &AgentController, request: u64, option_id: Option<String>) { c.bridge().pending_permissions.borrow_mut().remove(&request); if !c.bridge().send(AgentCmd::Permission { request, option_id }) { tracing::warn!("permission answer for request {request} dropped: no agent"); } arm_idle_stop(c); }
    pub fn set_mode(c: &AgentController, mode: &str) { let f = c.bridge().session.borrow().as_ref().map_or(AcpFlavor::Claude, |s| s.flavor); if f.offers_mode(mode) { c.bridge().send(AgentCmd::SetMode(mode.into())); } else { tracing::warn!("mode {mode:?} refused: Lemma does not offer it"); } }
    pub fn set_config(c: &AgentController, id: &str, value: &str) { c.bridge().send(AgentCmd::SetConfig { id: id.into(), value: value.into() }); }
    fn root_changed(st: &Rc<WindowState>) { let Some(c) = st.agent_controller() else { return }; let root = root_of(st); if !c.bridge().session.borrow().as_ref().is_some_and(|s| s.cwd != root) { return; } let running = c.is_running(); stop(c); let (lbl, r) = (agent_label(st.config.agent.backend, &st.config.agent), root.display()); st.toast(&if !running && panel::reconnect_for_root(st) { format!("Project folder is now {r}: reconnecting {lbl}") } else { format!("The project folder is now {r}: {lbl} was stopped, and starts there with your next message") }); }
    async fn event_pump(weak: Weak<AgentController>, gen_id: u64, rx: async_channel::Receiver<AgentEvent>) { while let Ok(ev) = rx.recv().await { let Some(c) = weak.upgrade().filter(|c| c.bridge().generation.get() == gen_id) else { return }; let (kind, t0) = (event_kind(&ev), Instant::now()); handle_event(&c, ev); let mut d = c.bridge().durations.borrow_mut(); if d.len() == EVENT_DURATIONS_KEPT { d.pop_front(); } d.push_back((kind, t0.elapsed())); } if let Some(c) = weak.upgrade() && c.bridge().generation.get() == gen_id && c.bridge().has_session() { handle_event(&c, AgentEvent::Exited(None)); } }
    async fn tool_pump(weak: Weak<AgentController>, gen_id: u64, rx: async_channel::Receiver<ToolCall>) { while let Ok(call) = rx.recv().await { match weak.upgrade().filter(|c| c.bridge().generation.get() == gen_id).and_then(|c| c.window()) { Some(st) => _ = glib::spawn_future_local(tools::handle(st, call)), None => _ = call.reply.send(tools::error_reply(STOPPED)) } } }
    fn is_socket(e: &std::fs::DirEntry) -> bool { #[cfg(unix)] { use std::os::unix::fs::FileTypeExt; e.file_type().is_ok_and(|t| t.is_socket()) } #[cfg(windows)] { e.file_type().is_ok_and(|t| t.is_file()) && std::fs::read_to_string(e.path()).is_ok_and(|t| t.trim().parse::<std::net::SocketAddr>().is_ok_and(|a| a.ip().is_loopback())) } }
    fn process_exists(pid: u32) -> bool { #[cfg(windows)] { lemma_core::process::is_running(pid) } #[cfg(unix)] { let Ok(p) = libc::pid_t::try_from(pid) else { return false }; p > 0 && (unsafe { libc::kill(p, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)) } }
}

pub fn ensure_started(c: &Rc<AgentController>) -> impl Future<Output = Result<(), String>> + use<> {
    let b = c.bridge();
    let (tx, rx) = async_channel::bounded(1);
    let ready = match c.state() {
        AgentState::Idle | AgentState::Running { .. } if b.has_session() => Some(Ok(())),
        AgentState::Starting => {
            b.waiters.borrow_mut().push(tx);
            None
        }
        _ => {
            b.waiters.borrow_mut().push(tx);
            let gen_id = b.teardown();
            c.set_state(AgentState::Starting);
            if b.generation.get() == gen_id {
                let (weak, w2) = (Rc::downgrade(c), Rc::downgrade(c));
                b.start_timer.arm(START_TIMEOUT, move || {
                    if let Some(c) = w2.upgrade()
                        && c.bridge().generation.get() == gen_id
                        && c.state() == AgentState::Starting
                    {
                        let n = c.window().map_or_else(
                            || "The agent".into(),
                            |s| backend_name(s.config.agent.backend, &s.config.agent),
                        );
                        fail_start(
                            &c,
                            format!(
                                "{n} did not start within {} seconds",
                                START_TIMEOUT.as_secs()
                            ),
                        );
                    }
                });
                glib::spawn_future_local(async move {
                    if let Err(msg) = start_session(&weak, gen_id).await
                        && let Some(c) = weak.upgrade()
                        && c.bridge().generation.get() == gen_id
                    {
                        fail_start(&c, msg);
                    }
                });
            }
            None
        }
    };
    async move {
        match ready {
            Some(r) => r,
            None => rx.recv().await.unwrap_or_else(|_| Err(STOPPED.into())),
        }
    }
}

async fn start_session(weak: &Weak<AgentController>, gen_id: u64) -> Result<(), String> {
    let (sc, cfg, paths, rt, build_to, resume) = {
        let c = weak.upgrade().ok_or(WINDOW_GONE)?;
        let st = c.window().ok_or(WINDOW_GONE)?;
        (
            c.scenario(),
            st.config.agent.clone(),
            st.paths.clone(),
            tools::runtime_dir(&st),
            Duration::from_secs(st.config.build.timeout_s),
            c.bridge().resume.borrow().clone(),
        )
    };
    let backend = cfg.backend;
    let timeouts = |b: &Bridge| {
        b.mcp_timeouts
            .get()
            .unwrap_or_else(|| Timeouts::for_build_timeout(build_to))
    };
    let (handle, mcp, mcp_rx, flavor) = if backend == AgentBackend::Api {
        if sc.is_some() {
            return Err("the API backend has no scripted test agent; use the claude or pi backend with a scenario".into());
        }
        let key = gio::spawn_blocking(lemma_agent::keys::lookup)
            .await
            .map_err(|_| "looking up the API key failed")?
            .map(|(k, _)| k)
            .ok_or("No Anthropic API key: set one with \"Set API key…\" in the agent pane")?;
        let c = weak.upgrade().ok_or(WINDOW_GONE)?;
        if c.bridge().generation.get() != gen_id {
            return Ok(());
        }
        let mut mc = lemma_agent::messages::MessagesConfig::new(key);
        mc.timeouts = timeouts(c.bridge());
        mc.key_lookup = Some(|| lemma_agent::keys::lookup().map(|(k, _)| k));
        let h = lemma_agent::messages::spawn(mc).map_err(|e| {
            format!(
                "cannot start {}: {e}",
                backend_name(AgentBackend::Api, &AgentCfg::default())
            )
        })?;
        (h, None, None, AcpFlavor::Claude)
    } else {
        let Resolved(prog, args, env, mcp_bridge, socket, token, flavor) =
            gio::spawn_blocking(move || resolve(sc, &cfg, paths.as_ref(), &rt))
                .await
                .map_err(|_| "finding the agent's programs failed")??;
        let c = weak.upgrade().ok_or(WINDOW_GONE)?;
        if c.bridge().generation.get() != gen_id {
            return Ok(());
        }
        let w = c.window().ok_or(WINDOW_GONE)?;
        let root = root_of(&w);
        let load_session = resume
            .filter(|r| {
                let same = r.1 == root && r.2 == backend;
                if !same {
                    tracing::info!("the agent starts elsewhere: a new conversation");
                }
                same
            })
            .map(|r| r.0);
        let (tx, rx) = async_channel::unbounded();
        let mcp = McpServer::start_with(&socket, token.clone(), tx, timeouts(c.bridge())).map_err(
            |e| {
                format!(
                    "cannot start the editor's tool server at {}: {e}",
                    socket.display()
                )
            },
        )?;
        let ac = AgentConfig {
            program: prog,
            args,
            env,
            cwd: root,
            mcp_bridge,
            mcp_socket: socket,
            mcp_token: token,
            system_prompt_append: if flavor == AcpFlavor::Claude {
                APPEND
            } else {
                GENERIC_APPEND
            }
            .into(),
            raw_log: None,
            flavor,
            load_session,
        };
        let h = match lemma_agent::spawn(ac) {
            Ok(h) => h,
            Err(e) => {
                drop(gio::spawn_blocking(move || mcp.stop()));
                let n = c.window().map_or_else(
                    || "the agent".into(),
                    |s| backend_name(backend, &s.config.agent),
                );
                return Err(format!("cannot start {n}: {e}"));
            }
        };
        (h, Some(mcp), Some(rx), flavor)
    };
    let c = weak.upgrade().ok_or(WINDOW_GONE)?;
    let st = c.window().ok_or(WINDOW_GONE)?;
    c.bridge().install_session(
        (gen_id, root_of(&st), flavor, backend, mcp.is_some()),
        handle.cmd,
        mcp,
    );
    if !c.bridge().hooks_installed.replace(true) {
        st.connect_root_changed(root_changed);
        st.connect_config_changed(|st, file| {
            if file == ConfigFile::Config
                && let Some(c) = st.agent_controller()
                && let Some(s) = c.bridge().session.borrow().as_ref()
                && let Some(m) = &s.mcp
            {
                let d = Duration::from_secs(st.config.build.timeout_s);
                m.set_timeouts(
                    c.bridge()
                        .mcp_timeouts
                        .get()
                        .unwrap_or_else(|| Timeouts::for_build_timeout(d)),
                );
            }
        });
    }
    glib::spawn_future_local(event_pump(weak.clone(), gen_id, handle.events));
    if let Some(rx) = mcp_rx {
        glib::spawn_future_local(tool_pump(weak.clone(), gen_id, rx));
    }
    glib::spawn_future_local(tool_pump(weak.clone(), gen_id, handle.tools));
    Ok(())
}

fn resolve(
    sc: Option<PathBuf>,
    cfg: &AgentCfg,
    paths: Option<&Paths>,
    rt: &Path,
) -> Result<Resolved, String> {
    let flavor = acp_flavor(cfg.backend);
    let (prog, args, env) = match sc {
        Some(sc) => {
            let fake = testmode::fake_agent_binary()
                .ok_or("the test agent lemma-fake-agent was not found next to lemma (build it, or set LEMMA_FAKE_AGENT)")?;
            if !sc.is_file() {
                return Err(format!(
                    "the agent scenario {} does not exist",
                    sc.display()
                ));
            }
            (fake, vec![sc.into_os_string()], Vec::new())
        }
        None => {
            let paths = paths.ok_or_else(|| {
                format!(
                    "the home directory is unknown, so {} cannot be found",
                    backend_name(cfg.backend, cfg)
                )
            })?;
            if cfg.backend == AgentBackend::Claude {
                let tc = install::detect(cfg, paths).map_err(|e| e.to_string())?;
                (
                    tc.node,
                    vec![tc.adapter_js.into_os_string()],
                    vec![("CLAUDE_CODE_EXECUTABLE".into(), tc.claude.into_os_string())],
                )
            } else {
                let cmd =
                    install::detect_agent(cfg, cfg.backend, paths).map_err(|e| e.to_string())?;
                (cmd.program, cmd.args, cmd.env)
            }
        }
    };
    let bridge = testmode::sibling_binary(MCP_BRIDGE)
        .ok_or_else(|| format!("{MCP_BRIDGE} was not found next to lemma"))?;
    tools::create_private_dir(rt)?;
    remove_stale_sockets(rt);
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let sock = rt.join(format!(
        "mcp-{}-{}.sock",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    #[cfg(unix)]
    if sock.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(format!(
            "the socket path {} is too long for a unix socket",
            sock.display()
        ));
    }
    Ok(Resolved(
        prog,
        args,
        env,
        bridge,
        sock,
        glib::uuid_string_random().replace('-', ""),
        flavor,
    ))
}

pub fn handle_event(c: &Rc<AgentController>, event: AgentEvent) {
    let b = c.bridge();
    match &event {
        AgentEvent::Ready {
            session,
            agent,
            modes,
            mode,
            options,
            loadable,
        } => {
            tracing::info!("agent ready: {agent}");
            b.start_timer.clear();
            let (resumed, lost) = match b.resume.take() {
                Some(r) if r.0 == *session => (Some(r), None),
                other => (None, other),
            };
            let mut notice = None;
            if let Some(s) = b.session.borrow_mut().as_mut() {
                s.loadable = loadable.then(|| session.clone());
                s.conversation |= resumed.is_some();
                s.prefs = Prefs::of(mode, options);
                notice = lost.filter(|r| r.1 != s.cwd).map(|r| {
                    format!("The conversation was in {}; the project folder is now {}, so this is a new conversation.", r.1.display(), s.cwd.display())
                });
            }
            if c.state() == AgentState::Starting {
                c.set_state(AgentState::Idle);
            }
            b.resolve_waiters(&Ok(()));
            if let Some(w) = resumed
                .map(|r| r.3)
                .or_else(|| c.window().map(|s| Prefs::configured(&s.config.agent)))
            {
                apply_prefs(c, modes, mode, options, &w);
            }
            arm_idle_stop(c);
            c.emit_event(&event);
            if let Some(n) = notice {
                c.emit_event(&AgentEvent::Notice(n));
            }
            return;
        }
        AgentEvent::ModeChanged(m) => {
            if let Some(s) = b.session.borrow_mut().as_mut() {
                m.clone_into(&mut s.prefs.0);
            }
        }
        AgentEvent::ConfigChanged(o) => {
            if let Some(s) = b.session.borrow_mut().as_mut() {
                s.prefs = Prefs::of(&s.prefs.0, o);
            }
        }
        AgentEvent::Permission { request, .. } => {
            b.pending_permissions.borrow_mut().insert(*request);
            b.idle_timer.clear();
        }
        AgentEvent::PermissionWithdrawn { request } => {
            b.pending_permissions.borrow_mut().remove(request);
            arm_idle_stop(c);
        }
        AgentEvent::TurnEnded(reason) => {
            let stale = b.stale_turn_ends.get();
            if stale > 0 {
                b.stale_turn_ends.set(stale - 1);
                if stale == 1 {
                    release_held(c);
                }
                if b.turn.get().is_some() {
                    return;
                }
            } else {
                b.cancel_timer.clear();
                close_turn(c, *reason);
            }
        }
        AgentEvent::Error(m) if c.state() == AgentState::Starting => fail_start(c, m.clone()),
        AgentEvent::Exited(code) => {
            let st = c.state();
            if !matches!(st, AgentState::Stopped | AgentState::Failed(_)) {
                let tail = code.map_or_else(String::new, |n| format!(" (exit code {n})"));
                if st == AgentState::Starting {
                    fail_start(c, format!("{} exited while starting{tail}", label_of(c)));
                } else {
                    b.teardown();
                    forget_held(c);
                    if close_turn(c, StopReason::Cancelled) {
                        c.emit_event(&AgentEvent::TurnEnded(StopReason::Cancelled));
                    }
                    c.set_state(AgentState::Failed(format!(
                        "{} exited unexpectedly{tail}",
                        label_of(c)
                    )));
                }
            }
        }
        _ => {}
    }
    c.emit_event(&event);
}

fn apply_prefs(
    c: &AgentController,
    modes: &[(String, String)],
    mode: &str,
    opts: &[ConfigOpt],
    w: &Prefs,
) {
    let b = c.bridge();
    if !w.0.is_empty() && mode != w.0 && modes.iter().any(|(id, _)| *id == w.0) {
        b.send(AgentCmd::SetMode(w.0.clone()));
    }
    for (k, val, ids) in [
        ("model", w.1.as_str(), &["model"][..]),
        ("effort", w.2.as_str(), EFFORT_OPTIONS),
    ] {
        if val.is_empty() {
            continue;
        }
        let Some(opt) = ids.iter().find_map(|id| opts.iter().find(|o| o.id == *id)) else {
            tracing::warn!("agent.{k} = {val:?}: the agent has no such option; ignored");
            continue;
        };
        if opt.current != val {
            if opt.values.iter().any(|(v, _)| v == val) {
                b.send(AgentCmd::SetConfig {
                    id: opt.id.clone(),
                    value: val.into(),
                });
            } else {
                tracing::warn!("agent.{k} = {val:?} is not offered by the agent; ignored");
            }
        }
    }
}

pub fn prompt(c: &Rc<AgentController>, blocks: Vec<PromptBlock>, origin: PromptOrigin) {
    let b = c.bridge();
    if c.is_running() || b.preparing.get().is_some() {
        return c.emit_event(&AgentEvent::Error(format!(
            "{} is still working on the previous prompt: wait for it, or stop it first",
            label_of(c)
        )));
    }
    let tok = b.prepare_tokens.get() + 1;
    b.prepare_tokens.set(tok);
    b.preparing.set(Some(tok));
    b.cancel_requested.set(false);
    b.idle_timer.clear();
    let c = c.clone();
    glib::spawn_future_local(async move {
        let res = run_prompt(&c, blocks, origin).await;
        if c.bridge().preparing.get() == Some(tok) {
            c.bridge().preparing.set(None);
        }
        if let Err(m) = res {
            c.emit_event(&AgentEvent::Error(m));
        }
        arm_idle_stop(&c);
    });
}

async fn run_prompt(
    c: &Rc<AgentController>,
    blocks: Vec<PromptBlock>,
    origin: PromptOrigin,
) -> Result<(), String> {
    let b = c.bridge();
    ensure_started(c).await?;
    if b.cancel_requested.get() {
        return Ok(());
    }
    let gen_id = b.generation.get();
    let started = prepare_turn(c, blocks, origin).await;
    if b.generation.get() != gen_id {
        if let Ok((_, _, fb)) = started {
            keep_feedback(c, fb);
        }
        return Ok(());
    }
    let (turn, blocks, fb) = started?;
    if b.open_turn() != Some(turn) {
        keep_feedback(c, fb);
        return Ok(());
    }
    if b.cancel_requested.get() {
        keep_feedback(c, fb);
        end_turn_locally(c, StopReason::Cancelled);
        return Ok(());
    }
    if b.stale_turn_ends.get() > 0 {
        b.held.replace(Some((turn, blocks, fb)));
        let weak = Rc::downgrade(c);
        b.held_timer.arm(HELD_PROMPT_TIMEOUT, move || {
            if let Some(c) = weak.upgrade()
                && c.bridge().held.borrow().as_ref().is_some_and(|h| h.0 == turn)
            {
                stop(&c);
                let (n, secs) = (label_of(&c), HELD_PROMPT_TIMEOUT.as_secs());
                c.emit_event(&AgentEvent::Error(format!(
                    "{n} did not finish stopping the previous request within {secs} seconds, so it was \
                     stopped and your message was not sent. Send it again to start {n} anew."
                )));
            }
        });
        return Ok(());
    }
    send_prompt(c, blocks, fb)
}

async fn prepare_turn(
    c: &Rc<AgentController>,
    blocks: Vec<PromptBlock>,
    origin: PromptOrigin,
) -> Result<HeldPrompt, String> {
    let st = c.window().ok_or(WINDOW_GONE)?;
    let b = c.bridge();
    let turn = c.begin_turn();
    b.turn.set(Some(OpenTurn(turn, false, false, false)));
    b.last_turn_end.set(None);
    b.snapshot_timer.clear();
    c.set_state(AgentState::Running { turn });
    let root = root_of(&st);
    if st.config.agent.save_before_prompt {
        let saves: Vec<_> = st
            .workspace
            .dirty_documents()
            .into_iter()
            .filter(|d| d.path().starts_with(&root))
            .map(|d| (d.path().to_path_buf(), d.save()))
            .collect();
        let mut fail = Vec::new();
        for (p, s) in saves {
            if let Err(e) = s.await {
                fail.push(format!("{}: {e}", review_ui::relative_name(&st, &p)));
            }
        }
        if !fail.is_empty() {
            st.toast(&format!(
                "Could not save before the prompt: {}",
                fail.join(", ")
            ));
        }
    }
    if b.open_turn() != Some(turn) {
        return Err(STOPPED.into());
    }
    let cap = usize::try_from(st.config.agent.snapshot_cap_mib)
        .unwrap_or(usize::MAX / 2)
        .saturating_mul(1 << 20);
    let snap = st
        .workspace
        .turn_snapshot_with(cap, tools::output_dirs(&st))
        .await;
    if b.open_turn() != Some(turn) {
        return Err(STOPPED.into());
    }
    let (mut used, mut docs) = (
        snap.files.values().map(String::len).sum::<usize>(),
        HashMap::new(),
    );
    for d in st.workspace.documents() {
        let p = d.path();
        if !p.starts_with(&root) || !workspace::is_source_file(p) || d.is_dirty() {
            continue;
        }
        let len = d.with_text(str::len);
        if used.saturating_add(len) <= cap {
            used += len;
            docs.insert(p.into(), d.text());
        }
    }
    let snap = Rc::new(snap);
    b.snapshot
        .replace(Some(Snapshot(turn, snap.clone(), Rc::new(docs))));
    watcher::watch_documents(&st);
    history::record_turn(&st, turn, &snap);
    review_ui::on_turn_started(&st, turn);
    c.emit_prompt(&SentPrompt {
        turn,
        origin,
        blocks: blocks.clone(),
    });
    let mut out = Vec::with_capacity(blocks.len() + 2);
    let fb = tools::take_feedback(&st);
    if let Some(f) = &fb {
        out.push(PromptBlock::Text(f.clone()));
    }
    out.extend(blocks);
    if let Some(r) = tools::editor_resource(&st) {
        out.push(r);
    }
    Ok((turn, out, fb))
}

fn close_turn(c: &AgentController, reason: StopReason) -> bool {
    let b = c.bridge();
    let turn = b.turn.take();
    if let Some(t) = turn {
        b.last_turn_end.set(Some(Instant::now()));
        let cell = Rc::downgrade(&b.snapshot);
        let win = c.window().map_or_else(Weak::new, |s| Rc::downgrade(&s));
        b.snapshot_timer
            .arm(b.grace.get().unwrap_or(AFTER_TURN_GRACE), move || {
                if let Some(cell) = cell.upgrade()
                    && cell.borrow().as_ref().is_some_and(|s| s.0 == t.0)
                {
                    cell.replace(None);
                    if let Some(st) = win.upgrade() {
                        watcher::turn_over(&st);
                    }
                }
            });
        if let Some(st) = c.window() {
            review_ui::on_turn_ended(&st, t.0);
            if t.2 {
                history::record_turn_end(&st, t.0);
            }
            if t.2 && t.3 && st.config.build.on_agent_turn_end {
                st.request_build(Reason::AgentTurnEnd);
            }
            if reason != StopReason::Cancelled
                && st.config.agent.notify_on_turn_end
                && !st.window_focused()
            {
                let (title, body) = notification_text(&st, reason);
                let n = gio::Notification::new(&title);
                n.set_body(Some(&body));
                st.send_notification(NOTIFICATION_ID, &n);
            }
        }
        b.pending_permissions.borrow_mut().clear();
    }
    if c.is_running() {
        c.set_state(AgentState::Idle);
    }
    arm_idle_stop(c);
    turn.is_some()
}

fn arm_idle_stop(c: &AgentController) {
    let b = c.bridge();
    b.idle_timer.clear();
    let (Some(after), Some(st)) = (
        can_idle_stop(c).then(|| idle_after(c)).flatten(),
        c.window(),
    ) else {
        return;
    };
    let cfg_b = st.config.agent.backend;
    let ok = b
        .session
        .borrow()
        .as_ref()
        .is_some_and(|s| s.process && (!s.conversation || s.continuable(cfg_b).is_some()));
    if !ok {
        return;
    }
    let (win, gen_id) = (Rc::downgrade(&st), b.generation.get());
    b.idle_timer.arm(after, move || {
        if let Some(c) = win.upgrade().and_then(|s| s.agent_controller().cloned())
            && c.bridge().generation.get() == gen_id
        {
            idle_stop(&c, after);
        }
    });
}

fn idle_stop(c: &AgentController, after: Duration) {
    let Some(st) = c.window() else { return };
    if !can_idle_stop(c) {
        return;
    }
    if idle_after(c) != Some(after) || panel::holds_agent(&st) {
        return arm_idle_stop(c);
    }
    let cfg_b = st.config.agent.backend;
    let Some((cont, conv, cwd, backend, prefs)) = c.bridge().session.borrow().as_ref().map(|s| {
        (
            s.continuable(cfg_b).cloned(),
            s.conversation,
            s.cwd.clone(),
            s.backend,
            s.prefs.clone(),
        )
    }) else {
        return;
    };
    let resume = match cont {
        Some(sid) if conv => Some(Resume(sid, cwd, backend, prefs)),
        None if conv => return,
        _ => None,
    };
    let mins = after.as_secs().div_ceil(60).max(1);
    let idle = if mins == 1 {
        "1 idle minute".into()
    } else {
        format!("{mins} idle minutes")
    };
    let next = if resume.is_some() {
        "; it resumes this conversation with your next message"
    } else if backend == cfg_b {
        "; it starts again with your next message"
    } else {
        ""
    };
    stop(c);
    c.bridge().resume.replace(resume);
    c.emit_event(&AgentEvent::Notice(format!(
        "{} was stopped after {idle} to free memory{next}.",
        agent_label(backend, &st.config.agent)
    )));
}

pub fn cancel(c: &AgentController) {
    let b = c.bridge();
    if let Some((_, _, fb)) = b.held.take() {
        b.held_timer.clear();
        keep_feedback(c, fb);
        return end_turn_locally(c, StopReason::Cancelled);
    }
    if b.preparing.get().is_some() && !b.turn.get().is_some_and(|t| t.1) {
        return b.cancel_requested.set(true);
    }
    let Some(turn) = b.turn.get() else { return };
    if !b.send(AgentCmd::Cancel) {
        return end_turn_locally(c, StopReason::Cancelled);
    }
    let Some(st) = c.window() else { return };
    let win = Rc::downgrade(&st);
    b.cancel_timer
        .arm(b.cancel_grace.get().unwrap_or(CANCEL_GRACE), move || {
            if let Some(c) = win.upgrade().and_then(|s| s.agent_controller().cloned())
                && c.bridge().open_turn() == Some(turn.0)
            {
                if c.bridge().turn.get().is_some_and(|t| t.1) {
                    c.bridge()
                        .stale_turn_ends
                        .set(c.bridge().stale_turn_ends.get() + 1);
                }
                end_turn_locally(&c, StopReason::Cancelled);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[rustfmt::skip]
    fn socket_names_and_stale_cleanup() {
        assert_eq!(socket_pid("mcp-1234-7.sock"), Some(1234));
        for s in ["mcp-1234.sock", "mcp-x-7.sock", "mcp-1234-7.socket", "page-2.png"] { assert_eq!(socket_pid(s), None); }
        #[cfg(unix)]
        {
            use std::os::unix::net::UnixListener;
            let dir = crate::fsutil::private_temp_dir("lemma-sockets-").unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            let mut dead_p = std::process::Command::new("true").spawn().unwrap();
            let dead = dead_p.id(); dead_p.wait().unwrap();
            let mut run = std::process::Command::new("sleep").arg("30").spawn().unwrap();
            let sock = |n: &str| { drop(UnixListener::bind(dir.join(n)).unwrap()); dir.join(n) };
            let (stale, ours, live, other, plain) = (sock(&format!("mcp-{dead}-3.sock")), sock(&format!("mcp-{}-1.sock", std::process::id())), sock(&format!("mcp-{}-5.sock", run.id())), sock("other-1-2.sock"), dir.join(format!("mcp-{dead}-4.sock")));
            std::fs::write(&plain, "").unwrap();
            remove_stale_sockets(&dir);
            let _ = run.kill(); let _ = run.wait();
            assert!(!stale.exists() && live.exists() && ours.exists() && other.exists() && plain.exists());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
