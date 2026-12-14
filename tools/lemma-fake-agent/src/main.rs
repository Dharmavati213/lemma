//! `lemma-fake-agent`: scripted ACP agent + stdio MCP client for tests (no model, no network).

use serde_json::{Value, json as j};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{self, RecvTimeoutError as RecvErr, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const NAME: &str = "lemma-fake-agent";
const VER: &str = env!("CARGO_PKG_VERSION");
const MCP_DISC: &str = r#"{"jsonrpc":"2.0","id":"server-discover-probe-1","method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"claude-code","title":"Claude Code","version":"2.1.288","description":"Anthropic's agentic coding tool","websiteUrl":"https://claude.com/claude-code"},"io.modelcontextprotocol/clientCapabilities":{"roots":{"listChanged":true},"elicitation":{"form":{},"url":{}}}}}}"#;
const MCP_INIT: &str = r#"{"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{"roots":{"listChanged":true},"elicitation":{"form":{},"url":{}}},"clientInfo":{"name":"claude-code","title":"Claude Code","version":"2.1.288","description":"Anthropic's agentic coding tool","websiteUrl":"https://claude.com/claude-code"}},"jsonrpc":"2.0","id":0}"#;
const MCP_INITED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const MCP_LIST: &str = r#"{"method":"tools/list","jsonrpc":"2.0","id":1}"#;
const MODELS: &str = "default|Default (recommended)|Opus 5.5\nopus|Opus|Opus 5.5 for complex work\nsonnet|Sonnet|Sonnet 5.5 for everyday tasks\nhaiku|Haiku|Haiku 4.5 for quick answers";
const EFFORTS: &str = "default|Default\nlow|Low\nmedium|Medium\nhigh|High\nxhigh|Xhigh\nmax|Max";
const CODEX_M: &str = "read-only|Read-only|Requires approval to edit files\nworkspace-write|Workspace access|Edit workspace files\nagent|Auto review|Only ask for potentially unsafe actions\nagent-full-access|Full access|Unrestricted access";
const ADAPT_M: &str = "default|Manual|Always ask before making changes\nacceptEdits|Accept edits|Automatically accept all file edits\nplan|Plan|Create a plan before making changes\nauto|Auto|Claude handles permission decisions\nbypassPermissions|Bypass permissions|Accepts all permissions";
const LEMMA_M: &str = "default|Manual|Always ask before making changes\nplan|Plan|Create a plan before making changes";
const BASH_O: &str = "allow-once|Yes|allow_once\nallow-with-updates|Yes, and don't ask again for latexmk commands|allow_always\nreject|No|reject_once";
const EXIT_O: &str = "exit-plan-clear-auto|Yes, clear context (12% used) and use auto mode|allow_always\nexit-plan-auto|Yes, and use auto mode|allow_always\nexit-plan-bypass|Yes, and bypass permissions|allow_always\nexit-plan-default|Yes, manually approve edits|allow_once\nreject|No, keep planning|reject_once";
const OPT_KEYS: &str = "modes initial_mode startup_stderr exit_on exit_code session_new_delay_ms mcp fs agent_name session_new_error no_images load_session prompt_error";
const OPT_ENUMS: &str = "modes=lemma|adapter|codex exit_on=initialize|session/new fs=required|forbidden mcp=required|skip";
const SCHEMAS: &str = "say:#s\nthink:#s\nmode:#s\nstderr:#s\nsleep_ms:#u\nexit:#i\necho_prompt:#b\nclose_stdout:#b\nraw_update:#*\nstream:count#u text#s|delay_ms thought\ntool:name#s|args expect_error expect_text\npermission:title#s|kind options expect report\ndisk_write:path#s|content old_string new_string in_place\nusage:used#u size#u|\nfs_read:path#s|line limit expect_text expect_content expect_error\nfs_write:path#s content#s|expect_error\nfs_edit:path#s old_string#s new_string#s|replace_all expect_error\nrepeat:times#u steps#a|";

macro_rules! chk {
    ($c:expr => $($t:tt)+) => { if !$c { return Err(format!($($t)+)); } };
    ($c:expr; $code:expr => $($t:tt)+) => { if !$c { return Err(($code, format!($($t)+))); } };
}
macro_rules! some_or {
    ($e:expr; ret) => { match $e { Some(v) => v, None => return } };
    ($e:expr; ret $r:expr) => { match $e { Some(v) => v, None => return $r } };
    ($e:expr; $code:expr => $($t:tt)+) => { match $e { Some(v) => v, None => return Err(($code, format!($($t)+))) } };
    ($e:expr => $($t:tt)+) => { match $e { Some(v) => v, None => return Err(format!($($t)+)) } };
}
macro_rules! cancel_if {
    ($c:expr) => {
        if $c {
            return Ok(Some("cancelled".into()));
        }
    };
}
macro_rules! ret_if {
    ($c:expr => $r:expr) => {
        if $c {
            return $r;
        }
    };
}

fn js<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v[k].as_str()
}
fn jstr<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
fn ja<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v[k].as_array().map_or(&[], Vec::as_slice)
}
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn has_id(tbl: &str, id: &str) -> bool {
    tbl.lines().any(|r| r.split('|').next() == Some(id))
}
fn modes_for(o: &Value) -> &'static str {
    match js(o, "modes") {
        Some("codex") => CODEX_M,
        Some("adapter") => ADAPT_M,
        _ => LEMMA_M,
    }
}
fn load_sc(p: impl AsRef<Path>) -> Result<Scenario, String> {
    Scenario::parse(&std::fs::read_to_string(p).map_err(|e| e.to_string())?)
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().collect();
    let usage = format!("usage: {NAME} SCENARIO.json | {NAME} --check FILE.json...");
    match args.get(1).map(String::as_str) {
        Some("--help" | "-h") => {
            println!("{usage}");
            ExitCode::SUCCESS
        }
        Some("--check") if args.len() <= 2 => {
            eprintln!("{NAME} --check: no files given");
            ExitCode::from(2)
        }
        Some("--check") => {
            for p in &args[2..] {
                match load_sc(p) {
                    Ok(s) => println!("ok: {p} ({} turns)", s.1.len()),
                    Err(e) => {
                        eprintln!("{p}: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            ExitCode::SUCCESS
        }
        None => {
            eprintln!("{usage}");
            ExitCode::from(2)
        }
        Some(p) => match load_sc(p) {
            Ok(sc) => serve(sc),
            Err(e) => {
                eprintln!("{NAME}: {p}: {e}");
                ExitCode::from(2)
            }
        },
    }
}

#[derive(Debug)]
struct Scenario(Value, BTreeMap<String, Vec<Value>>);

impl Scenario {
    fn parse(text: &str) -> Result<Self, String> {
        let val: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
        let map = some_or!(val.as_object() => "scenario must be a JSON object");
        let (mut opts, mut turns) = (j!({}), BTreeMap::new());
        for (key, val) in map {
            if key == "_options" {
                check_obj(val, "", OPT_KEYS).map_err(|e| format!("_options: {e}"))?;
                opts = val.clone();
            } else if !key.starts_with('_') {
                let steps = some_or!(val.as_array() => "\"{key}\": expected list");
                for (i, s) in steps.iter().enumerate() {
                    validate_step(s).map_err(|e| format!("\"{key}\" step {}: {e}", i + 1))?;
                }
                turns.insert(key.to_lowercase(), steps.clone());
            }
        }
        for pair in OPT_ENUMS.split(' ') {
            let (k, ok) = pair.split_once('=').unwrap();
            one_of(&format!("_options.{k}"), js(&opts, k), ok)?;
        }
        if let Some(m) = js(&opts, "initial_mode") {
            chk!(has_id(modes_for(&opts), m) => "_options.initial_mode: \"{m}\" is not offered");
        }
        for k in ["session_new_error", "prompt_error"] {
            if let Some(e) = opts.get(k) {
                check_obj(e, "code#i message#s", "").map_err(|e| format!("_options.{k}: {e}"))?;
            }
        }
        if let Some(ls) = opts.get("load_session") {
            check_obj(ls, "", "replay error").map_err(|e| format!("_options.load_session: {e}"))?;
            if let Some(e) = ls.get("error") {
                check_obj(e, "code#i message#s", "")?;
            }
            for (i, u) in ja(ls, "replay").iter().enumerate() {
                chk!(js(u, "sessionUpdate").is_some() => "_options.load_session.replay {}: no sessionUpdate", i + 1);
            }
        }
        chk!(!turns.is_empty() => "no turns: add at least \"default\"");
        Ok(Self(opts, turns))
    }
    fn select(&self, text: &str) -> Option<(&str, &[Value])> {
        let (low, mut best) = (text.to_lowercase(), None);
        for (k, s) in &self.1 {
            if k != "default"
                && low.contains(k.as_str())
                && best.is_none_or(|(bk, _): (&str, _)| k.len() > bk.len())
            {
                best = Some((k.as_str(), s.as_slice()));
            }
        }
        best.or_else(|| {
            self.1
                .get_key_value("default")
                .map(|(k, s)| (k.as_str(), s.as_slice()))
        })
    }
}

fn type_ok(v: &Value, ty: &str) -> bool {
    match ty {
        "s" => v.is_string(),
        "u" => v.is_u64(),
        "i" => v.is_i64(),
        "b" => v.is_boolean(),
        "a" => v.is_array(),
        _ => true,
    }
}
fn check_obj(v: &Value, req: &str, opt: &str) -> Result<(), String> {
    let m = v.as_object().ok_or("expected JSON object")?;
    for spec in req.split_whitespace() {
        let (f, ty) = spec.split_once('#').unwrap_or((spec, "*"));
        chk!(type_ok(some_or!(m.get(f) => "missing field `{f}`"), ty) => "field `{f}`: wrong type");
    }
    let has = |list: &str, k: &str| {
        list.split_whitespace()
            .any(|s| s.split('#').next() == Some(k))
    };
    for k in m.keys() {
        chk!(has(req, k) || has(opt, k) => "unknown field `{k}`");
    }
    Ok(())
}
fn one_of(what: &str, val: Option<&str>, ok: &str) -> Result<(), String> {
    if let Some(v) = val {
        chk!(ok.split('|').any(|o| o == v) => "{what}: unknown value \"{v}\"");
    }
    Ok(())
}
fn step_kv(raw: &Value) -> Result<(&str, &Value), String> {
    let m =
        some_or!(raw.as_object().filter(|m| m.len() == 1) => "step must be a single-key object");
    let (k, v) = m.iter().next().unwrap();
    Ok((k.as_str(), v))
}

fn validate_step(raw: &Value) -> Result<(), String> {
    let (k, v) = step_kv(raw)?;
    if let Some(rest) = SCHEMAS
        .lines()
        .find_map(|l| l.strip_prefix(k)?.strip_prefix(':'))
    {
        if let Some(ty) = rest.strip_prefix('#') {
            chk!(type_ok(v, ty) => "step {k}: wrong type");
            return Ok(());
        }
        let (req, opt) = rest.split_once('|').unwrap_or(("", ""));
        check_obj(v, req, opt)?;
    }
    let exp_ok = matches!(
        v.get("expect_error"),
        None | Some(Value::Bool(_) | Value::Null | Value::String(_))
    );
    match k {
        "stream" | "usage" => {}
        "notice" if v.is_string() => {}
        "notice" => {
            check_obj(v, "title#s", "description severity")?;
            one_of("severity", js(v, "severity"), "info|warning|error")?;
        }
        "plan" => {
            for it in v.as_array().ok_or("plan must be array")? {
                if !it.is_string() {
                    check_obj(it, "content#s", "status priority")?;
                    one_of("status", js(it, "status"), "pending|in_progress|completed")?;
                    one_of("priority", js(it, "priority"), "high|medium|low")?;
                }
            }
        }
        "tool" => {
            chk!(!jstr(v, "name").is_empty() => "tool.name is empty");
            chk!(!v.get("args").is_some_and(|a| !a.is_object()) => "tool.args must be object");
            chk!(exp_ok => "expect_error: invalid {}", v["expect_error"]);
        }
        "permission" => {
            let opts = perm_options(v.get("options"))?;
            if let Some(ex) = js(v, "expect").filter(|e| !matches!(*e, "any" | "cancelled")) {
                chk!(opts.iter().any(|o| js(o, "optionId") == Some(ex)) => "permission.expect \"{ex}\" is not offered");
            }
            one_of(
                "kind",
                js(v, "kind"),
                "read|edit|delete|move|search|execute|think|fetch|switch_mode|other",
            )?;
        }
        "disk_write" => {
            rel_path(jstr(v, "path"))?;
            let t = (js(v, "content"), js(v, "old_string"), js(v, "new_string"));
            chk!(matches!(t, (Some(_), None, None) | (None, Some(_), Some(_))) => "disk_write needs content or old_string+new_string");
            chk!(t.1 != Some("") => "disk_write.old_string is empty");
        }
        "stop" => {
            let r = v.as_str().or_else(|| {
                check_obj(v, "reason#s", "")
                    .ok()
                    .and_then(|()| js(v, "reason"))
            });
            one_of(
                "stop",
                Some(r.ok_or("stop must be reason")?),
                "end_turn|max_tokens|max_turn_requests|refusal|cancelled",
            )?;
        }
        "fs_read" | "fs_write" | "fs_edit" => {
            let p = jstr(v, "path");
            chk!(Path::new(p).is_absolute() || rel_path(p).is_ok() => "path must be absolute, or relative: \"{p}\"");
            chk!(exp_ok => "expect_error: invalid {}", v["expect_error"]);
            chk!(k != "fs_edit" || !jstr(v, "old_string").is_empty() => "fs_edit.old_string is empty");
        }
        "repeat" => {
            for (i, s) in ja(v, "steps").iter().enumerate() {
                validate_step(&substitute(s, 1))
                    .map_err(|e| format!("repeat step {}: {e}", i + 1))?;
            }
        }
        other => return Err(format!("unknown variant `{other}`")),
    }
    Ok(())
}

fn substitute(v: &Value, i: u32) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace("{{i}}", &i.to_string())),
        Value::Array(a) => Value::Array(a.iter().map(|v| substitute(v, i)).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| (k.clone(), substitute(v, i)))
                .collect(),
        ),
        o => o.clone(),
    }
}
fn rel_path(path: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(path);
    let ok = !path.is_empty()
        && !p.is_absolute()
        && p.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    chk!(ok => "path must be relative inside project: \"{path}\"");
    Ok(p)
}
fn check_expect(ctx: &str, is_err: bool, text: &str, v: &Value) -> Result<(), String> {
    match v.get("expect_error") {
        None | Some(Value::Bool(false) | Value::Null) => {
            chk!(!is_err => "{ctx}: expected success, got: {text}")
        }
        Some(Value::Bool(true)) => chk!(is_err => "{ctx}: expected error, got: {text}"),
        Some(Value::String(w)) if w != "any" => {
            chk!(is_err && text.contains(w.as_str()) => "{ctx}: expected error \"{w}\", got: {text}")
        }
        _ => {}
    }
    if let Some(w) = js(v, "expect_text") {
        chk!(text.contains(w) => "{ctx}: missing \"{w}\" in: {text}");
    }
    if let Some(w) = js(v, "expect_content") {
        chk!(text == w => "{ctx}: expected {w:?}, got {text:?}");
    }
    Ok(())
}
fn tbl_j(tbl: &str, k1: &str, k3: &str) -> Vec<Value> {
    let mut out = vec![];
    for r in tbl.lines() {
        let p: Vec<_> = r.splitn(3, '|').collect();
        out.push(if k3.is_empty() {
            j!({k1: p[0], "name": p[1]})
        } else {
            j!({k1: p[0], "name": p[1], k3: p[2]})
        });
    }
    out
}
fn perm_options(spec: Option<&Value>) -> Result<Vec<Value>, String> {
    match spec {
        None => Ok(tbl_j(BASH_O, "optionId", "kind")),
        Some(Value::String(s)) if s == "bash" => Ok(tbl_j(BASH_O, "optionId", "kind")),
        Some(Value::String(s)) if s == "exit_plan" => Ok(tbl_j(EXIT_O, "optionId", "kind")),
        Some(Value::Array(items)) => {
            let mut opts = Vec::with_capacity(items.len());
            for it in items {
                let id = some_or!(js(it, "optionId").or_else(|| js(it, "id")) => "option: no id");
                let n = some_or!(js(it, "name") => "option: no name");
                let k = some_or!(js(it, "kind") => "option: no kind");
                one_of(
                    "option kind",
                    Some(k),
                    "allow_once|allow_always|reject_once|reject_always",
                )?;
                opts.push(j!({"optionId": id, "name": n, "kind": k}));
            }
            chk!(!opts.is_empty() => "permission.options is empty");
            Ok(opts)
        }
        Some(o) => Err(format!("permission.options: bad {o}")),
    }
}

