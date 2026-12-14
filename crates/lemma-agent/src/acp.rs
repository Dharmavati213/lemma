//! ACP client (`futures_executor::block_on`, no tokio). All `agent-client-protocol` usage lives here.

use crate::mcp::LineRead;
use crate::{
    AcpFlavor, AgentCmd, AgentConfig, AgentEvent as Ev, AgentHandle, ConfigOpt, EditorRequest,
    PermOption, PromptBlock, RawLog, StopReason, ToolCall, ToolReply, ToolStatus, lock, mcp,
};
use acp::schema::{ProtocolVersion, v1 as s};
use acp::{Agent, Client, ConnectionTo, Error as AcpErr, Lines, Responder};
use agent_client_protocol as acp;
use async_channel::{Receiver as Rx, Sender as Tx};
use serde_json::{Value, json as j};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::{Future, poll_fn};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::ops::ControlFlow;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::panic::AssertUnwindSafe;
use std::pin::{Pin, pin};
use std::process::{ChildStderr, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak, mpsc};
use std::task::{Context, Poll};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) const STDERR_RING_BYTES: usize = 64 * 1024;
pub(crate) const EXIT_GRACE: Duration = Duration::from_millis(300);
pub(crate) const TERM_GRACE: Duration = Duration::from_millis(300);
pub const OFFERED_MODES: &[&str] = &["default", "plan"];
pub const INSTRUCTIONS_TAG: &str = "<lemma_instructions>";
pub(crate) const ELEVATED_MODES: &[&str] = &[
    "acceptEdits",
    "auto",
    "bypassPermissions",
    "agent-full-access",
    "full-access",
    "yolo",
];
const ELEVATING_OPTIONS: &[&str] = &[
    "exit-plan-auto",
    "exit-plan-bypass",
    "exit-plan-accept-edits",
    "exit-plan-clear-auto",
    "exit-plan-clear-bypass",
    "exit-plan-clear-accept-edits",
];
const MAX_FS_IN_FLIGHT: usize = 32;
const DRAIN_WAIT: Duration = Duration::from_millis(300);
const KILL_WAIT: Duration = Duration::from_secs(2);
const JOIN_WAIT: Duration = Duration::from_millis(500);
const MAX_LINE_BYTES: usize = 64 << 20;
const LINES_PER_POLL: usize = 64;
const HEAD_BYTES: usize = 4096;

pub fn is_elevating_option(id: &str) -> bool {
    ELEVATING_OPTIONS.contains(&id) || id.contains("bypass")
}

type Rem = Arc<(Mutex<usize>, Condvar)>;
type Cx = ConnectionTo<Agent>;
type StartErr = Option<String>; // None = died, Some = error message
type PendingPerm = (Responder<s::RequestPermissionResponse>, Vec<String>, Tx<()>);

fn wait_cv<'a, T>(
    cv: &Condvar,
    g: MutexGuard<'a, T>,
    d: Duration,
    p: impl FnMut(&mut T) -> bool,
) -> MutexGuard<'a, T> {
    cv.wait_timeout_while(g, d, p)
        .unwrap_or_else(|e| e.into_inner())
        .0
}

pub(crate) fn spawn(cfg: AgentConfig) -> io::Result<AgentHandle> {
    let socket = cfg
        .mcp_socket
        .to_str()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the MCP socket path is not UTF-8",
            )
        })?
        .to_owned();
    let raw_log = cfg.raw_log.as_deref().map(RawLog::create).transpose()?;
    let ((cmd_tx, cmd_rx), (ev_tx, ev_rx), (tools_tx, tools_rx)) = (
        async_channel::unbounded(),
        async_channel::unbounded(),
        async_channel::unbounded(),
    );
    let fs_tools = (cfg.flavor == AcpFlavor::Generic).then(|| tools_tx.clone());
    let mcp_server = if crate::transport::connect(&cfg.mcp_socket).is_ok() {
        drop(tools_tx);
        None
    } else {
        Some(mcp::McpServer::start(
            &cfg.mcp_socket,
            cfg.mcp_token.clone(),
            tools_tx,
        )?)
    };

    let mut command = Command::new(&cfg.program);
    command.args(&cfg.args);
    if cfg.flavor == AcpFlavor::Claude {
        command.env_remove(crate::keys::ENV_VAR);
    }
    command
        .envs(cfg.env.iter().map(|(k, v)| (k, v)))
        .env_remove("CLAUDECODE")
        .current_dir(&cfg.cwd);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    let spawned = command.process_group(0).spawn();
    #[cfg(windows)]
    let spawned = lemma_core::process::Job::spawn(&mut command);
    let leader = spawned.map_err(|e| {
        if let Some(s) = &mcp_server {
            s.stop();
        }
        io::Error::new(
            e.kind(),
            format!("cannot start {}: {e}", cfg.program.display()),
        )
    })?;
    #[cfg(unix)]
    let mut child = leader;
    #[cfg(windows)]
    let (mut child, job) = leader;
    let (stdin, stdout, stderr) = (
        child.stdin.take().unwrap(),
        child.stdout.take().unwrap(),
        child.stderr.take().unwrap(),
    );
    #[cfg(unix)]
    let leader = {
        let p = child.id() as libc::pid_t;
        drop(child);
        p
    };
    #[cfg(windows)]
    let leader = Leader(child, job);

    let (exit_tx, exit_rx) = async_channel::bounded(2);
    #[cfg(unix)]
    let pid = leader;
    let process = AgentProcess::watch(leader, exit_tx).inspect_err(|_| {
        #[cfg(unix)]
        {
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
            reap(pid);
        }
    })?;

    let (ring, (line_tx, line_rx), (inc_tx, inc_rx), io_rem) = (
        Arc::new(Mutex::new(StderrRing::default())),
        mpsc::channel(),
        async_channel::unbounded(),
        Rem::default(),
    );
    let line_tx = Arc::new(line_tx);
    let (l1, l2, l3, txw, r1) = (
        raw_log.clone(),
        raw_log.clone(),
        raw_log,
        Arc::downgrade(&line_tx),
        ring.clone(),
    );
    let io_threads = vec![
        spawn_io("lemma-agent-out", &io_rem, move || {
            read_stdout(stdout, MAX_LINE_BYTES, &inc_tx, &txw, l1.as_ref())
        })?,
        spawn_io("lemma-agent-in", &io_rem, move || {
            write_stdin(stdin, &line_rx, l2.as_ref())
        })?,
        spawn_io("lemma-agent-err", &io_rem, move || {
            read_stderr(stderr, &r1, l3.as_ref())
        })?,
    ];

    let shared = Arc::new(Shared {
        events: ev_tx,
        exited: process.exited_flag.clone(),
        flavor: cfg.flavor,
        state: Mutex::default(),
    });
    if cfg.flavor == AcpFlavor::Generic && !cfg.system_prompt_append.is_empty() {
        shared.lock().instructions = Some(cfg.system_prompt_append.clone());
    }
    let fs = Arc::new(FsRouter::new(fs_tools, shared.clone()));
    let session = Session {
        cfg,
        socket,
        shared,
        fs,
        cmd_rx,
        exit_rx,
    };
    named("lemma-agent", move || {
        run_agent(
            session, process, io_threads, io_rem, line_tx, inc_rx, ring, mcp_server,
        )
    })?;
    Ok(AgentHandle {
        cmd: cmd_tx,
        events: ev_rx,
        tools: tools_rx,
    })
}

fn named(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.into()).spawn(f)
}

fn spawn_io(
    name: &str,
    rem: &Rem,
    f: impl FnOnce() + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    struct Done(Rem);
    impl Drop for Done {
        fn drop(&mut self) {
            let mut n = lock(&self.0.0);
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.0.1.notify_all();
            }
        }
    }
    *lock(&rem.0) += 1;
    let done = Done(Arc::clone(rem));
    named(name, move || {
        let _d = done;
        f();
    })
}

fn join_all(threads: Vec<JoinHandle<()>>, rem: &Rem, wait: Duration) {
    ret_if!(threads.is_empty());
    let all = *wait_cv(&rem.1, lock(&rem.0), wait, |n| *n > 0) == 0;
    for h in threads {
        if all || h.is_finished() {
            let _ = h.join();
        } else {
            tracing::warn!(
                thread = h.thread().name().unwrap_or("?"),
                "detaching blocked agent I/O thread"
            );
        }
    }
}

enum End {
    Shutdown,
    Died,
    StartFailed(String),
    Failed(String),
    Panicked(String),
}

