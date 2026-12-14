//! Agent toolchain detection and ACP adapter installation (Claude, Pi, Codex, preset & custom ACP).

use crate::fsutil::program_file;
use lemma_config::{AgentBackend, AgentCfg, Paths};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub const ADAPTER_PACKAGE: &str = "@agentclientprotocol/claude-agent-acp";
pub const PI_ADAPTER_PACKAGE: &str = "@openma/pi-acp";
pub const CODEX_ADAPTER_PACKAGE: &str = "@agentclientprotocol/codex-acp";
pub const MIN_CLAUDE_VERSION: (u32, u32, u32) = (2, 1, 293);
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

struct Spec(
    &'static str,
    &'static str,
    fn(&AgentCfg) -> (&Path, &str),
    fn(Option<String>, String) -> ToolchainError,
);
const CLAUDE: Spec = Spec(
    ADAPTER_PACKAGE,
    "dist/index.js",
    |c| (&c.adapter_dir, &c.adapter_version),
    |found, wanted| ToolchainError::Adapter { found, wanted },
);
const PI: Spec = Spec(
    PI_ADAPTER_PACKAGE,
    "dist/bin.js",
    |c| (&c.pi_adapter_dir, &c.pi_adapter_version),
    |found, wanted| ToolchainError::PiAdapter { found, wanted },
);
const CODEX: Spec = Spec(
    CODEX_ADAPTER_PACKAGE,
    "dist/index.js",
    |c| (&c.codex_adapter_dir, &c.codex_adapter_version),
    |found, wanted| ToolchainError::CodexAdapter { found, wanted },
);