struct Session(String, PathBuf, [String; 3]);
#[derive(Default)]
struct Turn(AtomicBool, Mutex<()>, Condvar);
impl Turn {
    fn cancel(&self) {
        self.0.store(true, SeqCst);
        let _g = lock(&self.1);
        self.2.notify_all();
    }
    fn sleep_ms(&self, ms: u64) -> bool {
        let (dl, mut g) = (Instant::now() + Duration::from_millis(ms), lock(&self.1));
        while !self.0.load(SeqCst) {
            let rem = some_or!(dl.checked_duration_since(Instant::now()); ret false);
            g = self
                .2
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}
#[derive(Default)]
struct State {
    session: Option<Session>,
    turn: Option<Arc<Turn>>,
    reqs: HashMap<u64, Sender<Value>>,
}
struct Agent {
    out: Mutex<io::Stdout>,
    sc: Scenario,
    caps: [AtomicBool; 3],
    state: Mutex<State>,
    seqs: [AtomicU64; 4],
}
impl Agent {
    fn send(&self, msg: Value) {
        let mut out = lock(&self.out);
        if writeln!(out, "{msg}").and_then(|()| out.flush()).is_err() {
            drop(out);
            shutdown(0);
        }
    }
    fn ok(&self, id: Value, r: Value) {
        self.send(j!({"jsonrpc": "2.0", "id": id, "result": r}));
    }
    fn err(&self, id: Value, c: i64, m: &str) {
        self.send(j!({"jsonrpc": "2.0", "id": id, "error": {"code": c, "message": m}}));
    }
    fn upd(&self, sid: &str, u: Value) {
        self.send(j!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": u}}));
    }
}
static MCP: Mutex<Option<Arc<Mcp>>> = Mutex::new(None);

fn shutdown(code: i32) -> ! {
    if let Some(m) = lock(&MCP).take() {
        m.close();
    }
    let _ = io::stderr().flush();
    std::process::exit(code)
}

fn serve(sc: Scenario) -> ExitCode {
    if let Some(t) = js(&sc.0, "startup_stderr") {
        eprintln!("{t}");
    }
    let seqs = [0.into(), 1.into(), 1.into(), 0.into()];
    let agent = Arc::new(Agent {
        out: Mutex::new(io::stdout()),
        sc,
        caps: Default::default(),
        state: Mutex::default(),
        seqs,
    });
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let raw: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{NAME}: unparsable line: {e}");
                agent.err(Value::Null, -32700, "Parse error");
                continue;
            }
        };
        let params = raw.get("params").cloned().unwrap_or(Value::Null);
        match (js(&raw, "method"), raw.get("id").cloned()) {
            (Some(m), Some(id)) => match handle_request(&agent, m, id.clone(), params) {
                Ok(Some(r)) => agent.ok(id, r),
                Ok(None) => {}
                Err((c, msg)) => {
                    eprintln!("{NAME}: {m} failed: {msg}");
                    agent.err(id, c, &msg);
                }
            },
            (Some("session/cancel"), None) => {
                let st = lock(&agent.state);
                if js(&params, "sessionId") == st.session.as_ref().map(|s| s.0.as_str())
                    && let Some(t) = &st.turn
                {
                    t.cancel();
                }
            }
            (None, Some(id)) => {
                if let Some(tx) = id.as_u64().and_then(|n| lock(&agent.state).reqs.remove(&n)) {
                    let _ = tx.send(raw);
                }
            }
            _ => {}
        }
    }
    if let Some(t) = &lock(&agent.state).turn {
        t.cancel();
    }
    shutdown(0)
}