#[allow(clippy::too_many_arguments)]
fn run_agent(
    session: Session,
    mut process: AgentProcess,
    io_threads: Vec<JoinHandle<()>>,
    io_rem: Rem,
    line_tx: Arc<mpsc::Sender<String>>,
    incoming_rx: Rx<io::Result<String>>,
    stderr_ring: Arc<Mutex<StderrRing>>,
    mcp_server: Option<mcp::McpServer>,
) {
    let (shared, fs) = (session.shared.clone(), session.fs.clone());
    let fut = session.connect(LineSink(Some(line_tx)), incoming_rx);
    let end = match std::panic::catch_unwind(AssertUnwindSafe(|| futures_executor::block_on(fut))) {
        Ok(Ok(e)) => e,
        Ok(Err(e)) => End::Failed(e.to_string()),
        Err(p) => {
            let s = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| p.downcast_ref::<String>().cloned());
            End::Panicked(s.unwrap_or_else(|| "panic".into()))
        }
    };
    let died = lock(&process.shared.0).exited;
    let grace =
        [Duration::ZERO, EXIT_GRACE][matches!(end, End::Shutdown | End::StartFailed(_)) as usize];
    let code = process.terminate(grace);
    if let Some(s) = mcp_server {
        s.stop();
    }
    fs.shutdown();
    join_all(io_threads, &io_rem, JOIN_WAIT);

    let stderr = lock(&stderr_ring).text();
    let mut st = shared.lock();
    let was_ready = std::mem::replace(&mut st.ready, true);
    st.pre_ready.clear();
    st.permissions.clear();
    let mut tail = vec![];
    if st.turn.take().is_some() {
        tail.push(Ev::TurnEnded(StopReason::Cancelled));
    }
    let end = if died && matches!(end, End::Failed(_)) {
        End::Died
    } else {
        end
    };
    match end {
        End::Shutdown => {}
        End::Died if was_ready => {
            if !stderr.is_empty() {
                tracing::warn!("agent exited ({code:?}):\n{stderr}");
            }
        }
        End::Died => {
            let how =
                code.map_or_else(|| "killed by a signal".into(), |c| format!("exit code {c}"));
            let msg = if stderr.is_empty() {
                format!("The agent exited during start-up ({how}) without error output.")
            } else {
                format!("The agent exited during start-up ({how}):\n{stderr}")
            };
            tail.push(Ev::Error(msg));
        }
        End::StartFailed(m) => {
            if !stderr.is_empty() {
                tracing::warn!("agent start-up failed: {m}:\n{stderr}");
            }
            tail.push(Ev::Error(m));
        }
        End::Failed(m) => tail.push(Ev::Error(format!(
            "The connection to the agent failed: {m}"
        ))),
        End::Panicked(m) => tail.push(Ev::Error(format!(
            "The agent connection stopped after an internal error: {m}"
        ))),
    }
    tail.push(Ev::Exited(code));
    for ev in tail {
        let _ = shared.events.try_send(ev);
    }
}

struct Session {
    cfg: AgentConfig,
    socket: String,
    shared: Arc<Shared>,
    fs: Arc<FsRouter>,
    cmd_rx: Rx<AgentCmd>,
    exit_rx: Rx<ProcSignal>,
}
struct Started(s::SessionId, bool, bool, bool); // session_id, can_close, images, loadable

fn acp_err(ctx: &str, e: &AcpErr) -> StartErr {
    ret_if!(acp::is_incoming_transport_closed(e) => None);
    let d = describe(e);
    Some(if ctx.is_empty() {
        d
    } else {
        format!("{ctx}: {d}")
    })
}
fn respond_fs<T: acp::JsonRpcResponse>(resp: Responder<T>, r: Result<T, AcpErr>) {
    let _ = match r {
        Ok(v) => resp.respond(v),
        Err(e) => resp.respond_with_error(e),
    };
}

