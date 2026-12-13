//! Schema and defaults of `~/.config/lemma/config.toml`.
//!
//! The crate never touches the file system: the app reads the file and passes the text to
//! [`parse`], and [`Paths`] only computes the XDG locations from environment variables
//! ([`Paths::from_vars`] takes the lookup as a function, for tests).
//!
//! Every section and every key is optional, so an empty or partial file is valid: whatever is
//! missing takes the value of [`Config::default`]. Unknown sections and keys are errors, so a typo
//! is reported instead of being silently ignored.
//!
//! ```toml
//! [editor]
//! vim = true
//! font = "JetBrains Mono 12"
//!
//! [keys]
//! "win.build" = "<Control><Shift>b"
//! ```
//!
//! Besides `config.toml`, the user's `prompts.toml` (agent quick actions, [`parse_prompts`]) and
//! `snippets.toml` (parsed by `lemma-snippets`) live in the same directory. [`set_string`] and
//! [`set_value`] edit one value of a config file's text without disturbing the rest of it
//! (comments, order); [`remove_key`] deletes one, so it takes its default again.

mod edit;
mod paths;
mod prompts;

pub use edit::{ConfigValue, remove_key, set_string, set_value};
pub use paths::{Paths, expand_tilde};
pub use prompts::{
    PromptContext, PromptTemplate, PromptVars, default_prompts, find_prompt, merge_prompts,
    parse_prompts,
};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The whole configuration file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub editor: EditorCfg,
    pub build: BuildCfg,
    pub pdf: PdfCfg,
    pub agent: AgentCfg,
    pub spell: SpellCfg,
    pub keys: KeysCfg,
    pub typing: TypingCfg,
    pub completion: CompletionCfg,
    pub vim: VimCfg,
    pub history: HistoryCfg,
    // M3 (WP3.0)
    pub outline: OutlineCfg,
    pub preview: PreviewCfg,
    pub lint: LintCfg,
    pub status: StatusCfg,
    pub git: GitCfg,
    pub session: SessionCfg,
    pub references: ReferencesCfg,
}

/// The default editor font: Pango's `Monospace`, except on Windows, where that alias names
/// Courier New and Consolas (there since Windows Vista) is the system's own monospaced font.
pub const DEFAULT_FONT: &str = if cfg!(windows) {
    "Consolas 11"
} else {
    "Monospace 11"
};

/// `[editor]`: the text view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditorCfg {
    /// Vim emulation (GtkSourceView's VimIMContext) on start-up.
    pub vim: bool,
    /// Pango font description, e.g. `"Monospace 11"`.
    pub font: String,
    /// GtkSourceView style scheme id used with a light system style.
    pub scheme_light: String,
    /// GtkSourceView style scheme id used with a dark system style.
    pub scheme_dark: String,
    /// Extra math environments on top of the VimTeX rules (scanner, M2).
    pub math_envs: Vec<String>,
    /// Soft-wrap long lines.
    pub wrap: bool,
    /// Opacity, in percent, of the background tint the scanner highlighter gives math (its
    /// colour is the style scheme's `def:special-constant`); 0 turns the tint off.
    pub math_tint: u8,
    /// Show a dim `(3.2)` at the end of each line holding a `\label`, from the `.aux` file
    /// (M3).
    pub equation_numbers: bool,
    /// Show hover popovers when the pointer rests on a reference, citation, macro or formula
    /// (M3). `K` in Vim normal mode and Alt+K show them at the cursor either way.
    pub hover: bool,
    /// The GTK renderer, chosen at start-up (M5); the `GSK_RENDERER` environment variable wins
    /// when it is set.
    pub renderer: Renderer,
    /// Save edited documents by themselves (M5, WP5.5): never, when the window loses the focus,
    /// or two seconds after the last change.
    pub autosave: Autosave,
    /// Keep a copy of the unsaved text of each edited document in the state directory (a few
    /// seconds after the last change, and when the window loses the focus), so that a crash, a
    /// kill or a logout does not lose it: the document offers it again when it next opens.
    pub recovery: bool,
    /// Extra pixels of spacing between lines (`0..=12`, clamped).
    #[serde(deserialize_with = "deserialize_line_spacing")]
    pub line_spacing: u8,
    /// Show a vertical right-margin guide at [`Self::right_margin_position`].
    pub show_right_margin: bool,
    /// Column of the right-margin guide (`40..=160`, clamped).
    #[serde(deserialize_with = "deserialize_right_margin_position")]
    pub right_margin_position: u32,
}

/// Maximum `[editor] line_spacing` (extra pixels between lines).
pub const MAX_LINE_SPACING: u8 = 12;
/// Minimum `[editor] right_margin_position` (columns).
pub const MIN_RIGHT_MARGIN: u32 = 40;
/// Maximum `[editor] right_margin_position` (columns).
pub const MAX_RIGHT_MARGIN: u32 = 160;

fn deserialize_line_spacing<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(u8::deserialize(deserializer)?.min(MAX_LINE_SPACING))
}

fn deserialize_right_margin_position<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(u32::deserialize(deserializer)?.clamp(MIN_RIGHT_MARGIN, MAX_RIGHT_MARGIN))
}

/// `[editor] autosave` (WP5.5): when Lemma saves edited documents without being asked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Autosave {
    /// Only Ctrl+S, `:w` and builds save.
    #[default]
    Off,
    /// When the window loses the keyboard focus.
    Focus,
    /// Two seconds after the last change.
    Idle,
}

impl Autosave {
    /// Every value, in the order Preferences lists them.
    pub const ALL: [Autosave; 3] = [Self::Off, Self::Focus, Self::Idle];

    /// The value in `config.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Focus => "focus",
            Self::Idle => "idle",
        }
    }
}

/// `[editor] renderer`: how GTK draws the windows (read at start-up only).
///
/// `auto` is cairo, from measurements of the release build on a Wayland desktop: against GTK's
/// default Vulkan renderer it needs about 27 MB less (no GPU driver stack) and shows the first
/// frame about 140 ms sooner, types as fast (≤ 3 ms of work per keystroke at p99), and still
/// scrolls the PDF at 60 fps, though with less headroom (13–18 ms a frame against Vulkan's 2 ms).
/// `vulkan` suits large or HiDPI screens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Renderer {
    /// Lemma's choice: cairo.
    #[default]
    Auto,
    /// GTK's software renderer: the least memory and the quickest start.
    Cairo,
    /// GTK's Vulkan renderer.
    Vulkan,
    /// GTK's OpenGL renderer (`ngl`).
    Gl,
}