fn cfg_json(o: &Value, s: &Session) -> Value {
    let m = tbl_j(modes_for(o), "value", "description");
    let (mo, ef) = (
        tbl_j(MODELS, "value", "description"),
        tbl_j(EFFORTS, "value", ""),
    );
    j!([
        {"id": "mode", "name": "Mode", "description": "Session permission mode", "category": "mode", "type": "select", "currentValue": s.2[0], "options": m},
        {"id": "model", "name": "Model", "description": "AI model to use", "category": "model", "type": "select", "currentValue": s.2[1], "options": mo},
        {"id": "effort", "name": "Effort", "description": "Available effort levels for this model", "category": "thought_level", "type": "select", "currentValue": s.2[2], "options": ef}
    ])
}

fn handle_request(
    agent: &Arc<Agent>,
    method: &str,
    id: Value,
    params: Value,
) -> Result<Option<Value>, (i64, String)> {
    let o = &agent.sc.0;
    match method {
        "initialize" => {
            if js(o, "exit_on") == Some("initialize") {
                shutdown(o["exit_code"].as_i64().unwrap_or(1) as i32);
            }
            let r = params.pointer("/clientCapabilities/fs/readTextFile") == Some(&j!(true));
            let w = params.pointer("/clientCapabilities/fs/writeTextFile") == Some(&j!(true));
            let n = params
                .pointer("/clientCapabilities/session/notices")
                .is_some_and(Value::is_object);
            for (i, v) in [n, r, w].into_iter().enumerate() {
                agent.caps[i].store(v, SeqCst);
            }
            chk!(js(o, "fs") != Some("required") || (r && w); -32602 => "initialize: fs required");
            chk!(js(o, "fs") != Some("forbidden") || !(r || w); -32602 => "initialize: fs forbidden");
            let (nm, ld, im) = (
                js(o, "agent_name").unwrap_or(NAME),
                o.get("load_session").is_some(),
                o["no_images"] != j!(true),
            );
            let r = j!({"protocolVersion": 1, "agentCapabilities": {"loadSession": ld, "promptCapabilities": {"image": im, "embeddedContext": true}, "mcpCapabilities": {"http": false, "sse": false}, "sessionCapabilities": {"close": {}}}, "agentInfo": {"name": nm, "title": "Lemma fake agent", "version": VER}, "authMethods": []});
            Ok(Some(r))
        }
        "authenticate" => Ok(Some(j!({}))),
        "session/new" | "session/load" => {
            let (sid, r) = setup_session(agent, method, &params)?;
            agent.ok(id, r);
            let u = j!({"sessionUpdate": "available_commands_update", "availableCommands": [{"name": "compact", "description": "Clear conversation history but keep a summary in context", "input": {"hint": "<optional custom summarization instructions>"}}, {"name": "init", "description": "Initialize a new CLAUDE.md file with codebase documentation"}]});
            agent.upd(&sid, u);
            Ok(None)
        }
        "session/prompt" => {
            prompt(agent, &params, id)?;
            Ok(None)
        }
        "session/set_mode" | "session/set_config_option" | "session/close" => {
            let mut st = lock(&agent.state);
            let s = st
                .session
                .as_mut()
                .filter(|s| js(&params, "sessionId") == Some(&s.0));
            chk!(s.is_some(); -32602 => "Session not found");
            if method == "session/close" {
                if let Some(t) = &st.turn {
                    t.cancel();
                }
                return Ok(Some(j!({})));
            }
            let (s, set_mode) = (st.session.as_mut().unwrap(), method == "session/set_mode");
            let (idx, val) = if set_mode {
                let m = some_or!(js(&params, "modeId"); -32602 => "modeId missing");
                chk!(has_id(modes_for(o), m); -32602 => "Mode {m} unavailable");
                (0, m)
            } else {
                let cid = some_or!(js(&params, "configId"); -32602 => "configId missing");
                let v = some_or!(js(&params, "value"); -32602 => "value must be string");
                let idx = some_or!(["mode", "model", "effort"].iter().position(|&k| k == cid); -32602 => "Unknown config: {cid}");
                chk!(has_id([modes_for(o), MODELS, EFFORTS][idx], v); -32602 => "Invalid value for config option {cid}: {v}");
                (idx, v)
            };
            s.2[idx] = val.into();
            let cfg = cfg_json(o, s);
            if set_mode {
                agent.upd(
                    &s.0,
                    j!({"sessionUpdate": "config_option_update", "configOptions": cfg}),
                );
                return Ok(Some(j!({})));
            }
            if idx == 0 {
                agent.upd(
                    &s.0,
                    j!({"sessionUpdate": "current_mode_update", "currentModeId": val}),
                );
            }
            Ok(Some(j!({"configOptions": cfg})))
        }
        _ => Err((-32601, format!("Method not found: {method}"))),
    }
}