impl Session {
    async fn connect(
        self,
        sink: LineSink,
        incoming: Rx<io::Result<String>>,
    ) -> Result<End, AcpErr> {
        let (u, p, r, w) = (
            self.shared.clone(),
            self.shared.clone(),
            self.fs.clone(),
            self.fs.clone(),
        );
        let b = Client
            .builder()
            .name("lemma")
            .on_receive_notification(
                async move |n: s::SessionNotification, cx: Cx| {
                    u.on_update(n, &cx);
                    Ok(())
                },
                acp::on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: s::RequestPermissionRequest, resp, cx| {
                    p.on_permission(req, resp, &cx);
                    Ok(())
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: s::ReadTextFileRequest,
                            resp: Responder<s::ReadTextFileResponse>,
                            _| {
                    let er = EditorRequest::ReadText {
                        path: req.path,
                        line: req.line,
                        limit: req.limit,
                    };
                    r.route(&req.session_id, er, move |a| {
                        respond_fs(resp, a.map(s::ReadTextFileResponse::new))
                    });
                    Ok(())
                },
                acp::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: s::WriteTextFileRequest,
                            resp: Responder<s::WriteTextFileResponse>,
                            _| {
                    let er = EditorRequest::WriteText {
                        path: req.path,
                        content: req.content,
                    };
                    w.route(&req.session_id, er, move |a| {
                        respond_fs(resp, a.map(|_| s::WriteTextFileResponse::default()))
                    });
                    Ok(())
                },
                acp::on_receive_request!(),
            );
        let lines = Lines::new(sink, CoopLines(Box::pin(incoming), 0));
        b.connect_with(lines, async move |cx| Ok(self.main(cx).await))
            .await
    }

    async fn main(self, cx: Cx) -> End {
        let (shared, mut queued) = (self.shared.clone(), VecDeque::new());
        let started = {
            let mut st = pin!(self.start(&cx));
            loop {
                match race4(
                    st.as_mut(),
                    self.cmd_rx.recv(),
                    self.exit_rx.recv(),
                    cx.incoming_closed(),
                )
                .await
                {
                    Race::A(Ok(s)) => break s,
                    Race::A(Err(None)) | Race::D(()) => return End::Died,
                    Race::A(Err(Some(m))) => return End::StartFailed(m),
                    Race::B(Ok(AgentCmd::Shutdown) | Err(_)) => return End::Shutdown,
                    Race::B(Ok(cmd)) => queued.push_back(cmd),
                    Race::C(_) => {
                        self.drain(&cx).await;
                        return End::Died;
                    }
                }
            }
        };
        shared.become_ready(&started, &cx);
        let close = || {
            self.shared.cancel_turn(&cx, &started.0);
            if started.1 {
                cx.send_request(s::CloseSessionRequest::new(started.0.clone()))
                    .detach();
            }
            End::Shutdown
        };
        while let Some(cmd) = queued.pop_front() {
            ret_if!(self.command(&cx, &started, cmd).is_break() => close());
        }
        loop {
            match race4(
                self.cmd_rx.recv(),
                self.exit_rx.recv(),
                cx.incoming_closed(),
                std::future::pending::<()>(),
            )
            .await
            {
                Race::A(Ok(cmd)) => ret_if!(self.command(&cx, &started, cmd).is_break() => close()),
                Race::A(Err(_)) => return close(),
                Race::B(_) => {
                    self.drain(&cx).await;
                    return End::Died;
                }
                Race::C(()) | Race::D(()) => return End::Died,
            }
        }
    }

    async fn drain(&self, cx: &Cx) {
        let wait = async { while let Ok(ProcSignal::Exited) = self.exit_rx.recv().await {} };
        race4(
            cx.incoming_closed(),
            wait,
            std::future::pending::<()>(),
            std::future::pending::<()>(),
        )
        .await;
    }

    async fn start(&self, cx: &Cx) -> Result<Started, StartErr> {
        let fs = self.fs.tools.is_some();
        let fs_caps = s::FileSystemCapabilities::new()
            .read_text_file(fs)
            .write_text_file(fs);
        let sess_caps = s::ClientSessionCapabilities::new().notices(s::NoticeCapabilities::new());
        let caps = s::ClientCapabilities::new()
            .fs(fs_caps)
            .terminal(false)
            .session(sess_caps);
        let info = s::Implementation::new("lemma", env!("CARGO_PKG_VERSION")).title("Lemma");
        let req = s::InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(caps)
            .client_info(info);
        let init = cx
            .send_request(req)
            .block_task()
            .await
            .map_err(|e| acp_err("The agent did not initialize", &e))?;
        if init.protocol_version != ProtocolVersion::V1 {
            return Err(Some(format!(
                "The agent speaks ACP version {:?}; Lemma needs version 1.",
                init.protocol_version
            )));
        }
        let agent = init.agent_info.as_ref().map_or_else(
            || "unknown agent".into(),
            |i| format!("{} {}", i.name, i.version),
        );
        let ac = &init.agent_capabilities;
        let (can_close, images, loadable) = (
            ac.session_capabilities.close.is_some(),
            ac.prompt_capabilities.image,
            ac.load_session,
        );
        let (sid, modes) = match self.cfg.load_session.clone() {
            Some(id) if loadable => match self.open_session(cx, &agent, Some(id)).await {
                Ok(o) => o,
                Err(Some(why)) => {
                    self.shared.emit(Ev::Notice(format!("The agent could not resume the conversation ({why}), so this is a new conversation.")));
                    self.open_session(cx, &agent, None).await?
                }
                Err(None) => return Err(None),
            },
            Some(_) => {
                self.shared.emit(Ev::Notice(
                    "The agent cannot resume conversations, so this is a new conversation.".into(),
                ));
                self.open_session(cx, &agent, None).await?
            }
            None => self.open_session(cx, &agent, None).await?,
        };
        let mode = modes
            .as_ref()
            .map(|m| m.current_mode_id.0.to_string())
            .unwrap_or_default();
        if modes.is_some() && !self.cfg.flavor.offers_mode(&mode) {
            let Some(fb) = self.shared.lock().fallback_mode.clone() else {
                let what = ["no mode that Lemma offers", "no \"default\" mode"]
                    [(self.cfg.flavor == AcpFlavor::Claude) as usize];
                return Err(Some(format!(
                    "The agent started in mode \"{mode}\" and offers {what}."
                )));
            };
            let before = self.shared.lock().mode_generation;
            let ctx = format!(
                "The agent started in mode \"{mode}\", which Lemma does not offer, and could not switch to \"{fb}\""
            );
            let req = s::SetSessionModeRequest::new(sid.clone(), fb.clone());
            cx.send_request(req)
                .block_task()
                .await
                .map_err(|e| acp_err(&ctx, &e))?;
            self.shared.set_mode_if_gen(&fb, before, false);
        }
        Ok(Started(sid, can_close, images, loadable))
    }

    async fn open_session(
        &self,
        cx: &Cx,
        agent: &str,
        load_id: Option<String>,
    ) -> Result<(s::SessionId, Option<s::SessionModeState>), StartErr> {
        let env = vec![
            s::EnvVariable::new("LEMMA_MCP_SOCKET", self.socket.clone()),
            s::EnvVariable::new("LEMMA_MCP_TOKEN", self.cfg.mcp_token.clone()),
        ];
        let servers = vec![s::McpServer::Stdio(
            s::McpServerStdio::new("lemma", self.cfg.mcp_bridge.clone()).env(env),
        )];
        let ((tx, rx), sh, ag, meta) = (
            async_channel::bounded(1),
            self.shared.clone(),
            agent.to_owned(),
            session_meta(&self.cfg.system_prompt_append),
        );
        type OpenRes = Result<
            (
                s::SessionId,
                Option<s::SessionModeState>,
                Option<Vec<s::SessionConfigOption>>,
            ),
            AcpErr,
        >;
        let done = move |res: OpenRes| {
            match &res {
                Ok((id, m, o)) => sh.begin_session(&ag, id, m.as_ref(), o.as_deref()),
                Err(_) => {
                    let mut st = sh.lock();
                    st.session = None;
                    st.replaying = false;
                }
            }
            let _ = tx.try_send(res.map(|(id, m, _)| (id, m)));
        };
        let ctx = if let Some(id) = load_id {
            let sid = s::SessionId::new(id);
            {
                let mut st = self.shared.lock();
                st.session = Some(sid.clone());
                st.replaying = true;
            }
            let (sid2, req) = (
                sid.clone(),
                s::LoadSessionRequest::new(sid, self.cfg.cwd.clone())
                    .mcp_servers(servers)
                    .meta(meta),
            );
            cx.prepare_request(req)
                .on_receiving_result(
                    move |res: Result<s::LoadSessionResponse, AcpErr>| async move {
                        done(res.map(|l| (sid2, l.modes, l.config_options)));
                        Ok(())
                    },
                )
                .map_err(|e| acp_err("", &e))?;
            ""
        } else {
            let ctx = "The agent could not start a session";
            let req = s::NewSessionRequest::new(self.cfg.cwd.clone())
                .mcp_servers(servers)
                .meta(meta);
            cx.prepare_request(req)
                .on_receiving_result(
                    move |res: Result<s::NewSessionResponse, AcpErr>| async move {
                        done(res.map(|n| (n.session_id, n.modes, n.config_options)));
                        Ok(())
                    },
                )
                .map_err(|e| acp_err(ctx, &e))?;
            ctx
        };
        rx.recv()
            .await
            .map_err(|_| None)?
            .map_err(|e| acp_err(ctx, &e))
    }

    fn command(&self, cx: &Cx, started: &Started, cmd: AgentCmd) -> ControlFlow<()> {
        let (shared, sid) = (&self.shared, &started.0);
        match cmd {
            AgentCmd::Prompt(blocks) => {
                let seq = {
                    let mut st = shared.lock();
                    if st.turn.is_some() {
                        shared.emit_locked(
                            &mut st,
                            Ev::Error("The agent is still working on the previous prompt.".into()),
                        );
                        return ControlFlow::Continue(());
                    }
                    st.next_turn += 1;
                    let seq = st.next_turn;
                    st.turn = Some((seq, false));
                    seq
                };
                if !started.2 {
                    let files = blocks
                        .iter()
                        .any(|b| matches!(b, PromptBlock::Image { uri, .. } if !uri.is_empty()));
                    let pasted = blocks
                        .iter()
                        .any(|b| matches!(b, PromptBlock::Image { uri, .. } if uri.is_empty()));
                    let note = match (files, pasted) {
                        (true, false) => {
                            "This agent does not accept images: it was given the paths of the attached image files instead."
                        }
                        (false, true) => {
                            "This agent does not accept images: the pasted image was not sent."
                        }
                        (true, true) => {
                            "This agent does not accept images: it was given the paths of the attached image files instead, and the pasted image was not sent."
                        }
                        _ => "",
                    };
                    if !note.is_empty() {
                        shared.emit(Ev::Notice(note.into()));
                    }
                }
                let instr = {
                    let mut st = shared.lock();
                    let t = st.instructions.take();
                    st.carried_instructions = t.clone().map(|x| (seq, x));
                    t
                };
                let mut content = Vec::with_capacity(blocks.len() + usize::from(instr.is_some()));
                if let Some(t) = instr {
                    content.push(s::ContentBlock::Text(s::TextContent::new(format!(
                        "{INSTRUCTIONS_TAG}\n{t}\n</lemma_instructions>"
                    ))));
                }
                content.extend(blocks.into_iter().map(|b| content_block(b, started.2)));
                let (sent, sh) = (
                    cx.send_request(s::PromptRequest::new(sid.clone(), content)),
                    shared.clone(),
                );
                let _ = cx.spawn(async move {
                    sh.finish_turn(seq, sent.block_task().await);
                    Ok(())
                });
            }
            AgentCmd::Cancel => shared.cancel_turn(cx, sid),
            AgentCmd::Permission { request, option_id } => {
                shared.answer_permission(request, option_id)
            }
            AgentCmd::SetMode(mode) => {
                if !self.cfg.flavor.offers_mode(&mode) {
                    shared.emit(Ev::Error(format!(
                        "Lemma does not offer the mode \"{mode}\"."
                    )));
                    return ControlFlow::Continue(());
                }
                let before = shared.lock().mode_generation;
                shared.spawn_set_mode(
                    cx,
                    sid.clone(),
                    mode.clone(),
                    before,
                    format!("Could not switch to mode \"{mode}\""),
                );
            }
            AgentCmd::SetConfig { id, value } => {
                if id == "mode" && !self.cfg.flavor.offers_mode(&value) {
                    shared.emit(Ev::Error(format!(
                        "Lemma does not offer the mode \"{value}\"."
                    )));
                    return ControlFlow::Continue(());
                }
                let val = if shared.lock().boolean_options.contains(&id) {
                    s::SessionConfigOptionValue::boolean(value == "true")
                } else {
                    s::SessionConfigOptionValue::value_id(value.clone())
                };
                let req = s::SetSessionConfigOptionRequest::new(sid.clone(), id.clone(), val);
                let (sent, sh) = (cx.send_request(req), shared.clone());
                let _ = cx.spawn(async move {
                    match sent.block_task().await {
                        Ok(r) => {
                            let mut st = sh.lock();
                            if let Some(m) = sh.apply_config(&mut st, &r.config_options, true) {
                                sh.set_mode_locked(&mut st, &m, true, false);
                            }
                        }
                        Err(e) => {
                            sh.request_failed(&e, &format!("Could not set {id} to \"{value}\""))
                        }
                    }
                    Ok(())
                });
            }
            AgentCmd::Shutdown => return ControlFlow::Break(()),
        }
        ControlFlow::Continue(())
    }
}

fn describe(e: &AcpErr) -> String {
    if e.code == acp::ErrorCode::AuthRequired {
        format!("{e} {}", crate::LOGIN_REQUIRED)
    } else {
        e.to_string()
    }
}

struct FsRouter {
    tools: Option<Tx<ToolCall>>,
    shared: Arc<Shared>,
    shutting_down: Arc<AtomicBool>,
    state: Arc<Mutex<(usize, Vec<JoinHandle<()>>)>>,
    remaining: Rem,
}

impl FsRouter {
    fn new(tools: Option<Tx<ToolCall>>, shared: Arc<Shared>) -> Self {
        Self {
            tools,
            shared,
            shutting_down: Arc::default(),
            state: Arc::default(),
            remaining: Rem::default(),
        }
    }
    fn shutdown(&self) {
        let threads = {
            let mut st = lock(&self.state);
            self.shutting_down.store(true, SeqCst);
            std::mem::take(&mut st.1)
        };
        join_all(threads, &self.remaining, JOIN_WAIT);
    }