impl Spec {
    fn installed(&self, dir: &Path) -> Option<String> {
        let p = dir.join("node_modules").join(self.0).join("package.json");
        let text = match std::fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => return Some("unreadable".into()),
        };
        let v = serde_json::from_str::<serde_json::Value>(&text).ok();
        let ver = v.as_ref().and_then(|v| v.get("version")?.as_str());
        Some(ver.unwrap_or("unreadable").to_owned())
    }

    fn check(&self, cfg: &AgentCfg, paths: &Paths) -> Result<PathBuf, ToolchainError> {
        let (d, w) = (self.2)(cfg);
        let (dir, wanted) = (paths.expand(d), w.to_owned());
        match self.installed(&dir) {
            Some(f) if f == wanted => Ok(dir.join("node_modules").join(self.0).join(self.1)),
            found => Err((self.3)(found, wanted)),
        }
    }

    fn cmd_line(&self, cfg: &AgentCfg, paths: &Paths) -> String {
        let (d, v) = (self.2)(cfg);
        let d = paths.expand(d);
        format!(
            "npm i --prefix {} {}@{v} --omit=optional --no-audit --no-fund",
            d.display(),
            self.0
        )
    }

    fn install<F: Fn(&str) + 'static>(
        &'static self,
        cfg: &AgentCfg,
        paths: &Paths,
        env: &Env,
        cancel: &gio::Cancellable,
        on_line: F,
    ) -> impl Future<Output = Result<(), String>> + use<F> {
        use gio::prelude::*;
        use std::io::BufRead as _;
        let (d, v) = (self.2)(cfg);
        let (dir, ver) = (paths.expand(d), v.to_owned());
        let node = find_node(cfg, paths, env).map(|(p, _)| p);
        let npm = node.as_deref().and_then(|n| find_npm(n, env));
        let (search, cancel) = (env.path.clone(), cancel.clone());
        let pkg = format!("{}@{ver}", self.0);
        let args: Vec<OsString> = vec![
            "i".into(),
            "--prefix".into(),
            dir.as_os_str().to_owned(),
            pkg.into(),
            "--omit=optional".into(),
            "--no-audit".into(),
            "--no-fund".into(),
        ];
        async move {
            let node = node.ok_or("node was not found, so npm cannot run")?;
            let npm = npm.ok_or_else(|| format!("npm was not found next to {}", node.display()))?;
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            let head = node.parent().map(Path::to_path_buf).into_iter();
            let path = std::env::join_paths(head.chain(std::env::split_paths(&search)))
                .map_err(|e| e.to_string())?;
            let mut cmd = if npm.extension() == Some("js".as_ref()) {
                let mut c = std::process::Command::new(&node);
                c.arg(&npm);
                c
            } else {
                std::process::Command::new(&npm)
            };
            let err = |e: std::io::Error| format!("cannot run npm: {e}");
            let (r, w) = std::io::pipe().map_err(err)?;
            cmd.args(&args)
                .env("PATH", &path)
                .env("NO_UPDATE_NOTIFIER", "1")
                .env("npm_config_update_notifier", "false")
                .current_dir(&dir)
                .stdin(std::process::Stdio::null())
                .stdout(w.try_clone().map_err(err)?)
                .stderr(w);
            #[cfg(unix)]
            let (mut child, handler) = {
                use std::os::unix::process::CommandExt as _;
                cmd.process_group(0);
                let child = cmd.spawn().map_err(err)?;
                let pg = child.id();
                let h = cancel
                    .connect_cancelled_local(move |_| lemma_core::process::kill_process_group(pg));
                (child, h)
            };
            #[cfg(windows)]
            let (mut child, _guard, handler) = {
                let (child, job) = lemma_core::process::Job::spawn(&mut cmd).map_err(err)?;
                let job = std::sync::Arc::new(job);
                let k = job.clone();
                let h = cancel.connect_cancelled_local(move |_| k.terminate(1));
                (child, job, h)
            };
            drop(cmd);
            let (tx, rx) = async_channel::unbounded::<String>();
            std::thread::spawn(move || {
                for l in std::io::BufReader::new(r).split(b'\n').flatten() {
                    if tx
                        .send_blocking(String::from_utf8_lossy(&l).into_owned())
                        .is_err()
                    {
                        break;
                    }
                }
            });
            while let Ok(l) = rx.recv().await {
                on_line(l.trim_end_matches('\r'));
            }
            let st = gio::spawn_blocking(move || child.wait()).await;
            if let Some(h) = handler {
                cancel.disconnect_cancelled(h);
            }
            #[cfg(windows)]
            drop(_guard);
            if cancel.is_cancelled() {
                return Err("the installation was cancelled".into());
            }
            match st {
                Ok(Ok(s)) if s.success() => {}
                Ok(Ok(s)) => {
                    let c = s.code().map_or_else(|| "unknown".into(), |c| c.to_string());
                    return Err(format!("npm failed (exit status {c})"));
                }
                Ok(Err(e)) => return Err(format!("npm failed: {e}")),
                Err(_) => return Err("npm failed: its waiter panicked".into()),
            }
            match self.installed(&dir) {
                Some(f) if f == ver => Ok(()),
                Some(f) => Err(format!(
                    "npm finished, but the adapter is version {f} instead of {ver}"
                )),
                None => Err("npm finished, but the adapter was not installed".into()),
            }
        }
    }
}

