//! Agent backends (ACP over `futures_executor::block_on`, Messages API) + in-process MCP server.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc::SyncSender};

macro_rules! ret_if {
    ($c:expr) => {
        if $c {
            return;
        }
    };
    ($c:expr => $r:expr) => {
        if $c {
            return $r;
        }
    };
}
macro_rules! some_or {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return,
        }
    };
    ($e:expr => $r:expr) => {
        match $e {
            Some(v) => v,
            None => return $r,
        }
    };
}

mod acp;
pub mod keys;
pub mod mcp;
pub mod messages;
mod transport;

pub(crate) use acp::ELEVATED_MODES;
pub use acp::{INSTRUCTIONS_TAG, OFFERED_MODES, is_elevating_option};

#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    pub mcp_bridge: PathBuf,
    pub mcp_socket: PathBuf,
    pub mcp_token: String,
    pub system_prompt_append: String,
    pub raw_log: Option<PathBuf>,
    pub flavor: AcpFlavor,
    pub load_session: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AcpFlavor {
    #[default]
    Claude,
    Generic,
}

impl AcpFlavor {
    pub fn offers_mode(self, mode: &str) -> bool {
        match self {
            Self::Claude => OFFERED_MODES.contains(&mode),
            Self::Generic => !mode.is_empty() && !ELEVATED_MODES.contains(&mode),
        }
    }
}

pub const LOGIN_REQUIRED: &str = "(the agent needs a login)";
pub fn needs_login(message: &str) -> bool {
    message.contains(LOGIN_REQUIRED)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptBlock {
    Text(String),
    Resource {
        uri: String,
        mime: String,
        text: String,
    },
    Image {
        uri: String,
        mime: String,
        data: Vec<u8>,
    },
    Document {
        uri: String,
        mime: String,
        data: Vec<u8>,
    },
}

impl PromptBlock {
    pub fn file_name(uri: &str) -> String {
        let path = uri.split(['#', '?']).next().unwrap_or(uri);
        match path.rsplit('/').next() {
            Some(name) if !name.is_empty() => percent_decode(name),
            _ => uri.to_owned(),
        }
    }
}

fn percent_decode(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
    let hex = |idx| b.get(idx).copied().and_then(|c| (c as char).to_digit(16));
    while i < b.len() {
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (hex(i + 1), hex(i + 2))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentCmd {
    Prompt(Vec<PromptBlock>),
    Cancel,
    Permission {
        request: u64,
        option_id: Option<String>,
    },
    SetMode(String),
    SetConfig {
        id: String,
        value: String,
    },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigOpt {
    pub id: String,
    pub name: String,
    pub current: String,
    pub values: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermOption {
    pub id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentEvent {
    Ready {
        session: String,
        agent: String,
        modes: Vec<(String, String)>,
        mode: String,
        options: Vec<ConfigOpt>,
        loadable: bool,
    },
    MessageChunk(String),
    ThoughtChunk(String),
    ToolCall {
        id: String,
        title: String,
        kind: String,
        status: ToolStatus,
    },
    ToolUpdate {
        id: String,
        title: Option<String>,
        status: Option<ToolStatus>,
    },
    Plan(Vec<(String, String)>),
    Commands(Vec<(String, String)>),
    ModeChanged(String),
    ConfigChanged(Vec<ConfigOpt>),
    Permission {
        request: u64,
        title: String,
        options: Vec<PermOption>,
    },
    PermissionWithdrawn {
        request: u64,
    },
    TurnEnded(StopReason),
    Error(String),
    Exited(Option<i32>),
    Usage {
        used: u64,
        size: u64,
    },
    Notice(String),
    Cost {
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        usd_estimate: Usd,
    },
}

/// US dollars in millionths (integer so events stay `Eq`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Usd(pub u64);

impl Usd {
    #[allow(clippy::cast_precision_loss)]
    pub fn dollars(self) -> f64 {
        self.0 as f64 / 1e6
    }
}
impl std::ops::Add for Usd {
    type Output = Self;
    fn add(self, o: Self) -> Self {
        Self(self.0.saturating_add(o.0))
    }
}
impl std::ops::AddAssign for Usd {
    fn add_assign(&mut self, o: Self) {
        *self = *self + o;
    }
}
impl std::fmt::Display for Usd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 >= 1_000_000 {
            write!(f, "${:.2}", self.dollars())
        } else {
            write!(f, "${:.4}", self.dollars())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorRequest {
    ReadFile {
        path: PathBuf,
        offset: Option<u32>,
        limit: Option<u32>,
    },
    Edit {
        path: PathBuf,
        old_string: String,
        new_string: String,
        replace_all: bool,
    },
    Write {
        path: PathBuf,
        content: String,
    },
    ListFiles,
    Outline {
        path: Option<PathBuf>,
    },
    Compile,
    Diagnostics {
        path: Option<PathBuf>,
    },
    Selection,
    RenderPage {
        page: u32,
    },
    ReviewState,
    ReadText {
        path: PathBuf,
        line: Option<u32>,
        limit: Option<u32>,
    },
    WriteText {
        path: PathBuf,
        content: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolContent {
    Text(String),
    Png(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolReply {
    pub content: Vec<ToolContent>,
    pub is_error: bool,
}

pub struct ToolCall {
    pub call: u64,
    pub req: EditorRequest,
    pub reply: SyncSender<ToolReply>,
}

pub struct AgentHandle {
    pub cmd: async_channel::Sender<AgentCmd>,
    pub events: async_channel::Receiver<AgentEvent>,
    pub tools: async_channel::Receiver<ToolCall>,
}

pub fn spawn(cfg: AgentConfig) -> io::Result<AgentHandle> {
    acp::spawn(cfg)
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub(crate) struct RawLog(Arc<Mutex<File>>);

impl RawLog {
    pub(crate) fn create(path: &Path) -> io::Result<Self> {
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(true).write(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let file = opts.open(path)?;
        #[cfg(unix)]
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(Self(Arc::new(Mutex::new(file))))
    }
    pub(crate) fn line(&self, dir: &str, line: &str) {
        let _ = writeln!(lock(&self.0), "{dir} {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::PromptBlock;
    #[test]
    fn file_names_of_uris() {
        for (u, w) in [
            ("file:///p/fig.png", "fig.png"),
            ("file:///p/my%20fig%C3%A9.pdf#page=2", "my figé.pdf"),
            ("file:///p/100%.txt", "100%.txt"),
            ("", ""),
            ("file:///p/", "file:///p/"),
        ] {
            assert_eq!(PromptBlock::file_name(u), w);
        }
    }
}
