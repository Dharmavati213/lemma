//! Anthropic Messages API backend (blocking `ureq` + rustls, no tokio), exposing [`AgentHandle`].

use crate::keys::ApiKey;
use crate::{
    AgentCmd, AgentEvent as Ev, AgentHandle, ConfigOpt, PromptBlock, RawLog, StopReason, ToolCall,
    ToolContent, ToolReply, ToolStatus, Usd, mcp,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json as j};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const BASE_URL_ENV: &str = "LEMMA_ANTHROPIC_BASE_URL";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
pub const MAX_TOKENS: u32 = 64_000;
pub const MAX_RETRIES: u32 = 3;
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);
pub const MAX_REQUESTS_PER_TURN: u32 = 200;
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
pub const DEFAULT_EFFORT: &str = "high";
pub const TOOL_PREFIX: &str = "mcp__lemma__";
pub const AGENT_NAME: &str = "Anthropic API";
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

pub const SYSTEM_PROMPT: &str = "You are working inside Lemma, a LaTeX editor, on the user's \
LaTeX project. The user reviews every change you make as red/green hunks. Make ALL file changes \
with mcp__lemma__edit or mcp__lemma__write. mcp__lemma__read_file returns the live editor buffer, \
including unsaved changes; paths are relative to the project root. Build with mcp__lemma__compile \
and read errors with mcp__lemma__get_diagnostics. Tool results may contain a <review_feedback> \
block listing hunks the user accepted, rejected or modified; do not re-apply rejected changes \
unless asked. Follow the project's existing macros and style.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prices {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Model {
    pub id: &'static str,
    pub name: &'static str,
    pub effort: bool,
    pub adaptive_thinking: bool,
    pub fallbacks: bool,
    pub context: u64,
    pub prices: Prices,
}
const fn m(id: &'static str, name: &'static str, r: bool, context: u64, p: [f64; 4]) -> Model {
    let prices = Prices {
        input: p[0],
        output: p[1],
        cache_read: p[2],
        cache_write: p[3],
    };
    Model {
        id,
        name,
        effort: r,
        adaptive_thinking: r,
        fallbacks: r,
        context,
        prices,
    }
}
pub const MODELS: &[Model] = &[
    m(
        "claude-opus-5-5",
        "Opus 5.5",
        true,
        1_000_000,
        [4.0, 20.0, 0.20, 5.0],
    ),
    m(
        "claude-sonnet-5-5",
        "Sonnet 5.5",
        true,
        1_000_000,
        [2.0, 10.0, 0.10, 2.5],
    ),
    m(
        "claude-haiku-4-5",
        "Haiku 4.5",
        false,
        200_000,
        [1.0, 5.0, 0.10, 1.25],
    ),
];
pub const EFFORTS: &[(&str, &str)] = &[
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra high"),
    ("max", "Max"),
];
pub fn model(id: &str) -> Option<&'static Model> {
    MODELS.iter().find(|m| m.id == id)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}
impl Tokens {
    pub fn cost(&self, p: &Prices) -> Usd {
        #[allow(clippy::cast_precision_loss)]
        let m = (self.input as f64 * p.input
            + self.output as f64 * p.output
            + self.cache_read as f64 * p.cache_read
            + self.cache_write as f64 * p.cache_write)
            .round();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Usd(m.max(0.0) as u64)
    }
    fn merge(&mut self, u: &UsageFields) {
        self.input = u.input_tokens.unwrap_or(self.input);
        self.output = u.output_tokens.unwrap_or(self.output);
        self.cache_read = u.cache_read_input_tokens.unwrap_or(self.cache_read);
        self.cache_write = u.cache_creation_input_tokens.unwrap_or(self.cache_write);
    }
}

#[derive(Clone, Debug)]
pub struct MessagesConfig {
    pub api_key: ApiKey,
    pub model: String,
    pub effort: String,
    pub system_prompt: String,
    pub base_url: Option<String>,
    pub timeouts: mcp::Timeouts,
    pub retry_base: Duration,
    pub raw_log: Option<PathBuf>,
    pub idle_timeout: Duration,
    pub key_lookup: Option<fn() -> Option<ApiKey>>,
}
impl MessagesConfig {
    pub fn new(api_key: ApiKey) -> Self {
        Self {
            api_key,
            model: DEFAULT_MODEL.into(),
            effort: DEFAULT_EFFORT.into(),
            system_prompt: SYSTEM_PROMPT.into(),
            base_url: None,
            timeouts: mcp::Timeouts::default(),
            retry_base: Duration::from_secs(1),
            raw_log: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            key_lookup: None,
        }
    }
    pub fn url(&self) -> String {
        let env = || std::env::var(BASE_URL_ENV).ok().filter(|b| !b.is_empty());
        let base = self
            .base_url
            .clone()
            .or_else(env)
            .unwrap_or_else(|| DEFAULT_BASE_URL.into());
        format!("{}/v1/messages", base.trim_end_matches('/'))
    }
}

pub fn tool_schemas() -> Value {
    static CACHE: OnceLock<Value> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut out = vec![];
        for t in mcp::tool_definitions().as_array().into_iter().flatten() {
            let name = t["name"].as_str().unwrap_or_default();
            out.push(j!({"name": format!("{TOOL_PREFIX}{name}"), "description": t["description"], "input_schema": t["inputSchema"], "eager_input_streaming": true}));
        }
        Value::Array(out)
    }).clone()
}

#[derive(Serialize)]
struct TypeTag {
    r#type: &'static str,
}
#[derive(Serialize)]
struct ThinkingCfg {
    r#type: &'static str,
    display: &'static str,
}
#[derive(Serialize)]
struct OutputCfg<'a> {
    effort: &'a str,
}
/// Fixed field order for byte-stable prompt caching.
#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    cache_control: TypeTag,
    system: &'a str,
    tools: &'a Value,
    tool_choice: TypeTag,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingCfg>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputCfg<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallbacks: Option<&'static str>,
    messages: &'a [Value],
}