macro_rules! adapter_api {
    ($cmd:ident, $inst:ident, $s:ident) => {
        pub fn $cmd(c: &AgentCfg, p: &Paths) -> String {
            $s.cmd_line(c, p)
        }
        pub fn $inst<F: Fn(&str) + 'static>(
            c: &AgentCfg,
            p: &Paths,
            e: &Env,
            x: &gio::Cancellable,
            f: F,
        ) -> impl Future<Output = Result<(), String>> + use<F> {
            $s.install(c, p, e, x, f)
        }
    };
}
adapter_api!(install_command_line, install_adapter, CLAUDE);
adapter_api!(pi_install_command_line, install_pi_adapter, PI);
adapter_api!(codex_install_command_line, install_codex_adapter, CODEX);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toolchain {
    pub node: PathBuf,
    pub claude: PathBuf,
    pub adapter_js: PathBuf,
    pub claude_version: Option<String>,
}
impl Toolchain {
    pub fn needs_claude_update(&self) -> bool {
        self.claude_version.as_deref().is_some_and(needs_update)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PiToolchain {
    pub node: PathBuf,
    pub adapter_js: PathBuf,
    pub pi: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolchainError {
    NodeNotFound,
    ClaudeNotFound,
    Adapter {
        found: Option<String>,
        wanted: String,
    },
    PiAdapter {
        found: Option<String>,
        wanted: String,
    },
    CodexAdapter {
        found: Option<String>,
        wanted: String,
    },
    ProgramNotFound {
        backend: AgentBackend,
        program: String,
    },
    NoCustomCommand,
    Other(String),
}

impl fmt::Display for ToolchainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ToolchainError::*;
        match self {
            NodeNotFound => f.write_str("node was not found (set agent.node in config.toml)"),
            ClaudeNotFound => f.write_str("claude was not found (set agent.claude in config.toml)"),
            Adapter { found, wanted }
            | PiAdapter { found, wanted }
            | CodexAdapter { found, wanted } => {
                let k = match self {
                    Adapter { .. } => "Claude",
                    PiAdapter { .. } => "Pi",
                    _ => "Codex",
                };
                match found {
                    None => write!(f, "the {k} ACP adapter {wanted} is not installed"),
                    Some(v) => write!(
                        f,
                        "the {k} ACP adapter is version {v}, but Lemma needs {wanted}"
                    ),
                }
            }
            ProgramNotFound {
                backend: b,
                program: p,
            } => {
                write!(
                    f,
                    "{p} was not found (set [agent.{}] command in config.toml)",
                    b.as_str()
                )
            }
            NoCustomCommand => {
                f.write_str("the custom agent has no command (set [agent.custom] command)")
            }
            Other(m) => f.write_str(m),
        }
    }
}
impl std::error::Error for ToolchainError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Env {
    pub path: OsString,
    pub config_file: Option<PathBuf>,
    pub mise_installs: PathBuf,
}

impl Env {
    pub fn from_process(paths: &Paths) -> Self {
        let mise = std::env::var_os("MISE_DATA_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| paths.home.join(".local/share/mise"));
        let config_file = crate::settings::SettingsFiles::locate(Some(paths)).map(|f| f.config);
        let path = std::env::var_os("PATH").unwrap_or_default();
        Self {
            path,
            config_file,
            mise_installs: mise.join("installs"),
        }
    }
}

static LAST: Mutex<Option<Result<Toolchain, ToolchainError>>> = Mutex::new(None);
pub fn last_result() -> Option<Result<Toolchain, ToolchainError>> {
    LAST.lock().ok().and_then(|l| l.clone())
}
pub fn clear_last_result() {
    if let Ok(mut l) = LAST.lock() {
        *l = None;
    }
}
fn record_err<T>(r: &Result<T, ToolchainError>) {
    if let Ok(mut l) = LAST.lock() {
        *l = r.as_ref().err().map(|e| Err(e.clone()));
    }
}

pub fn detect(cfg: &AgentCfg, paths: &Paths) -> Result<Toolchain, ToolchainError> {
    let res = detect_in(cfg, paths, &Env::from_process(paths));
    if let Ok(mut l) = LAST.lock() {
        *l = Some(res.clone());
    }
    res
}

pub fn detect_in(cfg: &AgentCfg, paths: &Paths, env: &Env) -> Result<Toolchain, ToolchainError> {
    let (node, n_cfg) = find_node(cfg, paths, env).ok_or(ToolchainError::NodeNotFound)?;
    let (i, h) = (&env.mise_installs, &paths.home);
    let cf = [
        i.join("claude/latest/claude"),
        i.join("claude/latest/bin/claude"),
        h.join(".local/bin/claude"),
        h.join(".claude/local/claude"),
    ];
    let (claude, c_cfg) = find_prog(
        &cfg.claude,
        "claude",
        paths,
        env,
        &cf,
        (&i.join("claude"), Path::new("claude")),
    )
    .ok_or(ToolchainError::ClaudeNotFound)?;
    let adapter_js = CLAUDE.check(cfg, paths)?;
    if !(n_cfg && c_cfg)
        && let Some(c) = &env.config_file
        && let Err(e) = store_paths(c, &node, &claude)
    {
        tracing::warn!("could not store the agent paths in {}: {e}", c.display());
    }
    let claude_version = claude_version(&claude);
    Ok(Toolchain {
        node,
        claude,
        adapter_js,
        claude_version,
    })
}

pub fn detect_pi(cfg: &AgentCfg, paths: &Paths) -> Result<PiToolchain, ToolchainError> {
    let res = detect_pi_in(cfg, paths, &Env::from_process(paths));
    record_err(&res);
    res
}

fn detect_pi_in(cfg: &AgentCfg, paths: &Paths, env: &Env) -> Result<PiToolchain, ToolchainError> {
    let (node, _) = find_node(cfg, paths, env).ok_or(ToolchainError::NodeNotFound)?;
    Ok(PiToolchain {
        node,
        adapter_js: PI.check(cfg, paths)?,
        pi: find_pi(paths, env),
    })
}

pub fn detect_agent(
    cfg: &AgentCfg,
    b: AgentBackend,
    paths: &Paths,
) -> Result<AgentCommand, ToolchainError> {
    let res = detect_agent_in(cfg, b, paths, &Env::from_process(paths));
    record_err(&res);
    res
}

fn detect_agent_in(
    cfg: &AgentCfg,
    backend: AgentBackend,
    paths: &Paths,
    env: &Env,
) -> Result<AgentCommand, ToolchainError> {
    let other = || ToolchainError::Other(format!("{} is not an ACP agent", backend.as_str()));
    let tbl = cfg.acp(backend).ok_or_else(other)?;
    let mut args: Vec<OsString> = tbl.args.iter().map(OsString::from).collect();
    let mut env_v: Vec<_> = tbl.env.iter().map(|(k, v)| (k.into(), v.into())).collect();
    let nf = |program: String| ToolchainError::ProgramNotFound { backend, program };
    let program = if !tbl.command.as_os_str().is_empty() {
        let mut c = tbl.command.components();
        let prog = if matches!((c.next(), c.next()), (Some(Component::Normal(_)), None)) {
            tbl.command.to_str().and_then(|n| find_tool(n, paths, env))
        } else {
            let p = paths.expand(&tbl.command);
            p.is_absolute().then(|| program_file(&p)).flatten()
        };
        prog.ok_or_else(|| nf(tbl.command.display().to_string()))?
    } else {
        match backend {
            AgentBackend::Pi => {
                let tc = detect_pi_in(cfg, paths, env)?;
                args.insert(0, tc.adapter_js.into());
                tc.node
            }
            AgentBackend::Codex => {
                let (node, _) = find_node(cfg, paths, env).ok_or(ToolchainError::NodeNotFound)?;
                if !tbl.env.contains_key("CODEX_PATH") {
                    let sa = paths
                        .home
                        .join(".codex/packages/standalone/current/bin/codex");
                    let codex = find_tool("codex", paths, env)
                        .or_else(|| program_file(&sa))
                        .ok_or_else(|| nf("codex".into()))?;
                    env_v.push(("CODEX_PATH".into(), codex.into()));
                }
                args.insert(0, CODEX.check(cfg, paths)?.into());
                node
            }
            AgentBackend::Custom => return Err(ToolchainError::NoCustomCommand),
            _ => {
                let (tool, preset): (&str, &[&str]) = match backend {
                    AgentBackend::Grok => ("grok", &["agent", "stdio"]),
                    AgentBackend::Gemini => ("gemini", &["--acp"]),
                    AgentBackend::OpenCode => ("opencode", &["acp"]),
                    AgentBackend::Copilot => ("copilot", &["--acp"]),
                    _ => {
                        return Err(ToolchainError::Other(format!(
                            "{} has no command",
                            backend.as_str()
                        )));
                    }
                };
                if args.is_empty() {
                    args = preset.iter().map(OsString::from).collect();
                }
                find_tool(tool, paths, env).ok_or_else(|| nf(tool.into()))?
            }
        }
    };
    Ok(AgentCommand {
        program,
        args,
        env: env_v,
    })
}

fn lookup(name: &str, env: &Env, fixed: &[PathBuf], vers: (&Path, &Path)) -> Option<PathBuf> {
    search_path(&env.path, name, &env.mise_installs)
        .or_else(|| fixed.iter().find_map(|p| program_file(p)))
        .or_else(|| newest_ver(vers.0, vers.1))
}

pub fn find_pi(_paths: &Paths, env: &Env) -> Option<PathBuf> {
    let i = &env.mise_installs;
    lookup(
        "pi",
        env,
        &[i.join("node/latest/bin/pi")],
        (&i.join("node"), Path::new("bin/pi")),
    )
}

fn find_tool(name: &str, paths: &Paths, env: &Env) -> Option<PathBuf> {
    let (i, h) = (&env.mise_installs, &paths.home);
    let fixed = [
        h.join(".local/bin").join(name),
        h.join(format!(".{name}/bin")).join(name),
        i.join("node/latest/bin").join(name),
        i.join(name).join("latest/bin").join(name),
        i.join(name).join("latest").join(name),
    ];
    let rel = Path::new("bin").join(name);
    lookup(name, env, &fixed, (&i.join("node"), &rel)).or_else(|| {
        let mut npm: Vec<_> = std::fs::read_dir(i)
            .ok()?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("npm-"))
            .filter_map(|e| program_file(&e.path().join("latest/node_modules/.bin").join(name)))
            .collect();
        npm.sort();
        npm.into_iter().next()
    })
}

fn find_node(cfg: &AgentCfg, p: &Paths, e: &Env) -> Option<(PathBuf, bool)> {
    let i = &e.mise_installs;
    let f = [i.join("node/latest/bin/node")];
    find_prog(
        &cfg.node,
        "node",
        p,
        e,
        &f,
        (&i.join("node"), Path::new("bin/node")),
    )
}

fn find_npm(node: &Path, env: &Env) -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(s) = node
        .parent()
        .map(|d| d.join(r"node_modules\npm\bin\npm-cli.js"))
        .filter(|p| p.is_file())
    {
        return Some(s);
    }
    let next = node.parent().and_then(|d| program_file(&d.join("npm")));
    next.or_else(|| search_path(&env.path, "npm", &env.mise_installs))
}