impl Renderer {
    /// The value for `GSK_RENDERER`.
    pub fn gsk_name(self) -> &'static str {
        match self {
            Self::Auto | Self::Cairo => "cairo",
            Self::Vulkan => "vulkan",
            Self::Gl => "ngl",
        }
    }
}

impl Default for EditorCfg {
    fn default() -> Self {
        Self {
            vim: false,
            font: DEFAULT_FONT.into(),
            scheme_light: "Adwaita".into(),
            scheme_dark: "Adwaita-dark".into(),
            math_envs: Vec::new(),
            wrap: true,
            math_tint: 6,
            equation_numbers: true,
            hover: true,
            renderer: Renderer::Auto,
            autosave: Autosave::Off,
            recovery: true,
            line_spacing: 0,
            show_right_margin: false,
            right_margin_position: 80,
        }
    }
}

/// `[build] compiler`: which compiler driver builds pdfLaTeX documents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildCompiler {
    /// Use rsT (`rstex`) for pdfLaTeX when it is installed, otherwise fall back to `latexmk`.
    /// LuaLaTeX, XeLaTeX and projects with a `latexmkrc` always use `latexmk`.
    #[default]
    Auto,
    /// Use rsT (`rstex`) for pdfLaTeX documents (failing if it is not installed).
    /// LuaLaTeX, XeLaTeX and projects with a `latexmkrc` still use `latexmk`.
    Rstex,
    /// Always use `latexmk`.
    Latexmk,
}

impl BuildCompiler {
    /// Every value, in the order Preferences lists them.
    pub const ALL: [BuildCompiler; 3] = [Self::Auto, Self::Rstex, Self::Latexmk];

    /// The value in `config.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Rstex => "rstex",
            Self::Latexmk => "latexmk",
        }
    }
}

/// `[build]`: rsT (`rstex`) and latexmk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BuildCfg {
    /// Build after every save (Ctrl+S, `:w`).
    pub on_save: bool,
    /// Build when an agent turn that changed files ends.
    pub on_agent_turn_end: bool,
    /// Output directory, relative to the root document's directory.
    pub outdir: String,
    /// After a build that wrote a PDF, copy it out of `outdir` next to the root document, so
    /// the `main.pdf` beside `main.tex` is always the newest.
    pub copy_pdf: bool,
    /// Precompile the root's preamble (pdflatex under latexmk), so that a build loads its
    /// packages once instead of on every save, until the preamble changes. Unused under rsT,
    /// which checkpoints preambles natively.
    pub fast_preamble: bool,
    /// Builds running longer than this are killed.
    pub timeout_s: u64,
    /// Which compiler driver to use for pdfLaTeX documents (`auto`, `rstex`, `latexmk`).
    pub compiler: BuildCompiler,
    /// The rsT (`rstex`) executable (looked up in `PATH` or beside Lemma when relative).
    pub rstex: PathBuf,
    /// The latexmk executable (looked up in `PATH` when relative).
    pub latexmk: PathBuf,
}

impl Default for BuildCfg {
    fn default() -> Self {
        Self {
            on_save: true,
            on_agent_turn_end: true,
            outdir: ".build".into(),
            copy_pdf: true,
            fast_preamble: true,
            timeout_s: 180,
            compiler: BuildCompiler::Auto,
            rstex: "rstex".into(),
            latexmk: "latexmk".into(),
        }
    }
}

/// `[pdf]`: the preview pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PdfCfg {
    /// Size cap of the rendered-page cache in MiB. A change applies to windows opened after it
    /// (the other `[pdf]` keys apply at once when config.toml is reloaded).
    pub cache_mib: u32,
    /// Invert page colours while the system style is dark.
    pub dark_invert: bool,
    /// Forward-sync to the cursor line while typing.
    pub follow_cursor: bool,
    /// Show the strip of page thumbnails and bookmarks at the left of the PDF preview (M3; the
    /// button in the preview's toolbar toggles it for the session).
    pub thumbnails: bool,
    /// Trim empty page margins in the PDF preview.
    pub trim_margins: bool,
}

impl Default for PdfCfg {
    fn default() -> Self {
        Self {
            cache_mib: 48,
            dark_invert: true,
            follow_cursor: false,
            thumbnails: false,
            trim_margins: false,
        }
    }
}

