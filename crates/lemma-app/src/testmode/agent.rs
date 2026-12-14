//! `--demo agent`: scripted agent turn with optional `LEMMA_DEMO_*` knobs.

use crate::agent::{AgentState, PromptOrigin, bridge, inline, panel, watcher};
use crate::testmode::wait_until;
use crate::{review_ui, window::WindowState};
use gtk::prelude::{EditableExt as _, TextBufferExt as _, TextViewExt as _, WidgetExt as _};
use lemma_agent::{AgentEvent, PromptBlock, ToolStatus};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub const DEMO_PROMPT: &str = "Please tidy up the introduction and compile the document.";
pub const PROMPT_ENV: &str = "LEMMA_DEMO_PROMPT";
pub const ANSWER_ENV: &str = "LEMMA_DEMO_ANSWER";
pub const CANCEL_ENV: &str = "LEMMA_DEMO_CANCEL_MS";
pub const INLINE_ENV: &str = "LEMMA_DEMO_INLINE";
pub const LINE_ENV: &str = "LEMMA_DEMO_LINE";
pub const RETURN_ENV: &str = "LEMMA_DEMO_RETURN_MS";
pub const REPORT_PREFIX: &str = "agent-demo:";
pub const REAL_ENV: &str = "LEMMA_DEMO_REAL_AGENT";
pub const HANDSHAKE_ENV: &str = "LEMMA_DEMO_HANDSHAKE_ONLY";

fn turn_timeout() -> Duration {
    std::env::var("LEMMA_DEMO_TURN_TIMEOUT_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(120), Duration::from_secs)
}

#[derive(Default)]
struct Knobs {
    prompt: Option<String>,
    answer: Option<char>,
    cancel_after: Option<Duration>,
    inline: Option<String>,
    line: Option<u32>,
    return_after: Option<Duration>,
}

impl Knobs {
    fn from_env() -> Result<Self, String> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let ms = |k: &str| -> Result<Option<Duration>, String> {
            var(k)
                .map(|v| {
                    v.parse()
                        .map(Duration::from_millis)
                        .map_err(|_| format!("{k}={v}: expected milliseconds"))
                })
                .transpose()
        };
        Ok(Self {
            prompt: var(PROMPT_ENV),
            answer: match var(ANSWER_ENV).as_deref() {
                None => None,
                Some(k @ ("y" | "Y" | "n")) => k.chars().next(),
                Some(o) => return Err(format!("{ANSWER_ENV}={o}: expected y, Y or n")),
            },
            cancel_after: ms(CANCEL_ENV)?,
            inline: var(INLINE_ENV),
            line: var(LINE_ENV)
                .map(|v| {
                    v.parse::<u32>()
                        .ok()
                        .filter(|&l| l > 0)
                        .ok_or_else(|| format!("{LINE_ENV}={v}: expected a line number"))
                })
                .transpose()?,
            return_after: ms(RETURN_ENV)?,
        })
    }
}

#[derive(Default)]
struct Seen {
    stop: Option<String>,
    exited: bool,
    chunks: usize,
    tools: usize,
    tool_errors: usize,
    pending: VecDeque<u64>,
    permissions: usize,
    tool_titles: Vec<String>,
    message: String,
    ready: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Waited {
    Ended,
    AtCard,
    Running,
}

fn activate(state: &WindowState, name: &str) {
    gio::prelude::ActionGroupExt::activate_action(&state.window, name, None);
}

pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    let agent = state
        .agent_controller()
        .cloned()
        .ok_or("the window has no agent")?;
    let flag = |k: &str| std::env::var(k).is_ok_and(|v| v == "1");
    let real = agent.scenario().is_none();
    if real && !flag(REAL_ENV) {
        return Err(
            "--demo agent needs --agent-scenario FILE (it never runs the real agent)".into(),
        );
    }
    let knobs = Knobs::from_env()?;

    let seen: Rc<RefCell<Seen>> = Rc::default();
    let sink = seen.clone();
    let id = agent.connect_event(move |ev| {
        let mut s = sink.borrow_mut();
        match ev {
            AgentEvent::Ready {
                agent,
                modes,
                mode,
                options,
                ..
            } => {
                let ms: Vec<&str> = modes.iter().map(|(id, _)| id.as_str()).collect();
                let os: Vec<String> = options
                    .iter()
                    .map(|o| format!("{}={}", o.id, o.current))
                    .collect();
                s.ready = Some(format!(
                    "agent={agent:?} mode={mode} modes={} options={}",
                    ms.join(","),
                    os.join(",")
                ));
            }
            AgentEvent::TurnEnded(r) => {
                s.stop.get_or_insert(format!("{r:?}"));
            }
            AgentEvent::Permission { request, title, .. } => {
                s.permissions += 1;
                s.pending.push_back(*request);
                s.tool_titles.push(format!("permission: {title}"));
            }
            AgentEvent::Exited(_) => s.exited = true,
            AgentEvent::MessageChunk(t) => {
                s.chunks += 1;
                s.message.push_str(t);
            }
            AgentEvent::ToolCall { title, kind, .. } => {
                s.tools += 1;
                s.tool_titles.push(format!("{title} [{kind}]"));
            }
            AgentEvent::ToolUpdate {
                status: Some(ToolStatus::Failed),
                title,
                ..
            } => {
                s.tool_errors += 1;
                s.tool_titles
                    .push(format!("failed: {}", title.as_deref().unwrap_or("?")));
            }
            _ => {}
        }
    });