fn find_prog(
    cfg_p: &Path,
    name: &str,
    paths: &Paths,
    env: &Env,
    fixed: &[PathBuf],
    vers: (&Path, &Path),
) -> Option<(PathBuf, bool)> {
    if !cfg_p.as_os_str().is_empty() {
        let p = paths.expand(cfg_p);
        if p.is_absolute()
            && let Some(found) = program_file(&p)
        {
            return Some((found, true));
        }
        tracing::warn!(
            "agent: configured {name} {} is not executable; searching",
            p.display()
        );
    }
    let found = lookup(name, env, fixed, vers)?;
    Some((prefer_mise_latest(&found, &env.mise_installs), false))
}

fn search_path(search: &OsStr, name: &str, installs: &Path) -> Option<PathBuf> {
    let shims = installs.parent().map(|m| m.join("shims"));
    std::env::split_paths(search)
        .filter(|d| d.is_absolute() && shims.as_deref() != Some(d.as_path()))
        .find_map(|d| program_file(&d.join(name)))
}

fn newest_ver(dir: &Path, rel: &Path) -> Option<PathBuf> {
    let entry = |e: std::fs::DirEntry| {
        let v = parse_ver(&e.file_name().into_string().ok()?)?;
        Some((v, program_file(&e.path().join(rel))?))
    };
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(entry)
        .max_by_key(|(v, _)| *v)
        .map(|(_, p)| p)
}