/// `[agent]`: the ACP agent (M2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentCfg {
    /// Absolute path of `node`; empty means "auto-detect once and store".
    pub node: PathBuf,
    /// Absolute path of `claude`; empty means "auto-detect once and store".
    pub claude: PathBuf,
    /// npm prefix of the ACP adapter install (`~` is expanded with [`expand_tilde`]).
    pub adapter_dir: PathBuf,
    /// Adapter version installed by the in-app action.
    pub adapter_version: String,
    /// Save dirty project buffers before each prompt.
    pub save_before_prompt: bool,
    /// Cap of the per-turn snapshot of closed project files, in MiB.
    pub snapshot_cap_mib: u32,
    /// Stop an ACP agent's processes after this many idle minutes, to free their memory (M5;
    /// 0: never; the API backend runs inside Lemma and is never stopped). The agent is idle
    /// between turns; it is kept while a permission request waits, the prompt box has text, or
    /// the agent pane is shown in the focused window. The next prompt (or showing the pane)
    /// starts it again: an agent that can load sessions (ACP `session/load`, as Claude Code's
    /// adapter can) continues the conversation, with the mode, model and effort it had; one
    /// that cannot is stopped only while no prompt went to it.
    pub idle_stop_min: u32,
    /// Send a desktop notification when a turn ends while the window is not focused.
    pub notify_on_turn_end: bool,
    /// The session mode chosen when the agent starts: `"default"` or `"plan"` (the only modes
    /// Lemma offers; anything else is treated as `"default"`).
    pub default_mode: String,
    /// The `model` config option to select when the agent starts (an option value such as
    /// `"opus"`); empty keeps the agent's default.
    pub model: String,
    /// The `effort` config option to select when the agent starts (`"low"` … `"max"`); empty
    /// keeps the agent's default.
    pub effort: String,
    /// Which agent the pane talks to (M5): Claude Code through its ACP adapter, the Anthropic
    /// API with the user's key, or another ACP agent (Pi, Codex, Grok Build, …).
    pub backend: AgentBackend,
    /// npm prefix of the Pi ACP adapter install (`~` is expanded with [`expand_tilde`]).
    pub pi_adapter_dir: PathBuf,
    /// Pi ACP adapter version (`@openma/pi-acp`) installed by the in-app action.
    pub pi_adapter_version: String,
    /// npm prefix of the Codex ACP adapter install (`~` is expanded with [`expand_tilde`]).
    pub codex_adapter_dir: PathBuf,
    /// Codex ACP adapter version (`@agentclientprotocol/codex-acp`) installed by the in-app
    /// action.
    pub codex_adapter_version: String,
    /// `[agent.pi]`: how the Pi backend starts (see [`AcpAgentCfg`]).
    pub pi: AcpAgentCfg,
    /// `[agent.codex]`: how the Codex backend starts.
    pub codex: AcpAgentCfg,
    /// `[agent.grok]`: how the Grok Build backend starts.
    pub grok: AcpAgentCfg,
    /// `[agent.gemini]`: how the Gemini CLI backend starts.
    pub gemini: AcpAgentCfg,
    /// `[agent.opencode]`: how the OpenCode backend starts.
    pub opencode: AcpAgentCfg,
    /// `[agent.copilot]`: how the GitHub Copilot CLI backend starts.
    pub copilot: AcpAgentCfg,
    /// `[agent.custom]`: any other agent that speaks ACP on stdio (it needs a `command`).
    pub custom: AcpAgentCfg,
}

impl AgentCfg {
    /// The `[agent.<backend>]` table of `backend`; `None` for Claude Code and the API, which
    /// have none.
    pub fn acp(&self, backend: AgentBackend) -> Option<&AcpAgentCfg> {
        match backend {
            AgentBackend::Claude | AgentBackend::Api => None,
            AgentBackend::Pi => Some(&self.pi),
            AgentBackend::Codex => Some(&self.codex),
            AgentBackend::Grok => Some(&self.grok),
            AgentBackend::Gemini => Some(&self.gemini),
            AgentBackend::OpenCode => Some(&self.opencode),
            AgentBackend::Copilot => Some(&self.copilot),
            AgentBackend::Custom => Some(&self.custom),
        }
    }

    /// The `model` option to select when `backend` starts: its table's `model`, else
    /// [`AgentCfg::model`].
    pub fn model_for(&self, backend: AgentBackend) -> &str {
        self.acp(backend)
            .map(|t| t.model.as_str())
            .filter(|m| !m.is_empty())
            .unwrap_or(&self.model)
    }

    /// The effort to select when `backend` starts: its table's `effort`, else
    /// [`AgentCfg::effort`].
    pub fn effort_for(&self, backend: AgentBackend) -> &str {
        self.acp(backend)
            .map(|t| t.effort.as_str())
            .filter(|e| !e.is_empty())
            .unwrap_or(&self.effort)
    }
}

/// `[agent.<backend>]`: how Lemma starts an ACP agent other than Claude Code. Every key is
/// optional; an empty table keeps the backend's own way of starting.
///
/// ```toml
/// [agent.grok]
/// args = ["agent", "stdio", "--debug"]
/// model = "grok-4.7-build-fast"
///
/// [agent.custom]
/// name = "Goose"
/// command = "goose"
/// args = ["acp"]
/// env = { GOOSE_MODE = "approve" }
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AcpAgentCfg {
    /// The program that speaks ACP on stdin/stdout (`~` is expanded; a bare name is looked up
    /// in `PATH`). Empty: the backend's own (for Pi and Codex node with the adapter Lemma
    /// installs, for the others their command line tool). The custom agent needs one.
    pub command: PathBuf,
    /// Its arguments. With `command` empty: the backend's when empty (`grok agent stdio`,
    /// `gemini --acp`, …), else they replace them (after the script, for an npm adapter).
    pub args: Vec<String>,
    /// Environment variables set for the agent.
    pub env: BTreeMap<String, String>,
    /// The name Lemma shows; empty: the backend's ("Grok Build", "Custom agent", …).
    pub name: String,
    /// The `model` option to select when the agent starts; empty: [`AgentCfg::model`].
    pub model: String,
    /// The reasoning effort to select when the agent starts; empty: [`AgentCfg::effort`].
    pub effort: String,
}

/// `[agent] backend`: the agent behind the pane (M5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentBackend {
    /// Claude Code through `@agentclientprotocol/claude-agent-acp`.
    #[default]
    Claude,
    /// The Anthropic Messages API with the user's API key.
    Api,
    /// The pi coding agent through `@openma/pi-acp`.
    Pi,
    /// OpenAI's Codex CLI through `@agentclientprotocol/codex-acp`.
    Codex,
    /// xAI's Grok Build (`grok agent stdio`).
    Grok,
    /// Google's Gemini CLI (`gemini --acp`).
    Gemini,
    /// OpenCode (`opencode acp`).
    #[serde(rename = "opencode")]
    OpenCode,
    /// The GitHub Copilot CLI (`copilot --acp`).
    Copilot,
    /// Any other ACP agent, from `[agent.custom]`.
    Custom,
}

impl AgentBackend {
    /// Every backend, in the order the picker lists them.
    pub const ALL: [AgentBackend; 9] = [
        Self::Claude,
        Self::Api,
        Self::Pi,
        Self::Codex,
        Self::Grok,
        Self::Gemini,
        Self::OpenCode,
        Self::Copilot,
        Self::Custom,
    ];

    /// The value in `config.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Api => "api",
            Self::Pi => "pi",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Gemini => "gemini",
            Self::OpenCode => "opencode",
            Self::Copilot => "copilot",
            Self::Custom => "custom",
        }
    }
}