pub fn request_body(
    model_id: &str,
    effort: &str,
    system: &str,
    tools: &Value,
    messages: &[Value],
) -> Vec<u8> {
    let info = model(model_id);
    let th = ThinkingCfg {
        r#type: "adaptive",
        display: "summarized",
    };
    let body = Body {
        model: model_id,
        max_tokens: MAX_TOKENS,
        stream: true,
        cache_control: TypeTag {
            r#type: "ephemeral",
        },
        system,
        tools,
        tool_choice: TypeTag { r#type: "auto" },
        thinking: info.is_some_and(|m| m.adaptive_thinking).then_some(th),
        output_config: info
            .is_some_and(|m| m.effort)
            .then_some(OutputCfg { effort }),
        fallbacks: info.is_some_and(|m| m.fallbacks).then_some("default"),
        messages,
    };
    serde_json::to_vec(&body).unwrap_or_default()
}

#[derive(Default, Deserialize)]
struct UsageFields {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}
#[derive(Default, Deserialize)]
struct StopDetails {
    category: Option<String>,
    explanation: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct MsgStart {
    model: String,
    usage: UsageFields,
}
#[derive(Default, Deserialize)]
struct MsgDelta {
    stop_reason: Option<String>,
    stop_details: Option<StopDetails>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct ApiErr {
    #[serde(rename = "type")]
    kind: String,
    message: String,
    details: Value,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SseDelta {
    TextDelta {
        text: Option<String>,
    },
    ThinkingDelta {
        thinking: Option<String>,
    },
    SignatureDelta {
        signature: Option<String>,
    },
    InputJsonDelta {
        partial_json: Option<String>,
    },
    CitationsDelta {
        citation: Option<Value>,
    },
    #[serde(other)]
    Other,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SseEvent {
    MessageStart {
        #[serde(default)]
        message: MsgStart,
    },
    ContentBlockStart {
        index: Option<u64>,
        #[serde(default)]
        content_block: Value,
    },
    ContentBlockDelta {
        #[serde(default)]
        index: u64,
        delta: SseDelta,
    },
    ContentBlockStop {
        #[serde(default)]
        index: u64,
    },
    MessageDelta {
        #[serde(default)]
        delta: MsgDelta,
        #[serde(default)]
        usage: UsageFields,
    },
    MessageStop,
    Error {
        #[serde(default)]
        error: ApiErr,
    },
    #[serde(other)]
    Other,
}

pub fn spawn(mut cfg: MessagesConfig) -> io::Result<AgentHandle> {
    let log = cfg.raw_log.as_deref().map(RawLog::create).transpose()?;
    let ((cmd_tx, cmd_rx), (events, events_rx), (tools, tools_rx)) = (
        async_channel::unbounded(),
        async_channel::unbounded(),
        async_channel::unbounded(),
    );
    let (inbox_tx, inbox) = mpsc::channel();
    let (frx, ftx) = (cmd_rx.clone(), inbox_tx.clone());
    thread::Builder::new()
        .name("lemma-api-cmd".into())
        .spawn(move || {
            while let Ok(cmd) = frx.recv_blocking() {
                ret_if!(ftx.send(Input::Cmd(cmd)).is_err());
            }
            let _ = ftx.send(Input::Closed);
        })?;
    let mut notes = vec![];
    if model(&cfg.model).is_none() {
        if !cfg.model.is_empty() {
            notes.push(format!(
                "Unknown model \"{}\"; using {DEFAULT_MODEL}.",
                cfg.model
            ));
        }
        cfg.model = DEFAULT_MODEL.into();
    }
    if !EFFORTS.iter().any(|(e, _)| *e == cfg.effort) {
        cfg.effort = DEFAULT_EFFORT.into();
    }
    let http: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .user_agent(format!("lemma/{}", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(600)))
        .timeout_recv_body(Some(Duration::from_secs(3600)))
        .build()
        .into();
    let (url, model, effort) = (cfg.url(), cfg.model.clone(), cfg.effort.clone());
    let agent = Agent {
        cfg,
        url,
        http,
        inbox,
        inbox_tx,
        events,
        tools,
        tool_defs: tool_schemas(),
        history: vec![],
        model,
        effort,
        next_req: 0,
        stop: false,
        log,
        served_by: None,
    };
    thread::Builder::new()
        .name("lemma-api".into())
        .spawn(move || agent.run(&cmd_rx, notes))?;
    Ok(AgentHandle {
        cmd: cmd_tx,
        events: events_rx,
        tools: tools_rx,
    })
}

enum Input {
    Cmd(AgentCmd),
    Closed,
    Http(u64, HttpEvent),
    Reply(u64, Option<ToolReply>),
}
enum HttpEvent {
    Status(u16, Option<Duration>, Option<bool>, String),
    Sse(String, String),
    Failed(String),
    Eof,
}
enum Fail {
    Stop(bool),
    Fatal(String),
    Auth(String),
    Retry(String, Option<Duration>),
}
struct Block(Value, String, Option<String>);
type ToolUse = (String, String, Result<Value, String>);

#[derive(Default)]
struct Response {
    blocks: BTreeMap<u64, Block>,
    model: String,
    tokens: Tokens,
    stop_reason: Option<String>,
    stop_details: StopDetails,
    shown: bool,
    done: bool,
}
struct Agent {
    cfg: MessagesConfig,
    url: String,
    http: ureq::Agent,
    inbox: mpsc::Receiver<Input>,
    inbox_tx: mpsc::Sender<Input>,
    events: async_channel::Sender<Ev>,
    tools: async_channel::Sender<ToolCall>,
    tool_defs: Value,
    history: Vec<Value>,
    model: String,
    effort: String,
    next_req: u64,
    stop: bool,
    log: Option<RawLog>,
    served_by: Option<String>,
}

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

impl Agent {
    fn run(mut self, cmd_rx: &async_channel::Receiver<AgentCmd>, notes: Vec<String>) {
        let session = format!(
            "api-{}-{}",
            std::process::id(),
            NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
        );
        self.emit(Ev::Ready {
            session,
            agent: AGENT_NAME.into(),
            modes: vec![],
            mode: String::new(),
            options: self.options(),
            loadable: false,
        });
        for note in notes {
            self.note(note);
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            while !self.stop {
                match self.inbox.recv() {
                    Ok(Input::Cmd(AgentCmd::Prompt(blocks))) => {
                        let start = self.history.len();
                        self.history
                            .push(j!({"role": "user", "content": user_content(blocks)}));
                        let reason = self.turn(start);
                        self.emit(Ev::TurnEnded(reason));
                    }
                    Ok(Input::Cmd(AgentCmd::Shutdown) | Input::Closed) | Err(_) => self.stop = true,
                    Ok(Input::Cmd(cmd)) => {
                        let _ = self.turn_cmd(cmd);
                    }
                    Ok(_) => {}
                }
            }
        }));
        if res.is_err() {
            self.err("internal error in the API backend");
        }
        cmd_rx.close();
        self.tools.close();
        self.emit(Ev::Exited(Some(0)));
        self.events.close();
    }

    fn emit(&self, ev: Ev) {
        let _ = self.events.try_send(ev);
    }
    fn err(&self, m: impl Into<String>) {
        self.emit(Ev::Error(m.into()));
    }
    fn note(&self, m: impl Into<String>) {
        self.emit(Ev::Notice(m.into()));
    }
    fn tool_st(&self, id: &str, st: ToolStatus) {
        self.emit(Ev::ToolUpdate {
            id: id.into(),
            title: None,
            status: Some(st),
        });
    }
    fn fail_cards(&self, ids: &[String]) {
        for id in ids {
            self.tool_st(id, ToolStatus::Failed);
        }
    }

    fn options(&self) -> Vec<ConfigOpt> {
        let mv = MODELS
            .iter()
            .map(|m| (m.id.into(), m.name.into()))
            .collect();
        let mut opts = vec![ConfigOpt {
            id: "model".into(),
            name: "Model".into(),
            current: self.model.clone(),
            values: mv,
        }];
        if model(&self.model).is_some_and(|m| m.effort) {
            let ev = EFFORTS
                .iter()
                .map(|(v, n)| ((*v).into(), (*n).into()))
                .collect();
            opts.push(ConfigOpt {
                id: "effort".into(),
                name: "Effort".into(),
                current: self.effort.clone(),
                values: ev,
            });
        }
        opts
    }

    fn turn_cmd(&mut self, cmd: AgentCmd) -> Option<bool> {
        match cmd {
            AgentCmd::Prompt(_) => {
                self.err("A prompt is already running; wait for it or cancel it.")
            }
            AgentCmd::Cancel => return Some(false),
            AgentCmd::Shutdown => return Some(true),
            AgentCmd::Permission { .. } => {}
            AgentCmd::SetMode(m) => {
                self.err(format!("The API backend has no modes (asked for \"{m}\")."))
            }
            AgentCmd::SetConfig { id, value } => {
                match id.as_str() {
                    "model" if model(&value).is_some() => self.model = value,
                    "effort"
                        if model(&self.model).is_some_and(|m| m.effort)
                            && EFFORTS.iter().any(|(e, _)| *e == value) =>
                    {
                        self.effort = value
                    }
                    "model" | "effort" => {
                        self.err(format!(
                            "The {id} \"{value}\" is not offered for {}.",
                            self.model
                        ));
                        return None;
                    }
                    _ => {
                        self.err(format!("Unknown option \"{id}\"."));
                        return None;
                    }
                }
                self.emit(Ev::ConfigChanged(self.options()));
            }
        }
        None
    }

    fn poll_input(&mut self, dl: Instant) -> Result<Option<Input>, bool> {
        loop {
            match self
                .inbox
                .recv_timeout(dl.saturating_duration_since(Instant::now()))
            {
                Ok(Input::Cmd(c)) => {
                    if let Some(s) = self.turn_cmd(c) {
                        return Err(s);
                    }
                }
                Ok(Input::Closed) => return Err(true),
                Ok(inp) => return Ok(Some(inp)),
                Err(_) => return Ok(None),
            }
        }
    }

    fn turn(&mut self, start: usize) -> StopReason {
        for _ in 0..MAX_REQUESTS_PER_TURN {
            let resp = match self.request() {
                Ok(r) => r,
                Err(Fail::Stop(shut)) => {
                    self.stop |= shut;
                    return StopReason::Cancelled;
                }
                Err(Fail::Fatal(m) | Fail::Auth(m) | Fail::Retry(m, _)) => {
                    self.err(self.cfg.api_key.redact(&m));
                    self.history.truncate(start);
                    return StopReason::EndTurn;
                }
            };
            let info = model(&resp.model)
                .or_else(|| model(&self.model))
                .unwrap_or(&MODELS[0]);
            let t = resp.tokens;
            self.emit(Ev::Usage {
                used: t.input + t.cache_read + t.cache_write,
                size: info.context,
            });
            self.emit(Ev::Cost {
                input: t.input,
                output: t.output,
                cache_read: t.cache_read,
                cache_write: t.cache_write,
                usd_estimate: t.cost(&info.prices),
            });
            let announced = tool_use_ids(&resp.blocks);
            let sr = resp.stop_reason.as_deref().unwrap_or_default();
            if sr == "refusal" {
                self.note(refusal_notice(&resp.stop_details));
                self.fail_cards(&announced);
                if self.history.len() == start + 1 {
                    self.history.truncate(start);
                }
                return StopReason::Refusal;
            }
            let (echo, uses) = assistant_echo(&resp.blocks);
            if !echo.is_empty() {
                self.history
                    .push(j!({"role": "assistant", "content": echo}));
            }
            let dropped: Vec<_> = announced
                .into_iter()
                .filter(|id| !uses.iter().any(|u| u.0 == *id))
                .collect();
            self.fail_cards(&dropped);
            if sr == "tool_use" && !uses.is_empty() {
                let (results, stop) = self.run_tools(&uses);
                self.history.push(j!({"role": "user", "content": results}));
                if let Some(shut) = stop {
                    self.stop |= shut;
                    return StopReason::Cancelled;
                }
                continue;
            }
            if !uses.is_empty() {
                let why = format!("not run: the response ended with stop_reason \"{sr}\"");
                let mut res = Vec::with_capacity(uses.len());
                for u in &uses {
                    self.tool_st(&u.0, ToolStatus::Failed);
                    res.push(err_res(&u.0, &why));
                }
                self.history.push(j!({"role": "user", "content": res}));
            }
            return match sr {
                "max_tokens" | "model_context_window_exceeded" => StopReason::MaxTokens,
                _ => StopReason::EndTurn,
            };
        }
        self.note(format!(
            "Stopped after {MAX_REQUESTS_PER_TURN} requests in one turn."
        ));
        StopReason::MaxTurnRequests
    }

    fn run_tools(&mut self, uses: &[ToolUse]) -> (Vec<Value>, Option<bool>) {
        let (mut results, mut stop) = (Vec::with_capacity(uses.len()), None);
        for (id, name, input) in uses {
            let mut fail = |this: &Self, text: String| {
                results.push(err_res(id, &text));
                this.tool_st(id, ToolStatus::Failed);
            };
            if stop.is_some() {
                fail(self, "not run: the user cancelled the turn".into());
                continue;
            }
            let req = match input {
                Err(raw) => {
                    fail(self, j!({"INVALID_JSON": raw}).to_string());
                    continue;
                }
                Ok(inp) => name.strip_prefix(TOOL_PREFIX).map_or_else(
                    || Err(format!("unknown tool \"{name}\"")),
                    |n| mcp::parse_tool_call(n, inp),
                ),
            };
            let req = match req {
                Ok(r) => r,
                Err(err) => {
                    let raw = input.as_ref().map(Value::to_string).unwrap_or_default();
                    fail(self, j!({"INVALID_JSON": raw, "error": err}).to_string());
                    continue;
                }
            };
            self.tool_st(id, ToolStatus::InProgress);
            match self.call_tool(req) {
                Ok(reply) => {
                    results.push(tool_result(id, &reply));
                    self.tool_st(
                        id,
                        [ToolStatus::Completed, ToolStatus::Failed][reply.is_error as usize],
                    );
                }
                Err(shut) => {
                    stop = Some(shut);
                    fail(self, "cancelled by the user before the editor answered; the change may still have been applied".into());
                }
            }
        }
        (results, stop)
    }

    fn call_tool(&mut self, req: crate::EditorRequest) -> Result<ToolReply, bool> {
        let dl = Instant::now() + self.cfg.timeouts.for_request(&req);
        let ((reply, rx), call) = (mpsc::sync_channel(1), mcp::next_call_id());
        let closed = "the editor is not accepting tool calls (the agent is stopping)";
        ret_if!(self.tools.try_send(ToolCall { call, req, reply }).is_err() => Ok(text_reply(closed, true)));
        let tx = self.inbox_tx.clone();
        let sp = thread::Builder::new()
            .name("lemma-api-tool".into())
            .spawn(move || {
                let _ = tx.send(Input::Reply(call, rx.recv().ok()));
            });
        if let Err(e) = sp {
            return Ok(text_reply(
                &format!("cannot wait for tool reply: {e}"),
                true,
            ));
        }
        loop {
            match self.poll_input(dl)? {
                Some(Input::Reply(c, r)) if c == call => {
                    return Ok(r.unwrap_or_else(|| {
                        text_reply("the editor dropped the request without answering", true)
                    }));
                }
                Some(_) => {}
                None => return Ok(text_reply(mcp::TIMEOUT_TEXT, true)),
            }
        }
    }

    fn request(&mut self) -> Result<Response, Fail> {
        let body = request_body(
            &self.model,
            &self.effort,
            &self.cfg.system_prompt,
            &self.tool_defs,
            &self.history,
        );
        let fallbacks = model(&self.model).is_some_and(|m| m.fallbacks);
        let (mut retries, mut new_key) = (0, false);
        loop {
            match self.attempt(&body, fallbacks) {
                Ok(r) => return Ok(r),
                Err(Fail::Auth(msg)) => {
                    if !new_key
                        && let Some(k) = self.cfg.key_lookup.and_then(|f| f())
                        && k != self.cfg.api_key
                    {
                        (self.cfg.api_key, new_key) = (k, true);
                        continue;
                    }
                    return Err(Fail::Fatal(msg));
                }
                Err(Fail::Retry(msg, after)) => {
                    ret_if!(retries >= MAX_RETRIES => Err(Fail::Fatal(format!("{msg} (gave up after {MAX_RETRIES} retries)"))));
                    retries += 1;
                    let backoff = self.cfg.retry_base.saturating_mul(1 << (retries - 1));
                    let wait = after.unwrap_or(backoff).min(MAX_RETRY_WAIT);
                    let rmsg = self.cfg.api_key.redact(&msg);
                    self.note(format!(
                        "{rmsg}; retrying in {:.1} s ({retries}/{MAX_RETRIES}).",
                        wait.as_secs_f64()
                    ));
                    let dl = Instant::now() + wait;
                    while Instant::now() < dl {
                        self.poll_input(dl).map_err(Fail::Stop)?;
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn attempt(&mut self, body: &[u8], fallbacks: bool) -> Result<Response, Fail> {
        self.next_req += 1;
        let (id, cancel) = (self.next_req, Arc::new(AtomicBool::new(false)));
        tracing::debug!(
            "api: request {id} ({} bytes, {} messages) to {}",
            body.len(),
            self.history.len(),
            self.url
        );
        if let Some(log) = &self.log {
            log.line(">", &String::from_utf8_lossy(body));
        }
        let (http, url, key, body) = (
            self.http.clone(),
            self.url.clone(),
            self.cfg.api_key.clone(),
            body.to_vec(),
        );
        let (c2, inbox, log) = (Arc::clone(&cancel), self.inbox_tx.clone(), self.log.clone());
        thread::Builder::new()
            .name("lemma-api-http".into())
            .spawn(move || run_http(http, url, key, fallbacks, body, id, c2, inbox, log))
            .map_err(|e| Fail::Fatal(format!("cannot start the HTTP thread: {e}")))?;
        let (mut resp, idle) = (Response::default(), self.cfg.idle_timeout);
        let mut dl = Instant::now() + idle;
        let outcome = loop {
            let input = match self.poll_input(dl) {
                Ok(Some(i)) => i,
                Ok(None) => {
                    break Err(broken(
                        &resp,
                        &format!("no data from the API for {:.0} s", idle.as_secs_f64()),
                    ));
                }
                Err(shut) => break Err(Fail::Stop(shut)),
            };
            let Input::Http(r, ev) = input else { continue };
            if r != id {
                continue;
            }
            dl = Instant::now() + idle;
            match ev {
                HttpEvent::Status(c, ra, sr, m) => break Err(classify_status(c, ra, sr, &m)),
                HttpEvent::Failed(e) => break Err(broken(&resp, &e)),
                HttpEvent::Eof => break Err(broken(&resp, "the response ended early")),
                HttpEvent::Sse(event, data) => {
                    if let Err(e) = self.on_sse(&mut resp, &event, &data) {
                        break Err(e);
                    }
                    if resp.done {
                        break Ok(());
                    }
                }
            }
        };
        if let Err(e) = outcome {
            cancel.store(true, Ordering::SeqCst);
            self.fail_cards(&tool_use_ids(&resp.blocks));
            return Err(e);
        }
        Ok(resp)
    }

    fn emit_chunk(&self, r: &mut Response, text: String, thought: bool) {
        if !text.is_empty() {
            r.shown = true;
            self.emit(if thought {
                Ev::ThoughtChunk(text)
            } else {
                Ev::MessageChunk(text)
            });
        }
    }

    fn on_sse(&mut self, r: &mut Response, event: &str, data: &str) -> Result<(), Fail> {
        ret_if!(event == "ping" => Ok(()));
        let ev: SseEvent = serde_json::from_str(data).map_err(|e| {
            Fail::Fatal(format!("the API sent an unreadable \"{event}\" event: {e}"))
        })?;
        match ev {
            SseEvent::MessageStart { message } => {
                r.model = message.model;
                r.tokens.merge(&message.usage);
                if !r.model.is_empty() && r.model != self.model {
                    if self.served_by.as_deref() != Some(r.model.as_str()) {
                        self.note(format!("Served by {} (asked for {}).", r.model, self.model));
                        self.served_by = Some(r.model.clone());
                    }
                } else {
                    self.served_by = None;
                }
            }
            SseEvent::ContentBlockStart {
                index,
                content_block: b,
            } => {
                let idx = index.unwrap_or(r.blocks.len() as u64);
                match b["type"].as_str().unwrap_or_default() {
                    "tool_use" => {
                        r.shown = true;
                        let (id, title) = (
                            b["id"].as_str().unwrap_or_default().into(),
                            b["name"].as_str().unwrap_or_default().into(),
                        );
                        self.emit(Ev::ToolCall {
                            id,
                            title,
                            kind: "other".into(),
                            status: ToolStatus::Pending,
                        });
                    }
                    k @ ("text" | "thinking") => {
                        if let Some(t) = b[k].as_str() {
                            self.emit_chunk(r, t.into(), k == "thinking");
                        }
                    }
                    "fallback" => {
                        let (f, t) = (
                            b["from"]["model"].as_str().unwrap_or("?"),
                            b["to"]["model"].as_str().unwrap_or("?"),
                        );
                        self.note(format!(
                            "{f} declined part of this response; {t} continues it."
                        ));
                    }
                    _ => {}
                }
                r.blocks.insert(idx, Block(b, String::new(), None));
            }
            SseEvent::ContentBlockDelta { index, delta } => {
                let b = some_or!(r.blocks.get_mut(&index) => Ok(()));
                match delta {
                    SseDelta::TextDelta { text: Some(t) } => {
                        append(&mut b.0, "text", &t);
                        self.emit_chunk(r, t, false);
                    }
                    SseDelta::ThinkingDelta { thinking: Some(t) } => {
                        append(&mut b.0, "thinking", &t);
                        self.emit_chunk(r, t, true);
                    }
                    SseDelta::SignatureDelta { signature: Some(s) } => {
                        append(&mut b.0, "signature", &s)
                    }
                    SseDelta::InputJsonDelta {
                        partial_json: Some(s),
                    } => b.1.push_str(&s),
                    SseDelta::CitationsDelta { citation: Some(c) } => {
                        match b.0.get_mut("citations").and_then(Value::as_array_mut) {
                            Some(l) => l.push(c),
                            None => b.0["citations"] = Value::Array(vec![c]),
                        }
                    }
                    _ => {}
                }
            }
            SseEvent::ContentBlockStop { index } => {
                if let Some(b) = r.blocks.get_mut(&index)
                    && b.0["type"] == "tool_use"
                {
                    finish_tool_input(b);
                }
            }
            SseEvent::MessageDelta { delta, usage } => {
                if let Some(s) = delta.stop_reason {
                    r.stop_reason = Some(s);
                }
                if let Some(d) = delta.stop_details {
                    r.stop_details = d;
                }
                r.tokens.merge(&usage);
            }
            SseEvent::MessageStop => {
                for b in r.blocks.values_mut() {
                    if b.0["type"] == "tool_use" && !b.1.is_empty() {
                        finish_tool_input(b);
                    }
                }
                r.done = true;
            }
            SseEvent::Error { error } => {
                let kind = if error.kind.is_empty() {
                    "error"
                } else {
                    &error.kind
                };
                let msg = format!("API error ({kind}): {}", error.message);
                let retry = !r.shown
                    && matches!(kind, "overloaded_error" | "api_error" | "rate_limit_error");
                return Err(if retry {
                    Fail::Retry(msg, None)
                } else {
                    Fail::Fatal(msg)
                });
            }
            SseEvent::Other => {}
        }
        Ok(())
    }
}

fn tool_use_ids(blocks: &BTreeMap<u64, Block>) -> Vec<String> {
    blocks
        .values()
        .filter(|b| b.0["type"] == "tool_use")
        .filter_map(|b| b.0["id"].as_str().map(str::to_owned))
        .collect()
}
fn broken(r: &Response, err: &str) -> Fail {
    if r.shown {
        Fail::Fatal(format!(
            "The connection to the API broke mid-response: {err}"
        ))
    } else {
        Fail::Retry(format!("Connection error: {err}"), None)
    }
}
fn classify_status(code: u16, after: Option<Duration>, sr: Option<bool>, msg: &str) -> Fail {
    let d = if msg.is_empty() {
        String::new()
    } else {
        format!(": {msg}")
    };
    let message = match code {
        401 => return Fail::Auth(format!("API key rejected (401){d}")),
        403 => format!("Permission denied (403){d}"),
        429 => format!("Rate limited (429){d}"),
        529 => format!("The API is overloaded (529){d}"),
        408 | 409 | 500..=599 => format!("API error ({code}){d}"),
        _ => format!("The API refused the request ({code}){d}"),
    };
    if sr.unwrap_or(matches!(code, 408 | 409 | 429 | 500..=599)) {
        Fail::Retry(message, after)
    } else {
        Fail::Fatal(message)
    }
}
fn refusal_notice(d: &StopDetails) -> String {
    let mut t = "The model declined this request".to_owned();
    if let Some(c) = &d.category {
        t.push_str(&format!(" (category: {c})"));
    }
    t.push('.');
    if let Some(e) = d.explanation.as_deref().filter(|e| !e.is_empty()) {
        t.push(' ');
        t.push_str(e);
    }
    t
}
fn append(block: &mut Value, key: &str, text: &str) {
    match block.get_mut(key) {
        Some(Value::String(s)) => s.push_str(text),
        _ => block[key] = Value::String(text.into()),
    }
}
fn finish_tool_input(b: &mut Block) {
    if b.1.is_empty() {
        if b.0.get("input").is_none_or(Value::is_null) {
            b.0["input"] = j!({});
        }
        return;
    }
    match serde_json::from_str::<Value>(&b.1) {
        Ok(inp) => {
            b.0["input"] = inp;
            b.2 = None;
        }
        Err(_) => {
            b.0["input"] = j!({});
            b.2 = Some(std::mem::take(&mut b.1));
        }
    }
    b.1.clear();
}

fn assistant_echo(blocks: &BTreeMap<u64, Block>) -> (Vec<Value>, Vec<ToolUse>) {
    let boundary = blocks
        .values()
        .rposition(|b| b.0["type"] == "fallback")
        .map_or(0, |i| i + 1);
    let (mut echo, mut uses) = (vec![], vec![]);
    for (i, b) in blocks.values().enumerate() {
        let (v, declined) = (&b.0, i < boundary);
        match v["type"].as_str().unwrap_or_default() {
            "text" if v["text"].as_str().is_some_and(|t| !t.is_empty()) => echo.push(v.clone()),
            "fallback" => echo.push(v.clone()),
            "thinking" if !declined && v["signature"].as_str().is_some_and(|s| !s.is_empty()) => {
                echo.push(v.clone())
            }
            "redacted_thinking" if !declined => echo.push(v.clone()),
            "tool_use" if !declined => {
                let mut v = v.clone();
                if !v["input"].is_object() {
                    v["input"] = j!({});
                }
                let (id, name) = (
                    v["id"].as_str().unwrap_or_default().into(),
                    v["name"].as_str().unwrap_or_default().into(),
                );
                let inp = b.2.clone().map_or_else(|| Ok(v["input"].clone()), Err);
                uses.push((id, name, inp));
                echo.push(v);
            }
            _ => {}
        }
    }
    if echo.iter().all(|v| v["type"] == "fallback") {
        echo.clear();
    }
    (echo, uses)
}

fn user_content(blocks: Vec<PromptBlock>) -> Vec<Value> {
    let mut c: Vec<Value> = blocks.into_iter().filter_map(|b| match b {
        PromptBlock::Text(t) => (!t.is_empty()).then(|| j!({"type": "text", "text": t})),
        PromptBlock::Resource { uri, mime, text } => Some(j!({"type": "text", "text": format!("<resource uri=\"{uri}\"{}>\n{text}\n</resource>", if mime.is_empty() { String::new() } else { format!(" mime=\"{mime}\"") })})),
        PromptBlock::Image { mime, data, .. } => Some(j!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": mcp::base64(&data)}})),
        PromptBlock::Document { uri, mime, data } if mime == "application/pdf" && !data.is_empty() => Some(j!({"type": "document", "title": PromptBlock::file_name(&uri), "source": {"type": "base64", "media_type": mime, "data": mcp::base64(&data)}})),
        PromptBlock::Document { uri, mime, data } => Some(j!({"type": "text", "text": format!("<attachment uri=\"{uri}\" mime=\"{mime}\">({})</attachment>", if data.is_empty() { "too large to include here" } else { "a binary file that cannot be shown here" })})),
    }).collect();
    if c.is_empty() {
        c.push(j!({"type": "text", "text": "(empty prompt)"}));
    }
    c
}

fn err_res(id: &str, text: &str) -> Value {
    j!({"type": "tool_result", "tool_use_id": id, "is_error": true, "content": [{"type": "text", "text": text}]})
}
fn text_reply(text: &str, is_error: bool) -> ToolReply {
    ToolReply {
        content: vec![ToolContent::Text(text.into())],
        is_error,
    }
}
fn tool_result(id: &str, reply: &ToolReply) -> Value {
    let mut c: Vec<Value> = reply.content.iter().filter_map(|c| match c {
        ToolContent::Text(t) if t.is_empty() => None,
        ToolContent::Text(t) => Some(j!({"type": "text", "text": t})),
        ToolContent::Png(png) => Some(j!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": mcp::base64(png)}})),
    }).collect();
    if c.is_empty() {
        c.push(j!({"type": "text", "text": "(no output)"}));
    }
    j!({"type": "tool_result", "tool_use_id": id, "is_error": reply.is_error, "content": c})
}

const MAX_LINE: u64 = 16 << 20;

#[allow(clippy::too_many_arguments)]
fn run_http(
    http: ureq::Agent,
    url: String,
    key: ApiKey,
    fallbacks: bool,
    body: Vec<u8>,
    req_id: u64,
    cancel: Arc<AtomicBool>,
    inbox: mpsc::Sender<Input>,
    log: Option<RawLog>,
) {
    let send = |ev: HttpEvent| inbox.send(Input::Http(req_id, ev)).is_ok();
    let dead = || cancel.load(Ordering::SeqCst);
    let Ok(mut kh) = ureq::http::HeaderValue::from_str(key.expose()) else {
        send(HttpEvent::Failed(
            "the API key cannot be sent in an HTTP header".into(),
        ));
        return;
    };
    kh.set_sensitive(true);
    let mut req = http
        .post(&url)
        .header("x-api-key", kh)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("content-type", "application/json")
        .header("accept", "text/event-stream");
    if fallbacks {
        req = req.header("anthropic-beta", FALLBACK_BETA);
    }
    let response = match req.send(&body[..]) {
        Ok(r) => r,
        Err(e) => {
            let t = key.redact(&e.to_string());
            if let Some(l) = &log {
                l.line("!", &t);
            }
            send(HttpEvent::Failed(t));
            return;
        }
    };
    ret_if!(dead());
    let code = response.status().as_u16();
    if let Some(l) = &log {
        l.line("<", &format!("HTTP {code}"));
    }
    if !(200..300).contains(&code) {
        let ra = retry_after(response.headers());
        let sr = response
            .headers()
            .get("x-should-retry")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<bool>().ok());
        let mut text = String::new();
        let _ = response
            .into_body()
            .into_reader()
            .take(64 << 10)
            .read_to_string(&mut text);
        if let Some(l) = &log {
            l.line("<", &key.redact(&text));
        }
        #[derive(Deserialize)]
        struct BodyErr {
            error: ApiErr,
        }
        let parsed = serde_json::from_str::<BodyErr>(&text).ok();
        let spend = parsed
            .as_ref()
            .is_some_and(|b| b.error.details["error_code"] == "enforced_spend_limit_reached");
        let msg = parsed
            .and_then(|b| (!b.error.message.is_empty()).then_some(b.error.message))
            .unwrap_or_else(|| text.trim().chars().take(300).collect());
        send(HttpEvent::Status(
            code,
            ra,
            sr.or_else(|| spend.then_some(false)),
            key.redact(&msg),
        ));
        return;
    }
    let mut reader = BufReader::new(response.into_body().into_reader());
    let (mut line, mut event, mut data) = (vec![], String::new(), String::new());
    while !dead() {
        line.clear();
        match (&mut reader).take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) => {
                send(HttpEvent::Eof);
                return;
            }
            Ok(_) if line.len() as u64 >= MAX_LINE && line.last() != Some(&b'\n') => {
                send(HttpEvent::Failed("an event line is too long".into()));
                return;
            }
            Ok(_) => {}
            Err(e) => {
                send(HttpEvent::Failed(key.redact(&e.to_string())));
                return;
            }
        }
        ret_if!(dead());
        let cow = String::from_utf8_lossy(&line);
        let text = cow.trim_end_matches(['\n', '\r']);
        if text.is_empty() {
            if !data.is_empty() || !event.is_empty() {
                if let Some(l) = &log {
                    l.line("<", &format!("{event} {data}"));
                }
                let ev = HttpEvent::Sse(std::mem::take(&mut event), std::mem::take(&mut data));
                ret_if!(!send(ev));
            }
            continue;
        }
        if text.starts_with(':') {
            continue;
        }
        let (field, val) = text.split_once(':').unwrap_or((text, ""));
        let val = val.strip_prefix(' ').unwrap_or(val);
        match field {
            "event" => val.clone_into(&mut event),
            "data" => {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(val);
            }
            _ => {}
        }
    }
}

fn retry_after(headers: &ureq::http::HeaderMap) -> Option<Duration> {
    let num = |k: &str| {
        headers
            .get(k)?
            .to_str()
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    let cap = |s: f64| Duration::from_secs_f64(s.min(MAX_RETRY_WAIT.as_secs_f64()));
    num("retry-after-ms")
        .map(|ms| cap(ms / 1000.0))
        .or_else(|| num("retry-after").map(cap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachments_body_tools_cost_retry_deltas_and_fallback() {
        let doc = |u: &str, m: &str, d: &[u8]| PromptBlock::Document {
            uri: u.into(),
            mime: m.into(),
            data: d.to_vec(),
        };
        let c = user_content(vec![
            PromptBlock::Text("What is in these?".into()),
            PromptBlock::Image {
                uri: String::new(),
                mime: "image/jpeg".into(),
                data: b"JPG".to_vec(),
            },
            doc("file:///p/my%20paper.pdf", "application/pdf", b"%PDF"),
            doc("file:///p/a.bin", "application/octet-stream", &[0]),
            doc("file:///p/huge.pdf", "application/pdf", &[]),
        ]);
        assert_eq!(c[0], j!({"type": "text", "text": "What is in these?"}));
        assert_eq!(
            c[1],
            j!({"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "SlBH"}})
        );
        assert_eq!(
            c[2],
            j!({"type": "document", "title": "my paper.pdf", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERg=="}})
        );
        assert!(c[3]["text"].as_str().unwrap().contains("file:///p/a.bin"));
        assert!(
            c[4]["text"]
                .as_str()
                .unwrap()
                .contains("too large to include")
        );

        let tools = tool_schemas();
        assert_eq!(
            serde_json::to_string(&tools).unwrap(),
            serde_json::to_string(&tool_schemas()).unwrap()
        );
        let names: Vec<_> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        let exp: Vec<_> = mcp::TOOL_NAMES
            .iter()
            .map(|n| format!("{TOOL_PREFIX}{n}"))
            .collect();
        assert_eq!(names, exp);
        for t in tools.as_array().unwrap() {
            assert!(
                t["eager_input_streaming"] == true
                    && t["input_schema"]["type"] == "object"
                    && t.get("inputSchema").is_none()
            );
        }

        let body = |m: &str| {
            serde_json::from_slice::<Value>(&request_body(m, "high", "sys", &tools, &[])).unwrap()
        };
        let (opus, haiku) = (body("claude-opus-5-5"), body("claude-haiku-4-5"));
        assert_eq!(
            opus["thinking"],
            j!({"type": "adaptive", "display": "summarized"})
        );
        assert_eq!(opus["output_config"], j!({"effort": "high"}));
        assert!(
            opus["fallbacks"] == "default"
                && opus["max_tokens"] == 64_000
                && opus["stream"] == true
                && opus["tool_choice"] == j!({"type": "auto"})
        );
        assert!(
            haiku.get("thinking").is_none()
                && haiku.get("output_config").is_none()
                && haiku.get("fallbacks").is_none()
        );

        let t = Tokens {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 0,
        };
        for (m, usd) in [
            ("claude-opus-5-5", 24_200_000),
            ("claude-sonnet-5-5", 12_100_000),
            ("claude-haiku-4-5", 6_100_000),
        ] {
            assert_eq!(t.cost(&model(m).unwrap().prices), Usd(usd));
        }

        let mut h = ureq::http::HeaderMap::new();
        h.insert("retry-after", "2".parse().unwrap());
        assert_eq!(retry_after(&h), Some(Duration::from_secs(2)));
        h.insert("retry-after-ms", "250".parse().unwrap());
        assert_eq!(retry_after(&h), Some(Duration::from_millis(250)));
        h.insert("retry-after-ms", "1e300".parse().unwrap());
        assert_eq!(retry_after(&h), Some(MAX_RETRY_WAIT));
        h.remove("retry-after-ms");
        h.insert("retry-after", "1e300".parse().unwrap());
        assert_eq!(retry_after(&h), Some(MAX_RETRY_WAIT));

        let mut b = j!({"type": "text", "text": ""});
        append(&mut b, "text", "Hello");
        append(&mut b, "text", ", world");
        append(&mut b, "signature", "sig");
        assert!(b["text"] == "Hello, world" && b["signature"] == "sig");
        b["text"] = j!(3);
        append(&mut b, "text", "x");
        assert_eq!(b["text"], "x");

        let mk = |items: &[Value]| -> BTreeMap<u64, Block> {
            items
                .iter()
                .enumerate()
                .map(|(i, v)| (i as u64, Block(v.clone(), String::new(), None)))
                .collect()
        };
        let fb = j!({"type": "fallback", "from": {"model": "x"}, "to": {"model": "y"}});
        let (echo, uses) = assistant_echo(&mk(&[
            j!({"type": "thinking", "thinking": "a", "signature": "s"}),
            j!({"type": "text", "text": "partial"}),
            fb.clone(),
            j!({"type": "thinking", "thinking": "b", "signature": "t"}),
            j!({"type": "text", "text": ""}),
            j!({"type": "thinking", "thinking": "cut"}),
        ]));
        let want = vec![
            j!({"type": "text", "text": "partial"}),
            fb.clone(),
            j!({"type": "thinking", "thinking": "b", "signature": "t"}),
        ];
        assert!(uses.is_empty() && echo == want);
        assert!(
            assistant_echo(&mk(&[fb, j!({"type": "text", "text": ""})]))
                .0
                .is_empty()
        );
        let mut bm = mk(&[j!({"type": "tool_use", "id": "t1", "name": "mcp__lemma__edit"})]);
        bm.get_mut(&0).unwrap().1 = "{bad".into();
        finish_tool_input(bm.get_mut(&0).unwrap());
        let (_, uses) = assistant_echo(&bm);
        assert!(uses.len() == 1 && uses[0].2 == Err("{bad".into()));
    }
}