fn prefer_mise_latest(path: &Path, installs: &Path) -> PathBuf {
    let try_latest = || -> Option<PathBuf> {
        let mut ps = path.strip_prefix(installs).ok()?.components();
        let (Some(Component::Normal(t)), Some(Component::Normal(v))) = (ps.next(), ps.next())
        else {
            return None;
        };
        if v == "latest" {
            return None;
        }
        let latest = installs.join(t).join("latest").join(ps.as_path());
        let a = lemma_core::canonicalize(&latest).ok()?;
        (lemma_core::canonicalize(path).ok().as_ref() == Some(&a)).then_some(latest)
    };
    try_latest().unwrap_or_else(|| path.to_path_buf())
}

fn store_paths(config: &Path, node: &Path, claude: &Path) -> Result<(), String> {
    let target = match std::fs::symlink_metadata(config) {
        Ok(m) if m.file_type().is_symlink() => lemma_core::canonicalize(config)
            .map_err(|e| format!("the config file is a symlink that cannot be followed: {e}"))?,
        _ => config.to_path_buf(),
    };
    let (text, perms) = match std::fs::metadata(&target) {
        Ok(m) if !m.is_file() => return Ok(()),
        Ok(m) => (
            std::fs::read_to_string(&target).map_err(|e| e.to_string())?,
            Some(m.permissions()),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), None),
        Err(e) => return Err(e.to_string()),
    };
    fn utf8(p: &Path) -> Result<&str, String> {
        p.to_str()
            .ok_or_else(|| format!("{} is not UTF-8", p.display()))
    }
    let text = lemma_config::set_string(&text, "agent", "node", utf8(node)?)?;
    let text = lemma_config::set_string(&text, "agent", "claude", utf8(claude)?)?;
    let dir = target.parent().ok_or("the config file has no directory")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    crate::fsutil::write_atomic_with_permissions(&target, text.as_bytes(), perms)
        .map_err(|e| e.to_string())
}