    fn route(
        &self,
        session: &s::SessionId,
        req: EditorRequest,
        finish: impl FnOnce(Result<String, AcpErr>) + Send + 'static,
    ) {
        let fs_err = |m: &str| AcpErr::new(-32603, m);
        let tools = some_or!(&self.tools => finish(Err(AcpErr::method_not_found())));
        if self
            .shared
            .lock()
            .session
            .as_ref()
            .is_some_and(|sid| sid != session)
        {
            finish(Err(
                AcpErr::invalid_params().data(j!(format!("unknown session {}", session.0)))
            ));
            return;
        }
        let (done, refused) = {
            let mut st = lock(&self.state);
            let done: Vec<_> = st.1.extract_if(.., |h| h.is_finished()).collect();
            let r = if self.shutting_down.load(SeqCst) {
                Some("the agent session ended")
            } else if st.0 >= MAX_FS_IN_FLIGHT {
                Some("too many file requests at once; wait for the running ones to finish")
            } else {
                st.0 += 1;
                None
            };
            (done, r)
        };
        for h in done {
            let _ = h.join();
        }
        ret_if!(refused.is_some() => finish(Err(fs_err(refused.unwrap()))));

        struct Guard(Arc<Mutex<(usize, Vec<JoinHandle<()>>)>>);
        impl Drop for Guard {
            fn drop(&mut self) {
                let mut s = lock(&self.0);
                s.0 = s.0.saturating_sub(1);
            }
        }
        let (guard, timeout) = (
            Guard(Arc::clone(&self.state)),
            mcp::Timeouts::default().for_request(&req),
        );
        let ((reply, answer), finish) = (
            mpsc::sync_channel::<ToolReply>(1),
            Arc::new(Mutex::new(Some(finish))),
        );
        let (waiter, stop) = (Arc::clone(&finish), Arc::clone(&self.shutting_down));
        let spawned = spawn_fs_waiter(&self.remaining, move || {
            let (_g, dl) = (guard, Instant::now() + timeout);
            let res = match mcp::wait_reply(&answer, dl, || stop.load(SeqCst)) {
                None => Err(fs_err("the agent session ended")),
                Some(Ok(r)) => {
                    let parts: Vec<_> = r
                        .content
                        .iter()
                        .filter_map(|c| match c {
                            crate::ToolContent::Text(t) => Some(t.as_str()),
                            _ => None,
                        })
                        .collect();
                    let t = parts.join("\n\n");
                    if r.is_error { Err(fs_err(&t)) } else { Ok(t) }
                }
                Some(Err(m)) if m == mcp::TIMEOUT_TEXT => Err(fs_err(&format!(
                    "the editor did not answer within {} s",
                    timeout.as_secs()
                ))),
                Some(Err(_)) => Err(fs_err("the editor dropped the request")),
            };
            if let Some(f) = lock(&waiter).take() {
                f(res);
            }
        });
        let handle = match spawned {
            Ok(h) => h,
            Err(e) => {
                if let Some(f) = lock(&finish).take() {
                    f(Err(fs_err(&format!(
                        "the editor cannot take the request now: {e}"
                    ))));
                }
                return;
            }
        };
        {
            let mut st = lock(&self.state);
            if self.shutting_down.load(SeqCst) {
                drop(reply);
                return;
            }
            st.1.push(handle);
        }
        if let Err(e) = tools.try_send(ToolCall {
            call: mcp::next_call_id(),
            req,
            reply,
        }) {
            let content = vec![crate::ToolContent::Text(
                "the editor is not taking requests".into(),
            )];
            let _ = e.into_inner().reply.try_send(ToolReply {
                content,
                is_error: true,
            });
        }
    }
}

fn spawn_fs_waiter(rem: &Rem, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    #[cfg(test)]
    if tests::FAIL_FS_SPAWN.with(std::cell::Cell::get) {
        return Err(io::Error::other("no threads left (test)"));
    }
    spawn_io("lemma-agent-fs", rem, f)
}

fn session_meta(append: &str) -> s::Meta {
    let v = j!({"claudeCode": {"options": {"disallowedTools": ["Edit", "Write", "NotebookEdit"], "allowedTools": ["mcp__lemma__*"]}}, "systemPrompt": {"append": append}});
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

fn content_block(block: PromptBlock, images: bool) -> s::ContentBlock {
    use s::ContentBlock as Cb;
    match block {
        PromptBlock::Text(t) => Cb::Text(s::TextContent::new(t)),
        PromptBlock::Resource { uri, mime, text } => {
            let mut c = s::TextResourceContents::new(text, uri);
            if !mime.is_empty() {
                c = c.mime_type(mime);
            }
            Cb::Resource(s::EmbeddedResource::new(
                s::EmbeddedResourceResource::TextResourceContents(c),
            ))
        }
        PromptBlock::Image { uri, mime, data } if images => {
            let mut img = s::ImageContent::new(mcp::base64(&data), mime);
            if !uri.is_empty() {
                img = img.uri(uri);
            }
            Cb::Image(img)
        }
        PromptBlock::Image { uri, .. } if uri.is_empty() => Cb::Text(s::TextContent::new(
            "[The user pasted an image, but this agent cannot receive images.]",
        )),
        PromptBlock::Image { uri, mime, data } | PromptBlock::Document { uri, mime, data } => {
            let mut l = s::ResourceLink::new(PromptBlock::file_name(&uri), uri);
            if !mime.is_empty() {
                l = l.mime_type(mime);
            }
            Cb::ResourceLink(l.size(i64::try_from(data.len()).ok().filter(|&n| n > 0)))
        }
    }
}

struct Shared {
    events: Tx<Ev>,
    exited: Arc<AtomicBool>,
    flavor: AcpFlavor,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    session: Option<s::SessionId>,
    ready: bool,
    pre_ready: Vec<Ev>,
    turn: Option<(u64, bool)>,
    next_turn: u64,
    permissions: BTreeMap<u64, PendingPerm>,
    next_permission: u64,
    mode: String,
    mode_generation: u64,
    reverting_mode: bool,
    fallback_mode: Option<String>,
    instructions: Option<String>,
    carried_instructions: Option<(u64, String)>,
    replaying: bool,
    options: Vec<ConfigOpt>,
    boolean_options: HashSet<String>,
    agent: String,
    modes: Vec<(String, String)>,
    tool_titles: HashMap<String, String>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }
    fn emit_locked(&self, st: &mut State, ev: Ev) {
        if st.ready {
            let _ = self.events.try_send(ev);
        } else {
            st.pre_ready.push(ev);
        }
    }
    fn emit(&self, ev: Ev) {
        let mut st = self.lock();
        self.emit_locked(&mut st, ev);
    }
    fn dying(&self, e: &AcpErr) -> bool {
        acp::is_incoming_transport_closed(e) || self.exited.load(SeqCst)
    }
    fn request_failed(&self, e: &AcpErr, what: &str) {
        if !self.dying(e) {
            self.emit(Ev::Error(format!("{what}: {}", describe(e))));
        }
    }

    fn cancel_turn(&self, cx: &Cx, sid: &s::SessionId) {
        for (_, (r, _, _)) in std::mem::take(&mut self.lock().permissions) {
            let _ = r.respond(s::RequestPermissionResponse::new(
                s::RequestPermissionOutcome::Cancelled,
            ));
        }
        if self.lock().turn.as_mut().is_some_and(|(_, c)| {
            *c = true;
            true
        }) {
            let _ = cx.send_notification(s::CancelNotification::new(sid.clone()));
        }
    }

    fn spawn_set_mode(
        self: &Arc<Self>,
        cx: &Cx,
        sid: s::SessionId,
        mode: String,
        before: u64,
        ctx: String,
    ) {
        let (sent, sh) = (
            cx.send_request(s::SetSessionModeRequest::new(sid, mode.clone())),
            self.clone(),
        );
        let _ = cx.spawn(async move {
            match sent.block_task().await {
                Ok(_) => sh.set_mode_if_gen(&mode, before, true),
                Err(e) => sh.request_failed(&e, &ctx),
            }
            Ok(())
        });
    }

    fn begin_session(
        &self,
        agent: &str,
        session: &s::SessionId,
        modes: Option<&s::SessionModeState>,
        options: Option<&[s::SessionConfigOption]>,
    ) {
        let mut st = self.lock();
        st.session = Some(session.clone());
        st.replaying = false;
        agent.clone_into(&mut st.agent);
        st.modes.clear();
        if let Some(m) = modes {
            for av in &m.available_modes {
                if self.flavor.offers_mode(&av.id.0) {
                    st.modes.push((av.id.0.to_string(), av.name.clone()));
                }
            }
        }
        st.fallback_mode = fallback_mode(self.flavor, &st.modes);
        st.mode = modes
            .map(|m| m.current_mode_id.0.to_string())
            .unwrap_or_default();
        (st.options, st.boolean_options) =
            convert_options(options.unwrap_or_default(), self.flavor);
    }

    fn become_ready(self: &Arc<Self>, started: &Started, cx: &Cx) {
        let mut st = self.lock();
        let ev = Ev::Ready {
            session: started.0.0.to_string(),
            agent: st.agent.clone(),
            modes: st.modes.clone(),
            mode: st.mode.clone(),
            options: st.options.clone(),
            loadable: started.3,
        };
        let _ = self.events.try_send(ev);
        st.ready = true;
        for ev in std::mem::take(&mut st.pre_ready) {
            if !matches!(ev, Ev::ModeChanged(_) | Ev::ConfigChanged(_)) {
                let _ = self.events.try_send(ev);
            }
        }
        let mode = st.mode.clone();
        self.enforce_offered_mode(&mut st, &mode, cx);
    }

    fn finish_turn(&self, seq: u64, result: Result<s::PromptResponse, AcpErr>) {
        let mut st = self.lock();
        let &(_, cancel_req) = some_or!(st.turn.as_ref().filter(|(s, _)| *s == seq));
        let carried = st
            .carried_instructions
            .take_if(|(c, _)| *c == seq)
            .map(|(_, t)| t);
        let reason = match result {
            Ok(r) => match r.stop_reason {
                s::StopReason::MaxTokens => StopReason::MaxTokens,
                s::StopReason::MaxTurnRequests => StopReason::MaxTurnRequests,
                s::StopReason::Refusal => StopReason::Refusal,
                s::StopReason::Cancelled => StopReason::Cancelled,
                _ => StopReason::EndTurn,
            },
            Err(e) if self.dying(&e) => return,
            Err(_) if cancel_req => StopReason::Cancelled,
            Err(e) => {
                if carried.is_some() {
                    st.instructions = carried;
                }
                self.emit_locked(
                    &mut st,
                    Ev::Error(format!("The agent failed: {}", describe(&e))),
                );
                StopReason::EndTurn
            }
        };
        st.turn = None;
        st.tool_titles.clear();
        self.emit_locked(&mut st, Ev::TurnEnded(reason));
    }

    fn on_permission(
        self: &Arc<Self>,
        req: s::RequestPermissionRequest,
        resp: Responder<s::RequestPermissionResponse>,
        cx: &Cx,
    ) {
        let mut st = self.lock();
        let bad = st
            .session
            .as_ref()
            .is_some_and(|sid| *sid != req.session_id)
            || st.turn.is_some_and(|(_, c)| c);
        if bad {
            let _ = resp.respond(s::RequestPermissionResponse::new(
                s::RequestPermissionOutcome::Cancelled,
            ));
            return;
        }
        let id = st.next_permission;
        st.next_permission += 1;
        let tcid = req.tool_call.tool_call_id.0.as_ref();
        let title = req
            .tool_call
            .fields
            .title
            .clone()
            .or_else(|| st.tool_titles.get(tcid).cloned())
            .unwrap_or_else(|| "The agent asks for permission".into());
        let mut options = vec![];
        for o in &req.options {
            if is_elevating_option(&o.option_id.0) {
                continue;
            }
            let kind = match o.kind {
                s::PermissionOptionKind::AllowOnce => "allow_once",
                s::PermissionOptionKind::AllowAlways => "allow_always",
                s::PermissionOptionKind::RejectOnce => "reject_once",
                s::PermissionOptionKind::RejectAlways => "reject_always",
                _ => "other",
            };
            options.push(PermOption {
                id: o.option_id.0.to_string(),
                name: o.name.clone(),
                kind: kind.into(),
            });
        }
        let (withdrawn, (settled, settled_rx)) =
            (resp.cancellation(), async_channel::bounded::<()>(1));
        let ids = options.iter().map(|o| o.id.clone()).collect();
        st.permissions.insert(id, (resp, ids, settled));
        self.emit_locked(
            &mut st,
            Ev::Permission {
                request: id,
                title,
                options,
            },
        );
        drop(st);
        let sh = self.clone();
        let _ = cx.spawn(async move {
            let r = race4(
                withdrawn.cancelled(),
                settled_rx.recv(),
                std::future::pending::<()>(),
                std::future::pending::<()>(),
            )
            .await;
            if let Race::A(()) = r {
                let mut st = sh.lock();
                if let Some((r, _, _)) = st.permissions.remove(&id) {
                    let _ = r.respond_with_error(AcpErr::request_cancelled());
                    sh.emit_locked(&mut st, Ev::PermissionWithdrawn { request: id });
                }
            }
            Ok(())
        });
    }

    fn answer_permission(&self, request: u64, option_id: Option<String>) {
        let mut st = self.lock();
        let (resp, ids, _) = some_or!(st.permissions.remove(&request));
        let outcome = match option_id {
            Some(id) if ids.contains(&id) => {
                s::RequestPermissionOutcome::Selected(s::SelectedPermissionOutcome::new(id))
            }
            Some(id) => {
                self.emit_locked(&mut st, Ev::Error(format!("\"{id}\" is not one of the offered permission options; the request was cancelled.")));
                s::RequestPermissionOutcome::Cancelled
            }
            None => s::RequestPermissionOutcome::Cancelled,
        };
        let _ = resp.respond(s::RequestPermissionResponse::new(outcome));
    }

    fn set_mode_locked(&self, st: &mut State, mode: &str, emit: bool, force: bool) -> bool {
        ret_if!(st.mode == mode && !force => false);
        mode.clone_into(&mut st.mode);
        if emit && self.flavor.offers_mode(mode) {
            st.reverting_mode = false;
        }
        if let Some(o) = st.options.iter_mut().find(|o| o.id == "mode") {
            mode.clone_into(&mut o.current);
        }
        if emit {
            self.emit_locked(st, Ev::ModeChanged(mode.to_owned()));
        }
        true
    }

    fn set_mode_if_gen(&self, mode: &str, before: u64, emit: bool) {
        let mut st = self.lock();
        if st.mode_generation == before {
            self.set_mode_locked(&mut st, mode, emit, true);
        }
    }

    fn apply_config(
        &self,
        st: &mut State,
        options: &[s::SessionConfigOption],
        force: bool,
    ) -> Option<String> {
        let (opts, bools) = convert_options(options, self.flavor);
        st.boolean_options = bools;
        let cur = opts
            .iter()
            .find(|o| o.id == "mode")
            .map(|o| o.current.clone());
        if force || opts != st.options {
            st.options.clone_from(&opts);
            self.emit_locked(st, Ev::ConfigChanged(opts));
        }
        cur
    }

    fn on_update(self: &Arc<Self>, n: s::SessionNotification, cx: &Cx) {
        use s::SessionUpdate as Su;
        let mut st = self.lock();
        ret_if!(st.session.as_ref().is_some_and(|sid| *sid != n.session_id));
        let replay = matches!(
            n.update,
            Su::UserMessageChunk(_)
                | Su::AgentMessageChunk(_)
                | Su::AgentThoughtChunk(_)
                | Su::ToolCall(_)
                | Su::ToolCallUpdate(_)
                | Su::Plan(_)
        );
        ret_if!(st.replaying && replay);
        let mut mode_upd = None;
        let ev = match n.update {
            Su::AgentMessageChunk(c) => content_text(c.content).map(Ev::MessageChunk),
            Su::AgentThoughtChunk(c) => content_text(c.content).map(Ev::ThoughtChunk),
            Su::ToolCall(tc) => {
                let id = tc.tool_call_id.0.to_string();
                st.tool_titles.insert(id.clone(), tc.title.clone());
                Some(Ev::ToolCall {
                    id,
                    title: tc.title,
                    kind: tool_kind(tc.kind).into(),
                    status: tool_status(tc.status),
                })
            }
            Su::ToolCallUpdate(u) => {
                let id = u.tool_call_id.0.to_string();
                if let Some(t) = &u.fields.title {
                    st.tool_titles.insert(id.clone(), t.clone());
                }
                let status = u.fields.status.map(tool_status);
                (u.fields.title.is_some() || status.is_some()).then_some(Ev::ToolUpdate {
                    id,
                    title: u.fields.title,
                    status,
                })
            }
            Su::Plan(p) => Some(Ev::Plan(
                p.entries
                    .into_iter()
                    .map(|e| {
                        let s = match e.status {
                            s::PlanEntryStatus::InProgress => "in_progress",
                            s::PlanEntryStatus::Completed => "completed",
                            _ => "pending",
                        };
                        (e.content, s.into())
                    })
                    .collect(),
            )),
            Su::AvailableCommandsUpdate(u) => Some(Ev::Commands(
                u.available_commands
                    .into_iter()
                    .map(|c| (c.name, c.description))
                    .collect(),
            )),
            Su::CurrentModeUpdate(u) => {
                mode_upd = Some(u.current_mode_id.0.to_string());
                None
            }
            Su::ConfigOptionUpdate(u) => {
                mode_upd = self.apply_config(&mut st, &u.config_options, false);
                None
            }
            Su::UsageUpdate(u) => Some(Ev::Usage {
                used: u.used,
                size: u.size,
            }),
            Su::Notice(n) => Some(Ev::Notice(match n.description {
                Some(d) if !d.is_empty() => format!("{}: {d}", n.title),
                _ => n.title,
            })),
            _ => None,
        };
        if let Some(ev) = ev {
            self.emit_locked(&mut st, ev);
        }
        if let Some(m) = mode_upd {
            if self.set_mode_locked(&mut st, &m, true, false) {
                st.mode_generation += 1;
            }
            self.enforce_offered_mode(&mut st, &m, cx);
        }
    }

    fn enforce_offered_mode(self: &Arc<Self>, st: &mut State, mode: &str, cx: &Cx) {
        let sid = some_or!(st.session.clone());
        ret_if!(!st.ready || st.reverting_mode || mode.is_empty() || self.flavor.offers_mode(mode));
        st.reverting_mode = true;
        let Some(fb) = st.fallback_mode.clone() else {
            self.emit_locked(st, Ev::Notice(format!("The agent switched to the mode \"{mode}\", which Lemma does not offer, and has no other mode to switch back to.")));
            return;
        };
        self.emit_locked(st, Ev::Notice(format!("The agent switched to the mode \"{mode}\", which Lemma does not offer; switching back to \"{fb}\".")));
        self.spawn_set_mode(
            cx,
            sid,
            fb.clone(),
            st.mode_generation,
            format!("Could not switch the agent back to \"{fb}\""),
        );
    }
}

fn fallback_mode(flavor: AcpFlavor, modes: &[(String, String)]) -> Option<String> {
    let mut ids = modes.iter().map(|(id, _)| id);
    ids.clone()
        .find(|id| *id == "default")
        .or_else(|| ids.next().filter(|_| flavor == AcpFlavor::Generic))
        .cloned()
}

fn convert_options(
    options: &[s::SessionConfigOption],
    flavor: AcpFlavor,
) -> (Vec<ConfigOpt>, HashSet<String>) {
    let (mut out, mut bools) = (vec![], HashSet::new());
    for opt in options {
        let id = opt.id.0.to_string();
        let (current, mut values) = match &opt.kind {
            s::SessionConfigKind::Select(sel) => {
                let mut vals = vec![];
                let mut push = |l: &[s::SessionConfigSelectOption]| {
                    vals.extend(l.iter().map(|o| (o.value.0.to_string(), o.name.clone())))
                };
                match &sel.options {
                    s::SessionConfigSelectOptions::Ungrouped(l) => push(l),
                    s::SessionConfigSelectOptions::Grouped(gs) => {
                        for g in gs {
                            push(&g.options);
                        }
                    }
                    _ => {}
                }
                (sel.current_value.0.to_string(), vals)
            }
            s::SessionConfigKind::Boolean(b) => {
                bools.insert(id.clone());
                (
                    b.current_value.to_string(),
                    vec![("true".into(), "On".into()), ("false".into(), "Off".into())],
                )
            }
            _ => continue,
        };
        if id == "mode" {
            values.retain(|(v, _)| flavor.offers_mode(v));
        }
        out.push(ConfigOpt {
            id,
            name: opt.name.clone(),
            current,
            values,
        });
    }
    (out, bools)
}

fn content_text(b: s::ContentBlock) -> Option<String> {
    use s::ContentBlock as Cb;
    match b {
        Cb::Text(t) => Some(t.text),
        Cb::ResourceLink(l) => Some(format!("[{}]({})", l.title.unwrap_or(l.name), l.uri)),
        Cb::Image(_) => Some("[image]".into()),
        Cb::Audio(_) => Some("[audio]".into()),
        Cb::Resource(r) => match r.resource {
            s::EmbeddedResourceResource::TextResourceContents(t) => Some(t.text),
            s::EmbeddedResourceResource::BlobResourceContents(b) => Some(format!("[{}]", b.uri)),
            _ => None,
        },
        _ => None,
    }
}
fn tool_status(st: s::ToolCallStatus) -> ToolStatus {
    match st {
        s::ToolCallStatus::InProgress => ToolStatus::InProgress,
        s::ToolCallStatus::Completed => ToolStatus::Completed,
        s::ToolCallStatus::Failed => ToolStatus::Failed,
        _ => ToolStatus::Pending,
    }
}
fn tool_kind(k: s::ToolKind) -> &'static str {
    match k {
        s::ToolKind::Read => "read",
        s::ToolKind::Edit => "edit",
        s::ToolKind::Delete => "delete",
        s::ToolKind::Move => "move",
        s::ToolKind::Search => "search",
        s::ToolKind::Execute => "execute",
        s::ToolKind::Think => "think",
        s::ToolKind::Fetch => "fetch",
        s::ToolKind::SwitchMode => "switch_mode",
        _ => "other",
    }
}