impl Default for AgentCfg {
    fn default() -> Self {
        Self {
            node: PathBuf::new(),
            claude: PathBuf::new(),
            adapter_dir: "~/.local/share/lemma/acp".into(),
            adapter_version: "0.89.1".into(),
            save_before_prompt: true,
            snapshot_cap_mib: 4,
            idle_stop_min: 10,
            notify_on_turn_end: true,
            default_mode: "default".into(),
            model: String::new(),
            effort: String::new(),
            backend: AgentBackend::Claude,
            pi_adapter_dir: "~/.local/share/lemma/acp-pi".into(),
            pi_adapter_version: "0.1.7".into(),
            codex_adapter_dir: "~/.local/share/lemma/acp-codex".into(),
            codex_adapter_version: "2.2.2".into(),
            pi: AcpAgentCfg::default(),
            codex: AcpAgentCfg::default(),
            grok: AcpAgentCfg::default(),
            gemini: AcpAgentCfg::default(),
            opencode: AcpAgentCfg::default(),
            copilot: AcpAgentCfg::default(),
            custom: AcpAgentCfg::default(),
        }
    }
}

/// `[spell]`: libspelling.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpellCfg {
    pub enabled: bool,
    /// Enchant language tag.
    pub language: String,
    /// Plain word lists (one word per line) whose words are never flagged; `~` is expanded.
    pub word_lists: Vec<PathBuf>,
}

impl Default for SpellCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            language: "en_US".into(),
            word_lists: Vec::new(),
        }
    }
}

/// `[typing]`: typing helpers (§5 "Pairing", "Snippets"); each applies in Vim insert mode and
/// in plain editing, never to pastes, undo/redo, agent or review edits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TypingCfg {
    /// Close `{`, `[`, `(` (in math also `\{` and `\left(`), type over closing characters, and
    /// delete an empty pair with Backspace.
    pub autopair: bool,
    /// `$` pairs to `$$` in text, types over a closing `$`, never pairs after `\`.
    pub smart_dollar: bool,
    /// Insert `\end{x}` when `}` completes an unclosed `\begin{x}`, or on Enter after it.
    pub auto_end: bool,
    /// Enter in itemize/enumerate/description continues with `\item `; Enter on an empty item
    /// leaves the list.
    pub item_on_enter: bool,
    /// Expand automatic snippets (`ff` → `\frac{}{}` in math, …) as they are typed.
    pub autosnippets: bool,
    /// Typing replacements: `...` typed in text becomes `\dots` (not in math, arguments,
    /// comments or verbatim text, and not after a backslash: `\.` is the dot accent). One undo
    /// gives back the three dots.
    pub replacements: bool,
}

impl Default for TypingCfg {
    fn default() -> Self {
        Self {
            autopair: true,
            smart_dollar: true,
            auto_end: true,
            item_on_enter: true,
            autosnippets: true,
            replacements: false,
        }
    }
}

/// `[completion]`: the completion popup (§5 "Completion").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompletionCfg {
    /// Open the popup by itself while typing a word in text (commands, references and
    /// citations always open it).
    pub auto: bool,
    /// Shortest word, in characters, that opens the popup by itself.
    pub min_word: u32,
    /// Most proposals shown.
    pub max_items: u32,
}

impl Default for CompletionCfg {
    fn default() -> Self {
        Self {
            auto: true,
            min_word: 2,
            max_items: 50,
        }
    }
}

/// The Vim normal-mode key sequences of [`VimCfg::normal`] and the actions they run.
///
/// `gd` (go to the definition of the reference, citation, file or macro under the cursor) and
/// `K` (its hover popover at the cursor) are M3's; `]e` / `[e` go to the next / previous build
/// problem (Vim itself has no `]e`).
pub const DEFAULT_VIM_NORMAL: &[(&str, &str)] = &[
    ("]h", "win.review-next"),
    ("[h", "win.review-prev"),
    ("ga", "win.review-accept"),
    ("gr", "win.review-reject"),
    ("<Space>a", "win.agent-focus"),
    ("gd", "win.goto-definition"),
    ("K", "win.show-hover"),
    ("]e", "win.problem-next"),
    ("[e", "win.problem-prev"),
];

/// `[vim]`: Lemma's own Vim normal-mode mappings, on top of GtkSourceView's Vim emulation.
///
/// ```toml
/// [vim.normal]
/// "<Space>a" = "win.agent-focus"   # key sequence = detailed action name
/// "gr" = ""                        # an empty string removes a default mapping
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VimCfg {
    /// Overrides of [`DEFAULT_VIM_NORMAL`]: key sequence (Vim notation, `<Space>`, `<Leader>`
    /// is not special) → action name; use [`VimCfg::normal_bindings`] for the effective map.
    pub normal: BTreeMap<String, String>,
}

impl VimCfg {
    /// The effective normal-mode mappings: [`DEFAULT_VIM_NORMAL`] with the overrides applied
    /// (an empty action removes a mapping).
    pub fn normal_bindings(&self) -> BTreeMap<String, String> {
        let mut map: BTreeMap<String, String> = DEFAULT_VIM_NORMAL
            .iter()
            .map(|(k, a)| ((*k).to_owned(), (*a).to_owned()))
            .collect();
        for (keys, action) in &self.normal {
            if action.is_empty() {
                map.remove(keys);
            } else {
                map.insert(keys.clone(), action.clone());
            }
        }
        map
    }
}

/// `[history]`: local history, content-addressed snapshots of project files taken on save and
/// before every agent turn (QoL P1), kept in `state_dir/history/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryCfg {
    pub enabled: bool,
    /// Size cap of a project's history, in MiB; the oldest entries go first.
    pub max_mib: u32,
    /// Entries older than this many days are deleted.
    pub max_days: u32,
    /// At most one save entry per file in this many seconds.
    pub min_interval_s: u32,
}

impl Default for HistoryCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            max_mib: 200,
            max_days: 30,
            min_interval_s: 60,
        }
    }
}

/// `[outline]`: the Outline page of the sidebar (M3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutlineCfg {
    /// Select the row of the section the cursor is in (the editor is never scrolled by it).
    pub follow_cursor: bool,
}

impl Default for OutlineCfg {
    fn default() -> Self {
        Self {
            follow_cursor: true,
        }
    }
}