pub fn claude_version(path: &Path) -> Option<String> {
    if let Some(v) = lemma_core::canonicalize(path)
        .ok()
        .and_then(|c| version_in_layout(&c))
    {
        return Some(v);
    }
    let mut cmd = lemma_core::process::command(path);
    cmd.arg("--version");
    let out = lemma_core::process::run_with_timeout(&mut cmd, None, VERSION_TIMEOUT, None).ok()?;
    let ok = out.status.is_some_and(|s| s.success());
    let txt = ok.then(|| String::from_utf8(out.stdout).ok()).flatten()?;
    txt.split_whitespace()
        .find(|w| parse_ver(w).is_some())
        .map(str::to_owned)
}

fn version_in_layout(path: &Path) -> Option<String> {
    let ns: Vec<&str> = path
        .components()
        .map(|c| match c {
            Component::Normal(n) => n.to_str().unwrap_or(""),
            _ => "",
        })
        .collect();
    let is_c = |n: &str| matches!(n, "claude" | "claude-code");
    (1..ns.len()).rev().find_map(|i| {
        let p = ns[i - 1];
        let ours = is_c(p) || (p == "versions" && i >= 2 && is_c(ns[i - 2]));
        (ours && parse_ver(ns[i]).is_some()).then(|| ns[i].to_owned())
    })
}