fn setup_session(
    agent: &Agent,
    method: &str,
    params: &Value,
) -> Result<(String, Value), (i64, String)> {
    let (o, is_load) = (&agent.sc.0, method == "session/load");
    if !is_load && js(o, "exit_on") == Some("session/new") {
        shutdown(o["exit_code"].as_i64().unwrap_or(1) as i32);
    }
    let load = if is_load {
        Some(some_or!(o.get("load_session"); -32601 => "Method not found: session/load"))
    } else {
        None
    };
    let id = if is_load {
        some_or!(js(params, "sessionId").filter(|s| !s.is_empty()); -32602 => "sessionId missing")
            .to_owned()
    } else {
        let (pid, seq) = (std::process::id(), agent.seqs[1].fetch_add(1, SeqCst));
        format!("fake-session-{pid}-{seq}")
    };
    let cwd = some_or!(js(params, "cwd").map(PathBuf::from).filter(|p| p.is_absolute()); -32602 => "cwd must be absolute");
    let dis = params
        .pointer("/_meta/claudeCode/options/disallowedTools")
        .and_then(Value::as_array);
    let mut miss = vec![];
    for t in ["Edit", "Write", "NotebookEdit"] {
        if !dis.is_some_and(|a| a.iter().any(|x| x.as_str() == Some(t))) {
            miss.push(t);
        }
    }
    chk!(miss.is_empty(); -32602 => "{method}: disallowedTools missing: {}", miss.join(", "));
    let es = load.map_or(&o["session_new_error"], |l| &l["error"]);
    if let (Some(c), Some(m)) = (es["code"].as_i64(), js(es, "message")) {
        return Err((c, m.into()));
    }
    if !is_load && let Some(d) = o["session_new_delay_ms"].as_u64().filter(|&d| d > 0) {
        thread::sleep(Duration::from_millis(d));
    }
    if js(o, "mcp") != Some("skip") {
        let srv = some_or!(ja(params, "mcpServers").iter().find(|s| js(s, "name") == Some("lemma")); -32602 => "{method}: no MCP server named \"lemma\"");
        if let Some(old) = lock(&MCP).take() {
            old.close();
        }
        *lock(&MCP) =
            Some(Mcp::launch(srv, &cwd).map_err(|e| (-32603, format!("MCP server lemma: {e}")))?);
    }
    for u in load.map_or(&[][..], |l| ja(l, "replay")) {
        agent.upd(&id, u.clone());
    }
    let def = ["default", "agent"][(js(o, "modes") == Some("codex")) as usize];
    let sess = Session(
        id.clone(),
        cwd,
        [
            js(o, "initial_mode").unwrap_or(def).into(),
            "default".into(),
            "default".into(),
        ],
    );
    let modes = j!({"currentModeId": sess.2[0], "availableModes": tbl_j(modes_for(o), "id", "description")});
    let mut res = j!({"modes": modes, "configOptions": cfg_json(o, &sess)});
    if !is_load {
        res["sessionId"] = j!(id);
    }
    let mut st = lock(&agent.state);
    if let Some(t) = &st.turn {
        t.cancel();
    }
    st.session = Some(sess);
    Ok((id, res))
}