enum Race<A, B, C, D> {
    A(A),
    B(B),
    C(C),
    D(D),
}
async fn race4<A: Future, B: Future, C: Future, D: Future>(
    a: A,
    b: B,
    c: C,
    d: D,
) -> Race<A::Output, B::Output, C::Output, D::Output> {
    let (mut a, mut b, mut c, mut d) = (pin!(a), pin!(b), pin!(c), pin!(d));
    poll_fn(|cx| {
        if let Poll::Ready(v) = a.as_mut().poll(cx) {
            return Poll::Ready(Race::A(v));
        }
        if let Poll::Ready(v) = b.as_mut().poll(cx) {
            return Poll::Ready(Race::B(v));
        }
        if let Poll::Ready(v) = c.as_mut().poll(cx) {
            return Poll::Ready(Race::C(v));
        }
        if let Poll::Ready(v) = d.as_mut().poll(cx) {
            return Poll::Ready(Race::D(v));
        }
        Poll::Pending
    })
    .await
}

struct CoopLines(Pin<Box<Rx<io::Result<String>>>>, usize);
impl futures_core::Stream for CoopLines {
    type Item = io::Result<String>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.1 >= LINES_PER_POLL {
            this.1 = 0;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let next = this.0.as_mut().poll_next(cx);
        this.1 = if next.is_ready() { this.1 + 1 } else { 0 };
        next
    }
}