/// `[preview]`: hover popovers and the rendered math preview (M3, ARCHITECTURE §5 "Math hover
/// preview").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreviewCfg {
    /// Render the formula under the pointer in a hover popover.
    pub math_hover: bool,
    /// How long the pointer must rest before any hover popover appears, in milliseconds.
    pub delay_ms: u32,
    /// Rendered formulas kept in memory (an LRU cache).
    pub cache: u32,
    /// While the cursor is inside math (inline or display) in insert mode, render the formula
    /// in a small card below it after a pause in typing.
    pub live: bool,
    /// Environments that are not math for the scanner but are previewed as a whole, like math
    /// (`tikzcd` diagrams).
    pub envs: Vec<String>,
}

impl Default for PreviewCfg {
    fn default() -> Self {
        Self {
            math_hover: true,
            delay_ms: 300,
            cache: 64,
            live: true,
            envs: vec!["tikzcd".into()],
        }
    }
}

/// `[lint]`: chktex warnings in the Problems page (M3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LintCfg {
    /// Run chktex after saves (quietly off when chktex is not installed).
    pub chktex: bool,
    /// chktex warning numbers never shown.
    pub disabled: Vec<u32>,
    /// chktex warning numbers shown even though Lemma silences them by default (the noisiest
    /// ones).
    pub enabled: Vec<u32>,
}

impl Default for LintCfg {
    fn default() -> Self {
        Self {
            chktex: true,
            disabled: Vec::new(),
            enabled: Vec::new(),
        }
    }
}

/// `[status]`: optional status-bar items (M3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StatusCfg {
    /// The word count of the document (texcount after each successful build).
    pub word_count: bool,
}

impl Default for StatusCfg {
    fn default() -> Self {
        Self { word_count: true }
    }
}

/// `[git]`: git integration (M3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitCfg {
    /// Mark lines added, changed and deleted relative to `HEAD` in a thin gutter bar.
    pub gutter: bool,
}

impl Default for GitCfg {
    fn default() -> Self {
        Self { gutter: true }
    }
}

/// `[session]`: the open tabs, positions and panel layout of each project (M3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionCfg {
    /// Save the session of a project and restore it when a file of that project is opened;
    /// `lemma` without a FILE reopens the project and file that were open last.
    pub restore: bool,
}

impl Default for SessionCfg {
    fn default() -> Self {
        Self { restore: true }
    }
}

/// `[references]`: local paper library and Zotero integration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReferencesCfg {
    /// Extra `.bib` library files (e.g. a Better BibTeX export from Zotero) shown in the
    /// References sidebar alongside the project's own `.bib` files.
    pub library_bibs: Vec<PathBuf>,
    /// Local directories of reference PDFs scanned by the References library.
    pub pdf_dirs: Vec<PathBuf>,
    /// Zotero data directory (used to resolve `storage:` attachments and detect local PDFs).
    pub zotero_dir: PathBuf,
    /// Query the local Zotero 7 / Better BibTeX HTTP endpoint on `127.0.0.1:23119` when
    /// the user triggers a Zotero sync.
    pub zotero_api: bool,
}

impl Default for ReferencesCfg {
    fn default() -> Self {
        Self {
            library_bibs: Vec::new(),
            pdf_dirs: Vec::new(),
            zotero_dir: PathBuf::from("~/Zotero"),
            zotero_api: true,
        }
    }
}

/// `[keys]`: accelerator overrides, written directly in the section:
///
/// ```toml
/// [keys]
/// "win.save" = "<Control>s"
/// "win.toggle-pdf" = ""        # an empty string removes the default binding
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KeysCfg {
    /// Detailed action name (`win.save`, `app.quit`, …) → GTK accelerator string.
    pub bindings: BTreeMap<String, String>,
}

/// Parses the text of `config.toml`. Missing sections and keys take their defaults.
///
/// The error is a human-readable message that includes the location of the problem.
pub fn parse(src: &str) -> Result<Config, String> {
    let mut config: Config = toml::from_str(src).map_err(|e| e.to_string())?;
    config.build.timeout_s = config.build.timeout_s.min(MAX_BUILD_TIMEOUT_S);
    Ok(config)
}