fn prompt(agent: &Arc<Agent>, params: &Value, id: Value) -> Result<(), (i64, String)> {
    let (sid, cwd) = {
        let st = lock(&agent.state);
        let s = some_or!(st.session.as_ref().filter(|s| js(params, "sessionId") == Some(&s.0)); -32602 => "Session not found");
        (s.0.clone(), s.1.clone())
    };
    let pe = &agent.sc.0["prompt_error"];
    if agent.seqs[3].fetch_add(1, SeqCst) == 0
        && let (Some(c), Some(m)) = (pe["code"].as_i64(), js(pe, "message"))
    {
        return Err((c, m.into()));
    }
    let blocks = some_or!(params["prompt"].as_array().cloned(); -32602 => "prompt must be array");
    let mut text = vec![];
    for b in &blocks {
        if js(b, "type") == Some("text")
            && let Some(t) = js(b, "text")
            && !t.starts_with("<lemma_instructions>")
        {
            text.push(t);
        }
    }
    let (kw, steps) =
        some_or!(agent.sc.select(&text.join("\n")); -32603 => "no matching scenario turn");
    let (steps, kw, turn) = (steps.to_vec(), kw.to_owned(), Arc::new(Turn::default()));
    {
        let mut st = lock(&agent.state);
        chk!(st.turn.is_none(); -32600 => "a prompt is already running");
        st.turn = Some(turn.clone());
    }
    let agent = agent.clone();
    thread::spawn(move || {
        let res = TurnCtx(&agent, &turn, sid, cwd, blocks).run_steps(&steps, "");
        let mut st = lock(&agent.state);
        if st.turn.as_ref().is_some_and(|t| Arc::ptr_eq(t, &turn)) {
            st.turn = None;
        }
        drop(st);
        match res {
            Ok(r) => {
                let def = ["end_turn", "cancelled"][turn.0.load(SeqCst) as usize];
                agent.ok(id, j!({"stopReason": r.as_deref().unwrap_or(def)}));
            }
            Err(e) => {
                let m = format!("scenario \"{kw}\": {e}");
                eprintln!("{NAME}: {m}");
                agent.err(id, -32603, &m);
            }
        }
    });
    Ok(())
}

struct TurnCtx<'a>(&'a Agent, &'a Turn, String, PathBuf, Vec<Value>);