struct LineSink(Option<Arc<mpsc::Sender<String>>>);
impl LineSink {
    fn closed() -> io::Error {
        io::Error::new(io::ErrorKind::BrokenPipe, "the agent's stdin is closed")
    }
}
impl futures_sink::Sink<String> for LineSink {
    type Error = io::Error;
    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.0.as_ref().map(|_| ()).ok_or_else(Self::closed))
    }
    fn start_send(self: Pin<&mut Self>, line: String) -> io::Result<()> {
        self.0
            .as_ref()
            .ok_or_else(Self::closed)?
            .send(line)
            .map_err(|_| Self::closed())
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0 = None;
        Poll::Ready(Ok(()))
    }
}

struct LineHead<R>(R, Vec<u8>);
impl<R: BufRead> Read for LineHead<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.0.read(out)
    }
}
impl<R: BufRead> BufRead for LineHead<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.0.fill_buf()
    }
    fn consume(&mut self, amt: usize) {
        let room = HEAD_BYTES.saturating_sub(self.1.len()).min(amt);
        if room > 0
            && let Ok(b) = self.0.fill_buf()
        {
            self.1.extend_from_slice(&b[..room.min(b.len())]);
        }
        self.0.consume(amt);
    }
}

fn read_stdout(
    stdout: impl Read,
    max_line: usize,
    incoming: &Tx<io::Result<String>>,
    to_agent: &Weak<mpsc::Sender<String>>,
    log: Option<&RawLog>,
) {
    let (mut reader, mut buf) = (
        LineHead(BufReader::with_capacity(64 * 1024, stdout), vec![]),
        vec![],
    );
    loop {
        reader.1.clear();
        match mcp::read_line_capped(&mut reader, &mut buf, max_line) {
            Ok(LineRead::Eof) => return,
            Ok(LineRead::TooLong) => {
                if let Some(l) = log {
                    l.line("<<", &format!("(a message over {max_line} bytes, dropped)"));
                }
                if let Some(id) = request_id(&reader.1)
                    && let Some(tx) = to_agent.upgrade()
                {
                    let msg = format!("Invalid Request: message longer than {max_line} bytes");
                    let _ = tx.send(
                        j!({"jsonrpc": "2.0", "id": id, "error": {"code": -32600, "message": msg}})
                            .to_string(),
                    );
                }
                buf = vec![];
            }
            Ok(LineRead::Line) => {
                while buf.last() == Some(&b'\r') {
                    buf.pop();
                }
                let line = String::from_utf8(std::mem::take(&mut buf))
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                if line.trim().is_empty() {
                    continue;
                }
                if let Some(l) = log {
                    l.line("<<", &line);
                }
                ret_if!(incoming.send_blocking(Ok(line)).is_err());
            }
            Err(e) => {
                let _ = incoming.send_blocking(Err(e));
                return;
            }
        }
    }
}