fn parse_ver(text: &str) -> Option<(u32, u32, u32)> {
    let mut p = text.split('.');
    let mut next = || {
        let s = p.next()?;
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    let v = (next()?, next()?, next()?);
    p.next().is_none().then_some(v)
}

pub fn needs_update(version: &str) -> bool {
    parse_ver(version).is_some_and(|v| v < MIN_CLAUDE_VERSION)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &Path, rel: &str, body: &str) -> PathBuf {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
    fn pkg(dir: &Path, rel: &str, ver: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, format!(r#"{{"name":"x","version":"{ver}"}}"#)).unwrap();
    }

    #[test]
    fn versions_detect_store_and_acp() {
        assert_eq!(parse_ver("2.1.293"), Some((2, 1, 293)));
        for s in ["2.1", "2.1.293.4", "v2.1.293", "2.1.x"] {
            assert!(parse_ver(s).is_none());
        }
        assert!(needs_update("2.1.288") && !needs_update("2.1.293") && !needs_update("bad"));
        let lay = |s| version_in_layout(Path::new(s));
        assert_eq!(
            lay("/h/mise/installs/claude/2.1.296/claude").as_deref(),
            Some("2.1.296")
        );
        assert_eq!(
            lay("/h/.local/share/claude/versions/2.1.300").as_deref(),
            Some("2.1.300")
        );
        assert_eq!(lay("/h/mise/installs/node/22.11.0/claude"), None);
        let d = crate::fsutil::private_temp_dir("lemma-inst-all-").unwrap();
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let h = d.clone();
        let paths = Paths::from_vars(move |k| (k == "HOME").then(|| h.clone().into())).unwrap();
        let env = Env {
            path: d.join("bin").into(),
            config_file: Some(d.join("config/lemma/config.toml")),
            mise_installs: d.join(".local/share/mise/installs"),
        };
        let det = |c: &AgentCfg| detect_in(c, &paths, &env);
        let ag = |c: &AgentCfg, b| detect_agent_in(c, b, &paths, &env);
        let mut cfg = AgentCfg::default();
        assert_eq!(det(&cfg), Err(ToolchainError::NodeNotFound));
        let node = script(&d, "bin/node", "exit 0");
        assert_eq!(det(&cfg), Err(ToolchainError::ClaudeNotFound));
        let claude = script(&d, "bin/claude", "echo '2.1.296 (Claude Code)'");
        assert!(matches!(
            det(&cfg),
            Err(ToolchainError::Adapter { found: None, .. })
        ));
        let cp = ".local/share/lemma/acp/node_modules/@agentclientprotocol/claude-agent-acp/package.json";
        pkg(&d, cp, "0.89.1");
        let tc = det(&cfg).unwrap();
        assert_eq!(
            (&tc.node, &tc.claude, tc.claude_version.as_deref()),
            (&node, &claude, Some("2.1.296"))
        );
        script(&d, "bin/claude", "echo 2.1.288");
        assert!(det(&cfg).unwrap().needs_claude_update());
        assert_eq!(
            store_paths(Path::new("/dev/null"), Path::new("/n"), Path::new("/c")),
            Ok(())
        );
        let g = script(
            &d,
            ".local/share/mise/installs/npm-xai/latest/node_modules/.bin/grok",
            "exit 0",
        );
        assert_eq!(ag(&cfg, AgentBackend::Grok).unwrap().program, g);
        assert_eq!(
            ag(&cfg, AgentBackend::Custom),
            Err(ToolchainError::NoCustomCommand)
        );
        let goose = script(&d, "agents/goose", "exit 0");
        cfg.custom.command = "~/agents/goose".into();
        assert_eq!(ag(&cfg, AgentBackend::Custom).unwrap().program, goose);
        let codex = script(&d, ".codex/packages/standalone/current/bin/codex", "exit 0");
        let xp =
            ".local/share/lemma/acp-codex/node_modules/@agentclientprotocol/codex-acp/package.json";
        pkg(&d, xp, "2.2.2");
        let cc = ag(&cfg, AgentBackend::Codex).unwrap();
        assert_eq!(
            (cc.program, cc.env),
            (node, vec![("CODEX_PATH".into(), codex.into())])
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