/// The longest `[build] timeout_s` (a week): a longer one is taken as this. The deadlines of a
/// build, and of the agent's tools that wait for one, add it to the clock, which panics when
/// the sum is out of the clock's range (`timeout_s = 9223372036854775807`).
const MAX_BUILD_TIMEOUT_S: u64 = 7 * 24 * 60 * 60;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_contract() {
        let c = Config::default();
        assert!(!c.editor.vim);
        assert_eq!(c.editor.renderer, Renderer::Auto);
        assert_eq!(c.editor.font, DEFAULT_FONT);
        #[cfg(not(windows))]
        assert_eq!(c.editor.font, "Monospace 11");
        assert_eq!(c.editor.scheme_light, "Adwaita");
        assert_eq!(c.editor.scheme_dark, "Adwaita-dark");
        assert!(c.editor.math_envs.is_empty());
        assert!(c.editor.wrap);

        assert!(c.build.on_save);
        assert!(c.build.on_agent_turn_end);
        assert_eq!(c.build.outdir, ".build");
        assert!(c.build.copy_pdf);
        assert!(c.build.fast_preamble);
        assert_eq!(c.build.timeout_s, 180);
        assert_eq!(c.build.latexmk, PathBuf::from("latexmk"));

        assert_eq!(c.pdf.cache_mib, 48);
        assert!(c.pdf.dark_invert);
        assert!(!c.pdf.follow_cursor);

        assert_eq!(c.agent.node, PathBuf::new());
        assert_eq!(c.agent.claude, PathBuf::new());
        assert_eq!(
            c.agent.adapter_dir,
            PathBuf::from("~/.local/share/lemma/acp")
        );
        assert_eq!(c.agent.adapter_version, "0.89.1");
        assert!(c.agent.save_before_prompt);
        assert_eq!(c.agent.snapshot_cap_mib, 4);
        assert_eq!(c.agent.idle_stop_min, 10);

        assert!(c.spell.enabled);
        assert_eq!(c.spell.language, "en_US");
        assert!(c.spell.word_lists.is_empty());
        assert!(c.keys.bindings.is_empty());
    }

    #[test]
    fn m2_defaults() {
        let c = Config::default();
        assert_eq!(c.editor.math_tint, 6);

        let t = &c.typing;
        assert!(t.autopair && t.smart_dollar && t.auto_end && t.item_on_enter && t.autosnippets);
        assert!(!t.replacements);

        assert!(c.completion.auto);
        assert_eq!(c.completion.min_word, 2);
        assert_eq!(c.completion.max_items, 50);

        assert!(c.agent.notify_on_turn_end);
        assert_eq!(c.agent.default_mode, "default");
        assert_eq!(c.agent.model, "");
        assert_eq!(c.agent.effort, "");

        assert!(c.vim.normal.is_empty());
        let vim = c.vim.normal_bindings();
        assert_eq!(vim.len(), DEFAULT_VIM_NORMAL.len());
        assert_eq!(vim["]h"], "win.review-next");
        assert_eq!(vim["[h"], "win.review-prev");
        assert_eq!(vim["ga"], "win.review-accept");
        assert_eq!(vim["gr"], "win.review-reject");
        assert_eq!(vim["<Space>a"], "win.agent-focus");

        assert!(c.history.enabled);
        assert_eq!(c.history.max_mib, 200);
        assert_eq!(c.history.max_days, 30);
        assert_eq!(c.history.min_interval_s, 60);
    }

    #[test]
    fn m2_sections_parse_and_keep_their_defaults() {
        let c = parse(
            "[typing]\nautopair = false\nreplacements = true\n\
             [completion]\nmin_word = 3\n\
             [agent]\nmodel = \"opus\"\nnotify_on_turn_end = false\n\
             [editor]\nmath_tint = 0\n\
             [history]\nmax_days = 7\n",
        )
        .unwrap();
        assert!(!c.typing.autopair);
        assert!(c.typing.replacements);
        assert!(c.typing.smart_dollar, "unset keys keep their default");
        assert_eq!(c.completion.min_word, 3);
        assert_eq!(c.completion.max_items, 50);
        assert_eq!(c.agent.model, "opus");
        assert_eq!(c.agent.effort, "");
        assert_eq!(c.agent.default_mode, "default");
        assert!(!c.agent.notify_on_turn_end);
        assert_eq!(c.agent.adapter_version, "0.89.1");
        assert_eq!(c.editor.math_tint, 0);
        assert_eq!(c.history.max_days, 7);
        assert_eq!(c.history.max_mib, 200);
        assert!(
            parse("[typing]\nautopiar = true\n").is_err(),
            "typos are reported"
        );
        assert!(
            parse("[editor]\nmath_tint = 300\n").is_err(),
            "math_tint is a percentage"
        );
    }

    #[test]
    fn m3_defaults() {
        let c = Config::default();
        assert!(c.outline.follow_cursor);
        assert!(c.preview.math_hover);
        assert_eq!(c.preview.delay_ms, 300);
        assert_eq!(c.preview.cache, 64);
        assert!(c.preview.live);
        assert_eq!(c.preview.envs, ["tikzcd"]);
        assert!(c.lint.chktex);
        assert!(c.lint.disabled.is_empty() && c.lint.enabled.is_empty());
        assert!(c.status.word_count);
        assert!(c.git.gutter);
        assert!(c.session.restore);
        assert!(!c.pdf.thumbnails);
        assert!(c.editor.equation_numbers);
        assert!(c.editor.hover);
        let vim = c.vim.normal_bindings();
        assert_eq!(vim["gd"], "win.goto-definition");
        assert_eq!(vim["K"], "win.show-hover");
        assert_eq!(vim["]e"], "win.problem-next");
        assert_eq!(vim["[e"], "win.problem-prev");
    }

    #[test]
    fn m3_sections_parse_and_keep_their_defaults() {
        let c = parse(
            "[outline]\nfollow_cursor = false\n\
             [preview]\ndelay_ms = 500\nenvs = [\"tikzcd\", \"tikzpicture\"]\n\
             [lint]\ndisabled = [1, 8]\n\
             [status]\nword_count = false\n\
             [git]\ngutter = false\n\
             [session]\nrestore = false\n\
             [pdf]\nthumbnails = true\n\
             [editor]\nhover = false\n",
        )
        .unwrap();
        assert!(!c.outline.follow_cursor);
        assert_eq!(c.preview.delay_ms, 500);
        assert_eq!(c.preview.cache, 64, "unset keys keep their default");
        assert!(c.preview.math_hover);
        assert_eq!(c.preview.envs, ["tikzcd", "tikzpicture"]);
        assert_eq!(c.lint.disabled, [1, 8]);
        assert!(c.lint.chktex);
        assert!(!c.status.word_count);
        assert!(!c.git.gutter);
        assert!(!c.session.restore);
        assert!(c.pdf.thumbnails);
        assert_eq!(c.pdf.cache_mib, 48);
        assert!(!c.editor.hover);
        assert!(c.editor.equation_numbers);
        assert!(
            parse("[preview]\ndelay = 1\n").is_err(),
            "typos are reported"
        );
        assert!(
            parse("[lint]\ndisabled = [-1]\n").is_err(),
            "warning numbers"
        );
        assert!(parse("[sesion]\nrestore = true\n").is_err());
    }

    #[test]
    fn vim_mappings_merge_over_the_defaults() {
        let c = parse(
            "[vim.normal]\n\"gr\" = \"\"\n\"<Space>a\" = \"win.toggle-agent\"\n\
             \"<Space>b\" = \"win.build\"\n",
        )
        .unwrap();
        let vim = c.vim.normal_bindings();
        assert!(
            !vim.contains_key("gr"),
            "an empty action removes the default"
        );
        assert_eq!(vim["<Space>a"], "win.toggle-agent");
        assert_eq!(vim["<Space>b"], "win.build");
        assert_eq!(vim["ga"], "win.review-accept");
        assert_eq!(vim.len(), DEFAULT_VIM_NORMAL.len());
    }

    #[test]
    fn empty_and_blank_files_give_the_defaults() {
        assert_eq!(parse("").unwrap(), Config::default());
        assert_eq!(parse("\n# only a comment\n\n").unwrap(), Config::default());
    }

    #[test]
    fn renderer_values() {
        for (text, renderer, gsk) in [
            ("auto", Renderer::Auto, "cairo"),
            ("cairo", Renderer::Cairo, "cairo"),
            ("vulkan", Renderer::Vulkan, "vulkan"),
            ("gl", Renderer::Gl, "ngl"),
        ] {
            let c = parse(&format!("[editor]\nrenderer = \"{text}\"\n")).unwrap();
            assert_eq!(c.editor.renderer, renderer);
            assert_eq!(renderer.gsk_name(), gsk);
        }
        assert!(parse("[editor]\nrenderer = \"ngl\"\n").is_err());
        assert!(parse("[editor]\nrenderer = \"Cairo\"\n").is_err());
    }

    #[test]
    fn autosave_values() {
        assert_eq!(Config::default().editor.autosave, Autosave::Off);
        for (text, autosave) in [
            ("off", Autosave::Off),
            ("focus", Autosave::Focus),
            ("idle", Autosave::Idle),
        ] {
            let c = parse(&format!("[editor]\nautosave = \"{text}\"\n")).unwrap();
            assert_eq!(c.editor.autosave, autosave);
        }
        assert!(parse("[editor]\nautosave = true\n").is_err());
        assert!(parse("[editor]\nautosave = \"always\"\n").is_err());
        // `as_str` is what the file says.
        for autosave in Autosave::ALL {
            let text = format!("[editor]\nautosave = \"{}\"\n", autosave.as_str());
            assert_eq!(parse(&text).unwrap().editor.autosave, autosave);
        }
    }

    #[test]
    fn recovery_is_on_by_default() {
        assert!(Config::default().editor.recovery);
        assert!(
            !parse("[editor]\nrecovery = false\n")
                .unwrap()
                .editor
                .recovery
        );
        assert!(parse("[editor]\nrecovery = \"off\"\n").is_err());
    }

    #[test]
    fn editor_typography_and_margin_defaults_and_clamping() {
        let d = Config::default();
        assert_eq!(d.editor.line_spacing, 0);
        assert!(!d.editor.show_right_margin);
        assert_eq!(d.editor.right_margin_position, 80);

        let c = parse(
            "[editor]\nline_spacing = 4\nshow_right_margin = true\nright_margin_position = 100\n",
        )
        .unwrap();
        assert_eq!(c.editor.line_spacing, 4);
        assert!(c.editor.show_right_margin);
        assert_eq!(c.editor.right_margin_position, 100);

        // Out-of-range values clamp to their bounds.
        let clamped_high =
            parse("[editor]\nline_spacing = 50\nright_margin_position = 300\n").unwrap();
        assert_eq!(clamped_high.editor.line_spacing, MAX_LINE_SPACING);
        assert_eq!(clamped_high.editor.right_margin_position, MAX_RIGHT_MARGIN);

        let clamped_low = parse("[editor]\nright_margin_position = 10\n").unwrap();
        assert_eq!(clamped_low.editor.right_margin_position, MIN_RIGHT_MARGIN);

        // Wrong types or negative values are errors.
        assert!(parse("[editor]\nline_spacing = -1\n").is_err());
        assert!(parse("[editor]\nshow_right_margin = 1\n").is_err());
        assert!(parse("[editor]\nright_margin_position = -5\n").is_err());
        assert!(parse("[editor]\nright_margin_position = \"80\"\n").is_err());

        // Round-trips cleanly.
        let text = toml::to_string(&c).unwrap();
        assert_eq!(parse(&text).unwrap(), c);
    }

    #[test]
    fn agent_backend_values() {
        let c = Config::default();
        assert_eq!(c.agent.backend, AgentBackend::Claude);
        assert_eq!(
            c.agent.pi_adapter_dir,
            PathBuf::from("~/.local/share/lemma/acp-pi")
        );
        assert_eq!(c.agent.pi_adapter_version, "0.1.7");
        for backend in AgentBackend::ALL {
            let c = parse(&format!("[agent]\nbackend = \"{}\"\n", backend.as_str())).unwrap();
            assert_eq!(c.agent.backend, backend);
        }
        assert!(parse("[agent]\nbackend = \"Pi\"\n").is_err());
        assert!(parse("[agent]\nbackend = \"openai\"\n").is_err());
        assert_eq!(AgentBackend::OpenCode.as_str(), "opencode");
        assert_eq!(
            c.agent.codex_adapter_dir,
            PathBuf::from("~/.local/share/lemma/acp-codex")
        );
    }

    #[test]
    fn acp_agent_tables() {
        let c = parse(
            "[agent]\nbackend = \"custom\"\nmodel = \"opus\"\n\
             [agent.grok]\nargs = [\"agent\", \"stdio\", \"--debug\"]\nmodel = \"grok-4.7\"\n\
             [agent.custom]\nname = \"Goose\"\ncommand = \"~/bin/goose\"\nargs = [\"acp\"]\n\
             env = { GOOSE_MODE = \"approve\" }\n",
        )
        .unwrap();
        assert_eq!(c.agent.backend, AgentBackend::Custom);
        assert_eq!(c.agent.grok.args, ["agent", "stdio", "--debug"]);
        assert_eq!(c.agent.grok.command, PathBuf::new());
        let custom = c.agent.acp(AgentBackend::Custom).unwrap();
        assert_eq!(custom.name, "Goose");
        assert_eq!(custom.command, PathBuf::from("~/bin/goose"));
        assert_eq!(custom.env["GOOSE_MODE"], "approve");
        assert!(c.agent.acp(AgentBackend::Claude).is_none());
        assert!(c.agent.acp(AgentBackend::Api).is_none());
        assert_eq!(c.agent.codex, AcpAgentCfg::default());
        // The table's model wins; without one, `agent.model`.
        assert_eq!(c.agent.model_for(AgentBackend::Grok), "grok-4.7");
        assert_eq!(c.agent.model_for(AgentBackend::Codex), "opus");
        assert_eq!(c.agent.model_for(AgentBackend::Claude), "opus");
        assert_eq!(c.agent.effort_for(AgentBackend::Grok), "");
        assert!(parse("[agent.grok]\ncomand = \"grok\"\n").is_err());
        assert!(parse("[agent.claude]\ncommand = \"claude\"\n").is_err());
        // It round-trips.
        let text = toml::to_string(&c).unwrap();
        assert_eq!(parse(&text).unwrap(), c);
    }

    #[test]
    fn partial_sections_keep_the_other_defaults() {
        let c =
            parse("[editor]\nvim = true\nfont = \"JetBrains Mono 12\"\n[pdf]\ncache_mib = 96\n")
                .unwrap();
        assert!(c.editor.vim);
        assert_eq!(c.editor.font, "JetBrains Mono 12");
        assert_eq!(c.editor.scheme_dark, "Adwaita-dark");
        assert!(c.editor.wrap);
        assert_eq!(c.pdf.cache_mib, 96);
        assert!(c.pdf.dark_invert);
        assert_eq!(c.build, BuildCfg::default());
        assert_eq!(c.agent, AgentCfg::default());
    }

    #[test]
    fn literal_strings_keep_backslashes_and_lists_parse() {
        let c = parse("[editor]\nmath_envs = ['dmath', 'mathpar*']\n[spell]\nword_lists = []\n")
            .unwrap();
        assert_eq!(c.editor.math_envs, ["dmath", "mathpar*"]);
        assert!(c.spell.word_lists.is_empty());
        assert!(c.spell.enabled);
    }

    #[test]
    fn keys_section_is_a_plain_map() {
        let c = parse("[keys]\n\"win.build\" = \"<Control>b\"\n\"app.quit\" = \"\"\n").unwrap();
        assert_eq!(c.keys.bindings.len(), 2);
        assert_eq!(c.keys.bindings["win.build"], "<Control>b");
        assert_eq!(c.keys.bindings["app.quit"], "");
    }

    #[test]
    fn unknown_sections_and_keys_are_errors() {
        let e = parse("[editr]\nvim = false\n").unwrap_err();
        assert!(e.contains("editr"), "{e}");
        let e = parse("[editor]\nvmi = false\n").unwrap_err();
        assert!(e.contains("vmi"), "{e}");
    }

    #[test]
    fn wrong_types_are_errors_with_a_location() {
        let e = parse("[build]\ntimeout_s = \"long\"\n").unwrap_err();
        assert!(e.contains("timeout_s"), "{e}");
        assert!(parse("[editor]\nwrap = 1\n").is_err());
        assert!(parse("not toml at all [").is_err());
    }

    /// A build timeout too long to add to the clock (TOML's largest integer) is capped: the
    /// deadlines computed from it (`Instant::now() + timeout`) would panic.
    #[test]
    fn a_huge_build_timeout_is_capped() {
        let c = parse("[build]\ntimeout_s = 9223372036854775807\n").unwrap();
        assert_eq!(c.build.timeout_s, MAX_BUILD_TIMEOUT_S);
        let timeout = std::time::Duration::from_secs(c.build.timeout_s + 3600);
        assert!(std::time::Instant::now().checked_add(timeout).is_some());
        let c = parse("[build]\ntimeout_s = 600\n").unwrap();
        assert_eq!(c.build.timeout_s, 600);
    }

    #[test]
    fn serialized_config_parses_back() {
        let mut c = Config::default();
        c.editor.vim = false;
        c.keys
            .bindings
            .insert("win.save".into(), "<Control>s".into());
        c.agent.claude = "/opt/claude/bin/claude".into();
        c.vim.normal.insert("<Space>a".into(), String::new());
        c.typing.replacements = true;
        c.preview.envs.push("tikzpicture".into());
        c.lint.disabled = vec![1, 44];
        c.session.restore = false;
        c.pdf.trim_margins = true;
        c.references.library_bibs = vec![PathBuf::from("~/Papers/library.bib")];
        c.references.pdf_dirs = vec![PathBuf::from("~/Papers")];
        c.references.zotero_dir = PathBuf::from("/opt/Zotero");
        c.references.zotero_api = false;
        let text = toml::to_string(&c).unwrap();
        assert_eq!(parse(&text).unwrap(), c);
    }

    #[test]
    fn references_and_pdf_trim_margins_defaults_and_parsing() {
        let d = Config::default();
        assert!(!d.pdf.trim_margins);
        assert!(d.references.library_bibs.is_empty());
        assert!(d.references.pdf_dirs.is_empty());
        assert_eq!(d.references.zotero_dir, PathBuf::from("~/Zotero"));
        assert!(d.references.zotero_api);

        // Partial parsing keeps defaults for unset fields.
        let c = parse(
            "[pdf]\ntrim_margins = true\n\
             [references]\nlibrary_bibs = [\"~/bib/main.bib\"]\nzotero_api = false\n",
        )
        .unwrap();
        assert!(c.pdf.trim_margins);
        assert_eq!(c.pdf.cache_mib, 48);
        assert!(!c.pdf.thumbnails);
        assert_eq!(c.references.library_bibs, [PathBuf::from("~/bib/main.bib")]);
        assert!(c.references.pdf_dirs.is_empty());
        assert_eq!(c.references.zotero_dir, PathBuf::from("~/Zotero"));
        assert!(!c.references.zotero_api);

        let full = parse(
            "[references]\n\
             library_bibs = [\"~/a.bib\", \"/tmp/b.bib\"]\n\
             pdf_dirs = [\"~/Papers\", \"/mnt/refs\"]\n\
             zotero_dir = \"/srv/zotero\"\n\
             zotero_api = true\n",
        )
        .unwrap();
        assert_eq!(
            full.references.library_bibs,
            [PathBuf::from("~/a.bib"), PathBuf::from("/tmp/b.bib")]
        );
        assert_eq!(
            full.references.pdf_dirs,
            [PathBuf::from("~/Papers"), PathBuf::from("/mnt/refs")]
        );
        assert_eq!(full.references.zotero_dir, PathBuf::from("/srv/zotero"));
        assert!(full.references.zotero_api);

        // Unknown fields and wrong types are rejected.
        assert!(parse("[references]\nzotero_url = \"http://localhost\"\n").is_err());
        assert!(parse("[references]\nzotero_api = \"yes\"\n").is_err());
        assert!(parse("[pdf]\ntrim_margin = true\n").is_err());
        assert!(parse("[pdf]\ntrim_margins = 1\n").is_err());
    }
}