fn request_id(head: &[u8]) -> Option<Value> {
    use serde::de::{IgnoredAny, MapAccess, Visitor};
    struct Visit<'a>(&'a mut Option<Value>, &'a mut bool);
    impl<'de> Visitor<'de> for Visit<'_> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("JSON-RPC")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(k) = map.next_key::<String>()? {
                match k.as_str() {
                    "id" => *self.0 = Some(map.next_value()?),
                    "method" => {
                        map.next_value::<String>()?;
                        *self.1 = true;
                    }
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(())
        }
    }
    let (mut id, mut method) = (None, false);
    let _ = serde::Deserializer::deserialize_map(
        &mut serde_json::Deserializer::from_slice(head),
        Visit(&mut id, &mut method),
    );
    id.filter(|v| method && (v.is_number() || v.is_string()))
}

fn write_stdin(stdin: ChildStdin, lines: &mpsc::Receiver<String>, log: Option<&RawLog>) {
    let mut out = BufWriter::new(stdin);
    for line in lines {
        if let Some(l) = log {
            l.line(">>", &line);
        }
        ret_if!(writeln!(out, "{line}").and_then(|()| out.flush()).is_err());
    }
}

fn read_stderr(mut stderr: ChildStderr, ring: &Mutex<StderrRing>, log: Option<&RawLog>) {
    let (mut buf, mut partial) = ([0u8; 8192], vec![]);
    loop {
        let n = match stderr.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        lock(ring).push(&buf[..n]);
        partial.extend_from_slice(&buf[..n]);
        while let Some(pos) = partial.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = partial.drain(..=pos).collect();
            if let Some(l) = log {
                l.line("!!", String::from_utf8_lossy(&line).trim_end());
            }
        }
        if partial.len() > STDERR_RING_BYTES {
            partial.clear();
        }
    }
    if !partial.is_empty()
        && let Some(l) = log
    {
        l.line("!!", String::from_utf8_lossy(&partial).trim_end());
    }
}