impl TurnCtx<'_> {
    fn upd(&self, u: Value) {
        self.0.upd(&self.2, u);
    }
    fn run_steps(&self, steps: &[Value], pfx: &str) -> Result<Option<String>, String> {
        for (i, raw) in steps.iter().enumerate() {
            cancel_if!(self.1.0.load(SeqCst));
            let lbl = format!("{pfx}step {}", i + 1);
            if let Some(s) = self.step(raw, &lbl).map_err(|e| format!("{lbl}: {e}"))? {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }
    fn chunk(&self, text: &str, thought: bool) {
        let k = ["agent_message_chunk", "agent_thought_chunk"][thought as usize];
        self.upd(j!({"sessionUpdate": k, "content": {"type": "text", "text": text}}));
    }
    fn tc(
        &self,
        title: &str,
        kind: &str,
        st: &str,
        raw: &Value,
        extra: Option<(&str, Value)>,
    ) -> String {
        let id = format!("toolu_fake_{:04}", self.0.seqs[2].fetch_add(1, SeqCst));
        let mut u = j!({"sessionUpdate": "tool_call", "toolCallId": id, "title": title, "kind": kind, "status": st, "rawInput": raw});
        if let Some((k, v)) = extra {
            u[k] = v;
        }
        self.upd(u);
        id
    }
    fn done(&self, id: &str, ok: bool, text: &str) {
        let st = ["failed", "completed"][ok as usize];
        self.upd(j!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": st, "content": [{"type": "content", "content": {"type": "text", "text": text}}]}));
    }

    fn step(&self, raw: &Value, lbl: &str) -> Result<Option<String>, String> {
        let (k, v) = step_kv(raw)?;
        match k {
            "say" | "think" => {
                let ps = split_pieces(v.as_str().unwrap_or(""), 3);
                for (i, p) in ps.iter().enumerate() {
                    cancel_if!(self.1.0.load(SeqCst));
                    self.chunk(p, k == "think");
                    cancel_if!(i + 1 < ps.len() && self.1.sleep_ms(20));
                }
            }
            "stream" => {
                let (t, th, ms) = (
                    jstr(v, "text"),
                    v["thought"] == j!(true),
                    v["delay_ms"].as_u64().unwrap_or(0),
                );
                for i in 1..=v["count"].as_u64().unwrap_or(0) {
                    cancel_if!(self.1.0.load(SeqCst));
                    self.chunk(&t.replace("{{i}}", &i.to_string()), th);
                    cancel_if!(ms > 0 && self.1.sleep_ms(ms));
                }
            }
            "plan" => {
                let mut entries = vec![];
                for it in v.as_array().into_iter().flatten() {
                    let c = it.as_str().or_else(|| js(it, "content")).unwrap_or("");
                    entries.push(j!({"content": c, "priority": js(it, "priority").unwrap_or("medium"), "status": js(it, "status").unwrap_or("pending")}));
                }
                self.upd(j!({"sessionUpdate": "plan", "entries": entries}));
            }
            "tool" => return self.tool(v),
            "permission" => return self.permission(v),
            "disk_write" => return self.disk_write(v),
            "fs_read" | "fs_write" | "fs_edit" => return self.fs_step(k, v),
            "usage" => self
                .upd(j!({"sessionUpdate": "usage_update", "used": v["used"], "size": v["size"]})),
            "sleep_ms" => cancel_if!(self.1.sleep_ms(v.as_u64().unwrap_or(0))),
            "stop" => {
                return Ok(Some(
                    v.as_str()
                        .or_else(|| js(v, "reason"))
                        .unwrap_or("end_turn")
                        .into(),
                ));
            }
            "notice" => {
                let t = v.as_str().unwrap_or_else(|| jstr(v, "title"));
                let (d, s) = (js(v, "description"), js(v, "severity").unwrap_or("info"));
                if self.0.caps[0].load(SeqCst) {
                    let mut u = j!({"sessionUpdate": "notice", "severity": s, "title": t});
                    if let Some(d) = d {
                        u["description"] = j!(d);
                    }
                    self.upd(u);
                } else {
                    let msg = d.map_or_else(|| format!("**{t}**"), |d| format!("**{t}:** {d}"));
                    self.chunk(&msg, false);
                }
            }
            "mode" => {
                let (mode, o) = (v.as_str().unwrap_or(""), &self.0.sc.0);
                chk!(has_id(modes_for(o), mode) => "mode \"{mode}\" not offered");
                let mut st = lock(&self.0.state);
                let s = st.session.as_mut().ok_or("no session")?;
                s.2[0] = mode.into();
                self.upd(j!({"sessionUpdate": "current_mode_update", "currentModeId": mode}));
                self.upd(
                    j!({"sessionUpdate": "config_option_update", "configOptions": cfg_json(o, s)}),
                );
            }
            "raw_update" => self.upd(v.clone()),
            "exit" => {
                let _ = io::stderr().flush();
                std::process::exit(v.as_i64().unwrap_or(0) as i32);
            }
            "stderr" => eprintln!("{}", v.as_str().unwrap_or("")),
            "close_stdout" if *v == j!(true) => {
                let g = lock(&self.0.out);
                #[cfg(unix)]
                drop(unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(1) });
                #[cfg(windows)]
                drop(unsafe {
                    use std::os::windows::io::*;
                    OwnedHandle::from_raw_handle(io::stdout().as_raw_handle())
                });
                std::mem::forget(g);
                loop {
                    thread::park();
                }
            }
            "repeat" => {
                for i in 1..=v["times"].as_u64().unwrap_or(0) as u32 {
                    let sub: Vec<_> = ja(v, "steps").iter().map(|s| substitute(s, i)).collect();
                    if let Some(s) = self.run_steps(&sub, &format!("{lbl}, repeat {i}, "))? {
                        return Ok(Some(s));
                    }
                }
            }
            "echo_prompt" if *v == j!(true) => {
                self.chunk(&j!({"prompt": self.4}).to_string(), false)
            }
            _ => {}
        }
        Ok(None)
    }

    fn fs_req(&self, idx: usize, p: Value) -> Result<Result<Value, String>, String> {
        let (m, cap) = [
            ("fs/read_text_file", "fs.readTextFile"),
            ("fs/write_text_file", "fs.writeTextFile"),
        ][idx - 1];
        chk!(self.0.caps[idx].load(SeqCst) => "{m}: the client did not advertise {cap}");
        let r = self.req_client(m, p)?;
        Ok(match r.get("error") {
            Some(e) => Err(js(e, "message").unwrap_or("(no message)").into()),
            None => Ok(r["result"].clone()),
        })
    }

    fn fs_step(&self, verb: &str, v: &Value) -> Result<Option<String>, String> {
        let (raw, path) = (jstr(v, "path"), self.3.join(jstr(v, "path")));
        let title = format!("{} {raw}", verb.strip_prefix("fs_").unwrap_or(verb));
        let kind = ["edit", "read"][(verb == "fs_read") as usize];
        let loc = Some(("locations", j!([{"path": path}])));
        let id = self.tc(&title, kind, "in_progress", &j!({"path": path}), loc);
        let mut p = j!({"sessionId": self.2, "path": path});
        let (is_err, text) = match verb {
            "fs_read" => {
                for k in ["line", "limit"] {
                    if let Some(n) = v[k].as_u64() {
                        p[k] = j!(n);
                    }
                }
                match self.fs_req(1, p)? {
                    Ok(r) => (
                        false,
                        some_or!(js(&r, "content") => "fs/read_text_file: no content").into(),
                    ),
                    Err(m) => (true, m),
                }
            }
            "fs_write" => {
                p["content"] = j!(jstr(v, "content"));
                match self.fs_req(2, p)? {
                    Ok(_) => (false, format!("Wrote {raw}")),
                    Err(m) => (true, m),
                }
            }
            _ => match self.fs_req(1, p.clone())? {
                Err(m) => (true, m),
                Ok(r) => {
                    let cur = some_or!(js(&r, "content") => "fs/read_text_file: no content");
                    let (old, new, all) = (
                        jstr(v, "old_string"),
                        jstr(v, "new_string"),
                        v["replace_all"] == j!(true),
                    );
                    match (cur.matches(old).count(), all) {
                        (0, _) => (true, format!("old_string not found in {raw}")),
                        (1, _) | (_, true) => {
                            p["content"] = j!(if all {
                                cur.replace(old, new)
                            } else {
                                cur.replacen(old, new, 1)
                            });
                            match self.fs_req(2, p)? {
                                Ok(_) => (false, format!("Edited {raw}")),
                                Err(m) => (true, m),
                            }
                        }
                        (n, false) => (true, format!("old_string occurs {n} times in {raw}")),
                    }
                }
            },
        };
        self.done(&id, !is_err, &text);
        check_expect(&format!("{verb} {raw}"), is_err, &text, v)?;
        Ok(None)
    }

    fn tool(&self, v: &Value) -> Result<Option<String>, String> {
        let (name, empty) = (jstr(v, "name"), j!({}));
        let (args, title) = (
            v.get("args").unwrap_or(&empty),
            format!("mcp__lemma__{name}"),
        );
        let id = self.tc(&title, "other", "pending", args, Some(("name", j!(title))));
        let Some(mcp) = lock(&MCP).clone() else {
            self.done(&id, false, "no MCP server");
            return Err(format!("tool {name}: no MCP server"));
        };
        if !mcp.4.iter().any(|t| t == name) {
            self.done(&id, false, "unknown tool");
            return Err(format!(
                "tool {name} not in tools/list ({})",
                mcp.4.join(", ")
            ));
        }
        self.upd(
            j!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": "in_progress"}),
        );
        let (is_err, text) = match mcp.call(name, args, self.1) {
            Ok(Some(r)) => r,
            Ok(None) => {
                self.done(&id, false, "Cancelled");
                return Ok(Some("cancelled".into()));
            }
            Err(e) => {
                self.done(&id, false, &e);
                return Err(format!("tool {name}: {e}"));
            }
        };
        self.done(&id, !is_err, &text);
        check_expect(&format!("tool {name}"), is_err, &text, v)?;
        Ok(None)
    }

    fn permission(&self, v: &Value) -> Result<Option<String>, String> {
        let (title, opts) = (jstr(v, "title"), perm_options(v.get("options"))?);
        let (kind, raw) = (js(v, "kind").unwrap_or("execute"), j!({"command": title}));
        let id = self.tc(title, kind, "pending", &raw, None);
        let req = j!({"sessionId": self.2, "options": opts, "toolCall": {"toolCallId": id, "title": title, "kind": kind, "status": "pending", "rawInput": raw}});
        let resp = self.req_client("session/request_permission", req)?;
        if let Some(e) = resp.get("error") {
            self.done(&id, false, "permission failed");
            return Err(format!("permission failed: {e}"));
        }
        let out = some_or!(resp.pointer("/result/outcome") => "permission answer without outcome");
        let sel = match js(out, "outcome") {
            Some("cancelled") => None,
            Some("selected") => Some(some_or!(js(out, "optionId") => "no optionId").to_owned()),
            o => return Err(format!("unknown permission outcome {o:?}")),
        };
        if v["report"] == j!(true) {
            self.chunk(
                &format!(
                    "Permission answer: {}. ",
                    sel.as_deref().unwrap_or("cancelled")
                ),
                false,
            );
        }
        let Some(opt_id) = sel else {
            self.done(&id, false, "Cancelled");
            self.1.sleep_ms(500);
            return Ok(Some("cancelled".into()));
        };
        let opt = some_or!(opts.iter().find(|o| js(o, "optionId") == Some(&opt_id)) => "selected \"{opt_id}\" not offered");
        let ok = js(opt, "kind").is_some_and(|k| k.starts_with("allow"));
        self.done(
            &id,
            ok,
            [
                "The user doesn't want to proceed with this tool use.",
                "Done.",
            ][ok as usize],
        );
        if let Some(w) = js(v, "expect").filter(|&w| w != "any") {
            chk!(w == opt_id => "permission: expected \"{w}\", got \"{opt_id}\"");
        }
        Ok(None)
    }

    fn req_client(&self, method: &str, params: Value) -> Result<Value, String> {
        let (id, (tx, rx)) = (self.0.seqs[0].fetch_add(1, SeqCst), mpsc::channel());
        lock(&self.0.state).reqs.insert(id, tx);
        self.0
            .send(j!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut t0 = None;
        loop {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(r) => return Ok(r),
                Err(RecvErr::Timeout) => {}
                Err(RecvErr::Disconnected) => return Err(format!("{method}: client went away")),
            }
            if self.1.0.load(SeqCst)
                && t0.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(1)
            {
                lock(&self.0.state).reqs.remove(&id);
                return Err(format!("{method} {id} not answered after cancel"));
            }
        }
    }

    fn disk_write(&self, v: &Value) -> Result<Option<String>, String> {
        let raw = jstr(v, "path");
        let path = self.3.join(rel_path(raw)?);
        let (cmd, body) = match (js(v, "content"), js(v, "old_string"), js(v, "new_string")) {
            (Some(c), _, _) => (format!("cat > {raw}"), c.to_owned()),
            (None, Some(old), Some(new)) => {
                let cur =
                    std::fs::read_to_string(&path).map_err(|e| format!("disk_write {raw}: {e}"))?;
                chk!(cur.contains(old) => "disk_write: \"{old}\" not in {raw}");
                (format!("sed -i 's/…/…/' {raw}"), cur.replacen(old, new, 1))
            }
            _ => return Err("disk_write needs content or old_string+new_string".into()),
        };
        let id = self.tc(&cmd, "execute", "in_progress", &j!({"command": cmd}), None);
        let res = if v["in_place"] == j!(true) {
            std::fs::write(&path, &body)
        } else {
            let name = path.file_name().ok_or("no file name")?.to_string_lossy();
            let tmp = path.with_file_name(format!(".{name}.fake-agent-{}", std::process::id()));
            std::fs::write(&tmp, &body).and_then(|()| {
                if let Ok(m) = std::fs::metadata(&path) {
                    let _ = std::fs::set_permissions(&tmp, m.permissions());
                }
                std::fs::rename(&tmp, &path).inspect_err(|_| {
                    let _ = std::fs::remove_file(&tmp);
                })
            })
        };
        if let Err(e) = res {
            self.done(&id, false, &e.to_string());
            return Err(format!("disk_write {raw}: {e}"));
        }
        self.done(&id, true, "");
        Ok(None)
    }
}

fn split_pieces(text: &str, n: usize) -> Vec<&str> {
    let mut s: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
    let (len, n) = (s.len(), n.min(s.len()));
    s.push(text.len());
    (0..n)
        .map(|k| &text[s[k * len / n]..s[(k + 1) * len / n]])
        .collect()
}

struct Mcp(
    Mutex<Option<Child>>,
    Arc<Mutex<Option<ChildStdin>>>,
    Arc<Mutex<HashMap<String, Sender<Value>>>>,
    AtomicU64,
    Vec<String>,
);

fn write_stdin(stdin: &Mutex<Option<ChildStdin>>, line: &str) -> Result<(), String> {
    let mut g = lock(stdin);
    let s = g.as_mut().ok_or("MCP server closed")?;
    writeln!(s, "{line}")
        .and_then(|()| s.flush())
        .map_err(|e| format!("MCP write: {e}"))
}

impl Mcp {
    fn launch(server: &Value, cwd: &Path) -> Result<Arc<Mcp>, String> {
        let bin = js(server, "command").ok_or("not a stdio server (no command)")?;
        let mut cmd = Command::new(bin);
        cmd.current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        cmd.args(ja(server, "args").iter().filter_map(Value::as_str));
        for e in ja(server, "env") {
            if let (Some(k), Some(v)) = (js(e, "name"), js(e, "value")) {
                cmd.env(k, v);
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start {bin}: {e}"))?;
        let stdin = Arc::new(Mutex::new(Some(child.stdin.take().ok_or("no stdin")?)));
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let pending = Arc::<Mutex<HashMap<String, Sender<Value>>>>::default();
        let mut mcp = Mcp(
            Mutex::new(Some(child)),
            stdin.clone(),
            pending.clone(),
            2.into(),
            vec![],
        );
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                match (msg.get("method"), msg.get("id")) {
                    (None, Some(id)) => {
                        if let Some(tx) = lock(&pending).remove(&id.to_string()) {
                            let _ = tx.send(msg);
                        }
                    }
                    (Some(_), Some(id)) => {
                        let r = if js(&msg, "method") == Some("ping") {
                            j!({"jsonrpc": "2.0", "id": id, "result": {}})
                        } else {
                            j!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
                        };
                        let _ = write_stdin(&stdin, &r.to_string());
                    }
                    _ => {}
                }
            }
            lock(&pending).clear();
        });
        let hs = (|| {
            mcp.req("\"server-discover-probe-1\"", MCP_DISC, None)?
                .ok_or("discover")?;
            let init = mcp.req("0", MCP_INIT, None)?.ok_or("initialize")?;
            chk!(init.get("error").is_none() => "initialize failed: {}", init["error"]);
            let r = &init["result"];
            chk!(matches!(jstr(r, "protocolVersion"), "2025-11-25" | "2025-06-18") => "bad MCP version");
            chk!(r["capabilities"]["tools"].is_object() && js(&r["serverInfo"], "name") == Some("lemma") => "bad MCP serverInfo");
            write_stdin(&mcp.1, MCP_INITED)?;
            let list = mcp.req("1", MCP_LIST, None)?.ok_or("tools/list")?;
            let tools = some_or!(list["result"]["tools"].as_array() => "no tools");
            mcp.4 = tools
                .iter()
                .filter_map(|t| js(t, "name").map(str::to_owned))
                .collect();
            Ok(())
        })();
        ret_if!(hs.is_err() => { mcp.close(); Err(hs.unwrap_err()) });
        Ok(Arc::new(mcp))
    }

    fn req(&self, key: &str, line: &str, turn: Option<&Turn>) -> Result<Option<Value>, String> {
        let (tx, rx) = mpsc::channel();
        lock(&self.2).insert(key.into(), tx);
        write_stdin(&self.1, line)?;
        if let Some(t) = turn {
            loop {
                match rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(r) => return Ok(Some(r)),
                    Err(RecvErr::Timeout) if t.0.load(SeqCst) => {
                        lock(&self.2).remove(key);
                        return Ok(None);
                    }
                    Err(RecvErr::Timeout) => {}
                    Err(RecvErr::Disconnected) => return Err("MCP server closed".into()),
                }
            }
        }
        rx.recv_timeout(Duration::from_secs(10))
            .map(Some)
            .map_err(|e| format!("MCP {key}: {e}"))
    }

    fn call(
        &self,
        name: &str,
        args: &Value,
        turn: &Turn,
    ) -> Result<Option<(bool, String)>, String> {
        let id = self.3.fetch_add(1, SeqCst);
        let line = format!(
            r#"{{"method":"tools/call","params":{{"name":{},"arguments":{args}}},"jsonrpc":"2.0","id":{id}}}"#,
            j!(name)
        );
        let resp = some_or!(self.req(&id.to_string(), &line, Some(turn))?; ret Ok(None));
        if let Some(e) = resp.get("error") {
            let msg = js(e, "message").map_or_else(|| e.to_string(), str::to_owned);
            return Ok(Some((true, msg)));
        }
        let (res, mut parts) = (&resp["result"], vec![]);
        for it in ja(res, "content") {
            let p = match js(it, "type") {
                Some("text") => jstr(it, "text").to_owned(),
                Some("image") => {
                    let (m, n) = (js(it, "mimeType").unwrap_or("?"), jstr(it, "data").len());
                    format!("[image {m}, {n} base64 bytes]")
                }
                o => format!("[{} content]", o.unwrap_or("unknown")),
            };
            parts.push(p);
        }
        Ok(Some((res["isError"] == j!(true), parts.join("\n"))))
    }

    fn close(&self) {
        drop(lock(&self.1).take());
        let mut child = some_or!(lock(&self.0).take(); ret);
        let dl = Instant::now() + Duration::from_millis(300);
        while child.try_wait().ok().flatten().is_none() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol_schema::v1 as s;

    fn de<T: serde::de::DeserializeOwned>(v: Value) -> T {
        serde_json::from_value(v).unwrap()
    }

    const BAD: &str = r#"{"default":[{"sya":"x"}]} => unknown variant
{"default":[{"stop":"done"}]} => stop
{"default":[{"tool":{"name":"edit","args":3}}]} => object
{"default":[{"disk_write":{"path":"../x","content":""}}]} => relative
{"default":[{"fs_read":{"path":"../x"}}]} => absolute, or relative
{"default":[{"disk_write":{"path":"x"}}]} => content
{"default":[{"permission":{"title":"t","expect":"yes"}}]} => offered
{"default":[{"repeat":{"times":2,"steps":[{"plan":[{"content":"c","status":"done"}]}]}}]} => status
{"_options":{"modes":"all"},"default":[]} => modes
{"_options":{"initial_mode":"auto"},"default":[]} => initial_mode
{"_description":"x"} => no turns
[1] => object
{"_options":{"load_session":{"replay":[{"text":"x"}]}},"default":[]} => load_session.replay 1
{"_options":{"load_session":{"history":[]}},"default":[]} => unknown field"#;

    const UPDS: &str = r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x"}}
{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"x"}}
{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"x"}}
{"sessionUpdate":"plan","entries":[{"content":"c","priority":"medium","status":"pending"}]}
{"sessionUpdate":"tool_call","toolCallId":"t","title":"mcp__lemma__edit","kind":"other","status":"pending","rawInput":{}}
{"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","content":[{"type":"content","content":{"type":"text","text":"ok"}}]}
{"sessionUpdate":"usage_update","used":1,"size":2}
{"sessionUpdate":"notice","severity":"info","title":"t"}
{"sessionUpdate":"current_mode_update","currentModeId":"plan"}
{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"compact","description":"d","input":{"hint":"h"}}]}"#;

    #[test]
    fn pieces_selection_substitution_validation_and_schema() {
        assert_eq!(split_pieces("abcdef", 3), ["ab", "cd", "ef"]);
        assert_eq!(split_pieces("ab", 3), ["a", "b"]);
        assert!(
            split_pieces("", 3).is_empty()
                && split_pieces("äöü€x", 3).concat() == "äöü€x"
                && split_pieces("abcdefg", 3).len() == 3
        );
        let sc = Scenario::parse(r#"{"default":[{"say":"d"}],"fix":[{"say":"f"}],"fix all":[{"say":"a"}],"_description":"x","_options":{"mcp":"skip"}}"#).unwrap();
        assert_eq!(sc.select("Please FIX this").unwrap().0, "fix");
        assert_eq!(sc.select("fix all of it").unwrap().0, "fix all");
        assert_eq!(sc.select("hello").unwrap().0, "default");
        assert_eq!(js(&sc.0, "mcp"), Some("skip"));
        let sub = substitute(
            &j!({"tool":{"args":{"old_string":"Line {{i}} of","n":3}}}),
            12,
        );
        assert_eq!(sub, j!({"tool":{"args":{"old_string":"Line 12 of","n":3}}}));
        for case in BAD.lines() {
            let (text, want) = case.split_once(" => ").unwrap();
            let err = Scenario::parse(text).unwrap_err();
            assert!(err.contains(want), "{text}: {err}");
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/agent");
        let mut count = 0;
        for path in std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()) {
            if path.extension().is_some_and(|x| x == "json") {
                let sc = load_sc(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                for u in ja(&sc.0["load_session"], "replay") {
                    let _: s::SessionNotification = de(j!({"sessionId":"fake","update":u}));
                }
                count += 1;
            }
        }
        assert!(count >= 6);
        let sess = Session(
            "fake".into(),
            PathBuf::from("/"),
            ["default".into(), "default".into(), "default".into()],
        );
        let m =
            j!({"currentModeId": "default", "availableModes": tbl_j(LEMMA_M, "id", "description")});
        let cfg = cfg_json(&j!({}), &sess);
        let nr: s::NewSessionResponse = de(j!({"sessionId":"fake","modes":m,"configOptions":cfg}));
        let lr: s::LoadSessionResponse = de(j!({"modes":m,"configOptions":cfg}));
        assert_eq!(nr.config_options.unwrap().len(), 3);
        assert_eq!(lr.config_options.unwrap().len(), 3);
        let perm = j!({"sessionId":"fake","toolCall":{"toolCallId":"t","title":"x","kind":"execute","status":"pending"},"options":tbl_j(BASH_O, "optionId", "kind")});
        assert_eq!(de::<s::RequestPermissionRequest>(perm).options.len(), 3);
        for raw in UPDS.lines() {
            let u: Value = serde_json::from_str(raw).unwrap();
            let _: s::SessionNotification = de(j!({"sessionId":"fake","update":u}));
        }
        let u = j!({"sessionUpdate":"config_option_update","configOptions":cfg});
        let _: s::SessionNotification = de(j!({"sessionId":"fake","update":u}));
    }
}