    if knobs.inline.is_none() {
        panel::focus_prompt(&state);
    }
    if let Err(e) = agent.ensure_started().await {
        agent.disconnect(id);
        return Err(e);
    }
    if real && flag(HANDSHAKE_ENV) {
        let _ = wait_until(Duration::from_secs(10), "the Ready event", || {
            seen.borrow().ready.is_some()
        })
        .await;
        agent.disconnect(id);
        println!(
            "{REPORT_PREFIX} handshake {}",
            seen.borrow().ready.as_deref().unwrap_or("no Ready event")
        );
        return Ok(());
    }

    let (builds, last_build) = (
        Rc::new(Cell::new(0usize)),
        Rc::new(RefCell::new(None::<String>)),
    );
    if let Some(build) = state.build.get() {
        let (b, l) = (builds.clone(), last_build.clone());
        build.connect_finished(move |o| {
            b.set(b.get() + 1);
            *l.borrow_mut() = Some(format!("{:?}", o.status));
        });
    }

    match &knobs.inline {
        Some(inst) => {
            if let Err(e) = send_inline(&state, inst, knobs.line).await {
                agent.disconnect(id);
                return Err(e);
            }
        }
        None => agent.prompt(
            vec![PromptBlock::Text(
                knobs.prompt.clone().unwrap_or_else(|| DEMO_PROMPT.into()),
            )],
            PromptOrigin::Panel,
        ),
    }
    let res = drive_turn(&state, &seen, &knobs, Instant::now()).await;
    agent.disconnect(id);
    let (waited, cancelled_after) = res?;
    if let AgentState::Failed(msg) = agent.state() {
        return Err(msg);
    }
    if waited == Waited::Ended {
        glib::timeout_future(watcher::DEBOUNCE * 2).await;
        wait_until(turn_timeout(), "the file monitor", || {
            watcher::is_idle(&state) && !bridge::late_build_pending(&agent)
        })
        .await?;
    }
    if waited != Waited::Running {
        if let Some(build) = state.build.get() {
            wait_until(turn_timeout(), "the build", || !build.is_busy()).await?;
        }
        glib::timeout_future(Duration::from_millis(100)).await;
        if !review_ui::reviewed_documents(&state.workspace).is_empty() {
            review_ui::goto_next(&state, true);
            glib::timeout_future(Duration::from_millis(100)).await;
            crate::testmode::wait_for_frames(&state.window, 2).await;
        }
    }
    report(
        &state,
        &seen.borrow(),
        waited,
        cancelled_after,
        &builds,
        &last_build,
    );
    if real {
        let s = seen.borrow();
        for t in &s.tool_titles {
            println!("agent-demo-tool: {t}");
        }
        println!(
            "agent-demo-message: {}",
            s.message.replace('\n', " \u{23ce} ")
        );
    }
    Ok(())
}