#[derive(Default)]
struct StderrRing(VecDeque<u8>, bool);
impl StderrRing {
    fn push(&mut self, mut data: &[u8]) {
        if data.len() > STDERR_RING_BYTES {
            self.1 = true;
            data = &data[data.len() - STDERR_RING_BYTES..];
        }
        let over = (self.0.len() + data.len()).saturating_sub(STDERR_RING_BYTES);
        if over > 0 {
            self.1 = true;
            self.0.drain(..over);
        }
        self.0.extend(data);
    }
    fn text(&mut self) -> String {
        let text = String::from_utf8_lossy(self.0.make_contiguous());
        let t = text.trim_end();
        if t.is_empty() {
            String::new()
        } else if self.1 {
            format!("…\n{t}")
        } else {
            t.into()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcSignal {
    Exited,
    Deadline,
}
#[cfg(unix)]
type Pid = libc::pid_t;
#[cfg(windows)]
type Pid = u32;
#[cfg(unix)]
type Leader = Pid;
#[cfg(windows)]
struct Leader(std::process::Child, lemma_core::process::Job);
#[cfg(windows)]
const KILLED_EXIT_CODE: u32 = 1;
#[derive(Default)]
struct ProcState {
    exited: bool,
    exit_code: Option<i32>,
    reap_allowed: bool,
    reaped: bool,
}

struct AgentProcess {
    pid: Pid,
    #[cfg(windows)]
    job: Arc<lemma_core::process::Job>,
    shared: Arc<(Mutex<ProcState>, Condvar)>,
    exited_flag: Arc<AtomicBool>,
    waiter: Option<JoinHandle<()>>,
}

impl AgentProcess {
    fn watch(leader: Leader, exit_tx: Tx<ProcSignal>) -> io::Result<Self> {
        #[cfg(unix)]
        let pid = leader;
        #[cfg(windows)]
        let (pid, job, mut child) = (leader.0.id(), Arc::new(leader.1), leader.0);
        let (shared, exited_flag) = (
            Arc::<(Mutex<ProcState>, Condvar)>::default(),
            Arc::new(AtomicBool::new(false)),
        );
        let (sh, flag) = (shared.clone(), exited_flag.clone());
        let waiter = named("lemma-agent-wait", move || {
            #[cfg(unix)]
            lemma_core::process::wait_pid_no_reap(pid as u32);
            #[cfg(windows)]
            let code = child.wait().ok().and_then(|s| s.code());
            flag.store(true, SeqCst);
            {
                let mut st = lock(&sh.0);
                st.exited = true;
                #[cfg(windows)]
                {
                    st.exit_code = code;
                }
                sh.1.notify_all();
            }
            let _ = exit_tx.try_send(ProcSignal::Exited);
            let mut st = wait_cv(&sh.1, lock(&sh.0), DRAIN_WAIT, |s| !s.reap_allowed);
            let _ = exit_tx.try_send(ProcSignal::Deadline);
            drop(exit_tx);
            while !st.reap_allowed {
                st = sh.1.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            #[cfg(unix)]
            {
                st.exit_code = reap(pid);
            }
            #[cfg(windows)]
            drop(child);
            st.reaped = true;
            sh.1.notify_all();
        })?;
        Ok(Self {
            pid,
            #[cfg(windows)]
            job,
            shared,
            exited_flag,
            waiter: Some(waiter),
        })
    }

    fn wait_exit(&self, timeout: Duration) -> bool {
        wait_cv(&self.shared.1, lock(&self.shared.0), timeout, |s| !s.exited).exited
    }
    fn sig(&self, kill: bool) {
        #[cfg(unix)]
        if !lock(&self.shared.0).reaped {
            unsafe {
                libc::killpg(self.pid, if kill { libc::SIGKILL } else { libc::SIGTERM });
            }
        }
        #[cfg(windows)]
        let _ = (kill, self.job.terminate(KILLED_EXIT_CODE));
    }

    fn terminate(&mut self, grace: Duration) -> Option<i32> {
        let mut killed = false;
        let term_dl = if !self.wait_exit(grace) {
            self.sig(false);
            let dl = Instant::now() + TERM_GRACE;
            if !self.wait_exit(TERM_GRACE) {
                self.sig(true);
                killed = true;
                self.wait_exit(KILL_WAIT);
            }
            dl
        } else {
            #[cfg(unix)]
            self.sig(false);
            #[cfg(windows)]
            if self.job.has_processes() {
                self.sig(true);
                killed = true;
            }
            Instant::now() + TERM_GRACE
        };
        let (reaped, code) = {
            let mut st = lock(&self.shared.0);
            st.reap_allowed = true;
            self.shared.1.notify_all();
            let st = wait_cv(&self.shared.1, st, KILL_WAIT, |s| !s.reaped);
            (st.reaped, st.exit_code)
        };
        if !reaped {
            drop(self.waiter.take());
            return code;
        }
        if let Some(w) = self.waiter.take() {
            let _ = w.join();
        }
        #[cfg(unix)]
        if !killed && group_has_members(self.pid) {
            while group_has_members(self.pid) && Instant::now() < term_dl {
                thread::sleep(Duration::from_millis(10));
            }
            if group_has_members(self.pid) {
                unsafe {
                    libc::kill(-self.pid, libc::SIGKILL);
                }
            }
        }
        #[cfg(windows)]
        if !killed && self.job.has_processes() {
            self.sig(true);
        }
        code
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        if self.waiter.is_some() {
            self.sig(true);
            let mut st = lock(&self.shared.0);
            st.reap_allowed = true;
            self.shared.1.notify_all();
        }
    }
}

#[cfg(unix)]
fn reap(pid: libc::pid_t) -> Option<i32> {
    loop {
        let mut status = 0;
        if unsafe { libc::waitpid(pid, &raw mut status, 0) } >= 0 {
            return libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
        }
        ret_if!(io::Error::last_os_error().kind() != io::ErrorKind::Interrupted => None);
    }
}

#[cfg(unix)]
fn group_has_members(pgid: libc::pid_t) -> bool {
    pgid > 0
        && (unsafe { libc::kill(-pgid, 0) == 0 }
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! { pub(super) static FAIL_FS_SPAWN: Cell<bool> = const { Cell::new(false) }; }

    fn fs_router(tools: Tx<ToolCall>) -> FsRouter {
        let sh = Shared {
            events: async_channel::unbounded().0,
            exited: Arc::default(),
            flavor: AcpFlavor::Generic,
            state: Mutex::default(),
        };
        FsRouter::new(Some(tools), Arc::new(sh))
    }
    fn rd_req() -> EditorRequest {
        EditorRequest::ReadText {
            path: "/p/main.tex".into(),
            line: None,
            limit: None,
        }
    }
    fn route_read(r: &FsRouter) -> Result<String, AcpErr> {
        let (tx, rx) = mpsc::channel();
        r.route(&s::SessionId::new("s"), rd_req(), move |a| {
            let _ = tx.send(a);
        });
        rx.recv_timeout(Duration::from_secs(10)).expect("answered")
    }

    #[test]
    fn fs_router_errors_cap_and_shutdown() {
        let (tools, calls) = async_channel::unbounded();
        let router = fs_router(tools);
        FAIL_FS_SPAWN.with(|f| f.set(true));
        let e = route_read(&router).unwrap_err();
        FAIL_FS_SPAWN.with(|f| f.set(false));
        assert!(e.message.contains("cannot take the request") && calls.try_recv().is_err());
        let ed = thread::spawn(move || {
            let r = ToolReply {
                content: vec![crate::ToolContent::Text("text".into())],
                is_error: false,
            };
            let _ = calls.recv_blocking().unwrap().reply.send(r);
        });
        assert_eq!(route_read(&router).unwrap(), "text");
        ed.join().unwrap();
        assert!(
            route_read(&router)
                .unwrap_err()
                .message
                .contains("not taking requests")
        );
        router.shutdown();

        let (tools, calls) = async_channel::unbounded();
        let router = fs_router(tools);
        let mut rxs = vec![];
        for _ in 0..MAX_FS_IN_FLIGHT {
            let (tx, rx) = mpsc::channel();
            router.route(&s::SessionId::new("s"), rd_req(), move |a| {
                let _ = tx.send(a);
            });
            rxs.push(rx);
        }
        let held: Vec<_> = (0..MAX_FS_IN_FLIGHT)
            .map(|_| calls.recv_blocking().unwrap())
            .collect();
        let over = route_read(&router).unwrap_err();
        assert!(over.message.contains("too many file requests") && calls.try_recv().is_err());
        let t0 = Instant::now();
        router.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(1));
        for rx in rxs {
            assert!(
                rx.recv_timeout(Duration::from_secs(1))
                    .unwrap()
                    .unwrap_err()
                    .message
                    .contains("session ended")
            );
        }
        drop(held);
    }

    #[test]
    fn stderr_ring_options_content_and_transport() {
        let mut ring = StderrRing::default();
        ring.push(b"first line\n");
        assert_eq!(ring.text(), "first line");
        ring.push(&vec![b'x'; STDERR_RING_BYTES]);
        ring.push(b"\nlast line\n");
        let t = ring.text();
        assert!(
            t.starts_with("…\n")
                && t.ends_with("x\nlast line")
                && ring.0.len() == STDERR_RING_BYTES
        );
        let mut huge = StderrRing::default();
        huge.push(&vec![b'y'; 3 * STDERR_RING_BYTES]);
        assert!(huge.0.len() == STDERR_RING_BYTES && huge.1);

        let raw = j!([
            {"id": "mode", "name": "Mode", "type": "select", "currentValue": "default", "options": [{"value": "default", "name": "Manual"}, {"value": "acceptEdits", "name": "Accept edits"}, {"value": "plan", "name": "Plan"}, {"value": "bypassPermissions", "name": "Bypass"}]},
            {"id": "model", "name": "Model", "type": "select", "currentValue": "opus", "options": [{"group": "g", "name": "Claude", "options": [{"value": "opus", "name": "Opus"}, {"value": "haiku", "name": "Haiku"}]}]},
            {"id": "fast", "name": "Fast mode", "type": "boolean", "currentValue": false}
        ]);
        let opts: Vec<s::SessionConfigOption> = serde_json::from_value(raw).unwrap();
        let (c, b) = convert_options(&opts, AcpFlavor::Claude);
        assert_eq!(
            c[0].values,
            [
                ("default".into(), "Manual".into()),
                ("plan".into(), "Plan".into())
            ]
        );
        assert!(
            c[1].values.len() == 2
                && c[1].current == "opus"
                && c[2].current == "false"
                && b.contains("fast")
        );

        let graw = j!([{"id": "mode", "name": "Mode", "type": "select", "currentValue": "agent", "options": [{"value": "read-only", "name": "Read-only"}, {"value": "workspace-write", "name": "Workspace access"}, {"value": "agent", "name": "Auto review"}, {"value": "agent-full-access", "name": "Full access"}]}]);
        let gopts: Vec<s::SessionConfigOption> = serde_json::from_value(graw).unwrap();
        let gvals: Vec<_> = convert_options(&gopts, AcpFlavor::Generic)
            .0
            .remove(0)
            .values
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        assert_eq!(gvals, ["read-only", "workspace-write", "agent"]);
        for m in ["default", "plan", "autoEdit", "read-only", "agent", "build"] {
            assert!(AcpFlavor::Generic.offers_mode(m));
        }
        for m in [
            "",
            "yolo",
            "bypassPermissions",
            "agent-full-access",
            "acceptEdits",
        ] {
            assert!(!AcpFlavor::Generic.offers_mode(m));
        }
        assert!(!AcpFlavor::Claude.offers_mode("agent"));
        let mk = |ids: &[&str]| {
            ids.iter()
                .map(|i| ((*i).to_owned(), String::new()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            fallback_mode(AcpFlavor::Generic, &mk(&["read-only", "agent"])).as_deref(),
            Some("read-only")
        );
        assert_eq!(
            fallback_mode(AcpFlavor::Generic, &mk(&["autoEdit", "default"])).as_deref(),
            Some("default")
        );
        assert_eq!(fallback_mode(AcpFlavor::Claude, &mk(&["plan"])), None);
        assert_eq!(fallback_mode(AcpFlavor::Generic, &[]), None);

        let img = |u: &str| PromptBlock::Image {
            uri: u.into(),
            mime: "image/png".into(),
            data: b"PNG".to_vec(),
        };
        let doc = |u: &str, m: &str, n| PromptBlock::Document {
            uri: u.into(),
            mime: m.into(),
            data: vec![0; n],
        };
        let res = PromptBlock::Resource {
            uri: "file:///p/main.tex".into(),
            mime: "text/x-tex".into(),
            text: "x".into(),
        };
        let chk =
            |b, im, want| assert_eq!(serde_json::to_value(content_block(b, im)).unwrap(), want);
        chk(
            PromptBlock::Text("hi".into()),
            true,
            j!({"type": "text", "text": "hi"}),
        );
        chk(
            res,
            true,
            j!({"type": "resource", "resource": {"uri": "file:///p/main.tex", "mimeType": "text/x-tex", "text": "x"}}),
        );
        chk(
            img("file:///p/fig%201.png"),
            true,
            j!({"type": "image", "data": "UE5H", "mimeType": "image/png", "uri": "file:///p/fig%201.png"}),
        );
        chk(
            img(""),
            true,
            j!({"type": "image", "data": "UE5H", "mimeType": "image/png"}),
        );
        chk(
            img("file:///p/fig%201.png"),
            false,
            j!({"type": "resource_link", "name": "fig 1.png", "uri": "file:///p/fig%201.png", "mimeType": "image/png", "size": 3}),
        );
        chk(
            doc("file:///p/paper.pdf", "application/pdf", 10),
            true,
            j!({"type": "resource_link", "name": "paper.pdf", "uri": "file:///p/paper.pdf", "mimeType": "application/pdf", "size": 10}),
        );
        chk(
            doc("file:///p/huge.log", "text/plain", 0),
            true,
            j!({"type": "resource_link", "name": "huge.log", "uri": "file:///p/huge.log", "mimeType": "text/plain"}),
        );
        assert_eq!(
            serde_json::to_value(content_block(img(""), false)).unwrap()["type"],
            "text"
        );
        assert_eq!(
            Value::Object(session_meta("APPEND")),
            j!({"claudeCode": {"options": {"disallowedTools": ["Edit", "Write", "NotebookEdit"], "allowedTools": ["mcp__lemma__*"]}}, "systemPrompt": {"append": "APPEND"}})
        );

        struct W(std::sync::atomic::AtomicUsize);
        impl std::task::Wake for W {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, SeqCst);
            }
        }
        let (total, (tx, rx)) = (2 * LINES_PER_POLL + 10, async_channel::unbounded());
        for i in 0..total {
            tx.send_blocking(Ok(i.to_string())).unwrap();
        }
        drop(tx);
        let (mut lines, wakes) = (CoopLines(Box::pin(rx), 0), Arc::new(W(0.into())));
        let waker = std::task::Waker::from(wakes.clone());
        let (mut cx, mut got, mut pauses) = (Context::from_waker(&waker), vec![], vec![]);
        loop {
            match futures_core::Stream::poll_next(Pin::new(&mut lines), &mut cx) {
                Poll::Ready(Some(Ok(l))) => got.push(l),
                Poll::Ready(None) => break,
                Poll::Pending => pauses.push(got.len()),
                Poll::Ready(Some(Err(e))) => panic!("{e}"),
            }
        }
        assert!(
            got.len() == total
                && pauses == [LINES_PER_POLL, 2 * LINES_PER_POLL]
                && wakes.0.load(SeqCst) == 2
        );

        let ((inc_tx, inc_rx), (to_tx, to_rx)) = (async_channel::unbounded(), mpsc::channel());
        let data = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"x\",\"params\":{{\"big\":\"{}\"}}}}\n{{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"y\"}}\n",
            "a".repeat(200)
        );
        let tx_arc = Arc::new(to_tx);
        read_stdout(
            io::Cursor::new(data),
            100,
            &inc_tx,
            &Arc::downgrade(&tx_arc),
            None,
        );
        assert_eq!(
            inc_rx.try_recv().unwrap().unwrap(),
            "{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"y\"}"
        );
        let err: Value = serde_json::from_str(&to_rx.try_recv().unwrap()).unwrap();
        assert!(err["id"] == j!(7) && err["error"]["code"] == j!(-32600));
    }
}