fn report(
    state: &Rc<WindowState>,
    seen: &Seen,
    waited: Waited,
    cancelled_after: Option<Duration>,
    builds: &Cell<usize>,
    last_build: &RefCell<Option<String>>,
) {
    let cards: Vec<String> = panel::get(state)
        .map(|p| {
            p.flush();
            p.entries()
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| match e {
            panel::Entry::Permission(c) => Some(match c.answer {
                panel::PermissionAnswer::Chosen(o) => o,
                panel::PermissionAnswer::Cancelled => "cancelled".into(),
                panel::PermissionAnswer::Pending => "pending".into(),
            }),
            _ => None,
        })
        .collect();
    let root = state.workspace.root().path().to_owned();
    let rel = |p: &std::path::Path| p.strip_prefix(&root).unwrap_or(p).display().to_string();
    let (mut hunks, mut differ) = (Vec::new(), Vec::new());
    for doc in &review_ui::review_summary(state).docs {
        let n = doc.review.borrow().as_ref().map_or(0, |r| r.hunks().len());
        hunks.push(format!("{}:{n}", rel(doc.path())));
        if std::fs::read(doc.path()).ok().as_deref() != Some(doc.text().as_bytes()) {
            differ.push(rel(doc.path()));
        }
    }
    let list = |xs: &[String]| {
        if xs.is_empty() {
            "-".to_owned()
        } else {
            xs.join(",")
        }
    };
    let view = state.active_editor().map_or_else(
        || "-".to_owned(),
        |ed| {
            let v = ed.view();
            let r = v.visible_rect();
            if r.height() <= 0 {
                return "-".into();
            }
            let a = v.line_at_y(r.y()).0.line() + 1;
            let b = v.line_at_y(r.y() + r.height() - 1).0.line() + 1;
            format!("{}:{a}-{b}", rel(ed.document().path()))
        },
    );
    let stop = match waited {
        Waited::Ended => seen.stop.clone().unwrap_or_default(),
        Waited::AtCard => "permission".into(),
        Waited::Running => "running".into(),
    };
    println!(
        "{REPORT_PREFIX} stop={stop} turn={} chunks={} tools={} tool_errors={} permissions={} \
         cards={} cancelled_ms={} builds={} build={} hunks={} disk={} view={view}",
        state.agent_controller().map_or(0, |a| a.turn_id()),
        seen.chunks,
        seen.tools,
        seen.tool_errors,
        seen.permissions,
        list(&cards),
        cancelled_after.map_or("-".into(), |d| d.as_millis().to_string()),
        builds.get(),
        last_build.borrow().as_deref().unwrap_or("-"),
        list(&hunks),
        if differ.is_empty() {
            "same".into()
        } else {
            differ.join(",")
        },
    );
}

async fn send_inline(
    state: &Rc<WindowState>,
    instruction: &str,
    line: Option<u32>,
) -> Result<(), String> {
    let ed = state
        .active_editor()
        .ok_or("the inline edit needs an open document")?;
    let buf = ed.buffer();
    if let Some(l) = line {
        crate::testmode::wait_for_frames(&state.window, 1).await;
        let idx = i32::try_from(l - 1).map_err(|_| format!("line {l} is too large"))?;
        let iter = buf
            .iter_at_line(idx)
            .ok_or_else(|| format!("the document has no line {}", idx + 1))?;
        buf.place_cursor(&iter);
        ed.view()
            .scroll_to_mark(&buf.get_insert(), 0.0, true, 0.0, 0.3);
        crate::testmode::wait_for_frames(&state.window, 2).await;
    }
    ed.view().grab_focus();
    activate(state, "agent-inline-edit");
    let entry = inline::entry(state).ok_or("Ctrl+K did not open the inline edit")?;
    wait_until(Duration::from_secs(10), "the inline-edit popover", || {
        inline::popover(state).is_some_and(|p| p.is_mapped())
    })
    .await?;
    entry.set_text(instruction);
    inline::submit(state, instruction);
    Ok(())
}

async fn drive_turn(
    state: &Rc<WindowState>,
    seen: &Rc<RefCell<Seen>>,
    knobs: &Knobs,
    sent: Instant,
) -> Result<(Waited, Option<Duration>), String> {
    let deadline = sent + turn_timeout();
    let mut stopped_at: Option<Instant> = None;
    let waited = loop {
        {
            let s = seen.borrow();
            if s.stop.is_some() {
                break Waited::Ended;
            }
            if s.exited {
                return Err("the agent exited".into());
            }
            if knobs.answer.is_none() && knobs.cancel_after.is_none() && !s.pending.is_empty() {
                break Waited::AtCard;
            }
        }
        if let Some(AgentState::Failed(msg)) = state.agent_controller().map(|a| a.state()) {
            return Err(msg);
        }
        if knobs.return_after.is_some_and(|a| sent.elapsed() >= a) {
            break Waited::Running;
        }
        if Instant::now() > deadline {
            return Err("timed out waiting for the agent's turn".into());
        }
        if let Some(a) = knobs.cancel_after
            && stopped_at.is_none()
            && sent.elapsed() >= a
        {
            stopped_at = Some(Instant::now());
            activate(state, "agent-stop");
        }
        if let Some(key) = knobs.answer {
            let req = seen.borrow_mut().pending.pop_front();
            if let Some(req) = req {
                answer_card(state, req, key).await?;
            }
        }
        glib::timeout_future(Duration::from_millis(10)).await;
    };
    Ok((
        waited,
        stopped_at
            .filter(|_| waited == Waited::Ended)
            .map(|t| t.elapsed()),
    ))
}

async fn answer_card(state: &Rc<WindowState>, request: u64, key: char) -> Result<(), String> {
    let p = panel::get(state).ok_or("the window has no agent panel")?;
    wait_until(Duration::from_secs(10), "the permission card", || {
        p.flush();
        !p.permission_buttons(request).is_empty()
    })
    .await?;
    activate(state, "agent-focus");
    let kv =
        gtk::gdk::Key::from_name(key.to_string()).ok_or_else(|| format!("no key for {key:?}"))?;
    let mods = if key.is_ascii_uppercase() {
        gtk::gdk::ModifierType::SHIFT_MASK
    } else {
        gtk::gdk::ModifierType::empty()
    };
    if p.key_pressed(kv, mods) != glib::Propagation::Stop {
        return Err(format!(
            "the panel did not take the key {key:?} for permission request {request}"
        ));
    }
    let ans = p.entries().into_iter().find_map(|e| match e {
        panel::Entry::Permission(c) if c.request == request => Some(c.answer),
        _ => None,
    });
    match ans {
        Some(panel::PermissionAnswer::Chosen(_)) => Ok(()),
        other => Err(format!(
            "permission request {request} was not answered by {key:?}: {other:?}"
        )),
    }
}
