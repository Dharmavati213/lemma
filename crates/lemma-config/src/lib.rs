//! Schema and defaults of `~/.config/lemma/config.toml`.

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

pub const DEFAULT_FONT: &str = if cfg!(windows) {
    "Consolas 11"
} else {
    "Monospace 11"
};
pub const MAX_LINE_SPACING: u8 = 12;
pub const MIN_RIGHT_MARGIN: u32 = 40;
pub const MAX_RIGHT_MARGIN: u32 = 160;
const MAX_BUILD_TIMEOUT_S: u64 = 7 * 24 * 60 * 60;

macro_rules! pairs { ($($a:literal => $b:literal),* $(,)?) => { &[$(($a, $b)),*] }; }
pub const DEFAULT_VIM_NORMAL: &[(&str, &str)] = pairs! {
    "]h" => "win.review-next", "[h" => "win.review-prev", "ga" => "win.review-accept",
    "gr" => "win.review-reject", "<Space>a" => "win.agent-focus", "gd" => "win.goto-definition",
    "K" => "win.show-hover", "]e" => "win.problem-next", "[e" => "win.problem-prev",
};

macro_rules! cfg_structs {
    ($($(#[$m:meta])* pub struct $name:ident { $($(#[$fm:meta])* pub $f:ident: $ty:ty = $d:expr),* $(,)? })*) => {$(
        $(#[$m])*
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct $name { $($(#[$fm])* pub $f: $ty),* }
        impl Default for $name { fn default() -> Self { Self { $($f: $d),* } } }
    )*};
}
macro_rules! cfg_enum {
    ($($(#[$m:meta])* pub enum $name:ident { #[default] $first:ident => $fs:literal, $($(#[$vm:meta])* $v:ident => $s:literal),* $(,)? })*) => {$(
        $(#[$m])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub enum $name { #[default] $first, $($(#[$vm])* $v),* }
        impl $name {
            pub const ALL: [Self; 1 $(+ { let _ = stringify!($v); 1 })*] = [Self::$first, $(Self::$v),*];
            pub fn as_str(self) -> &'static str { match self { Self::$first => $fs, $(Self::$v => $s),* } }
        }
    )*};
}

fn de_line_spacing<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    Ok(u8::deserialize(d)?.min(MAX_LINE_SPACING))
}
fn de_right_margin<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    Ok(u32::deserialize(d)?.clamp(MIN_RIGHT_MARGIN, MAX_RIGHT_MARGIN))
}

cfg_enum! {
    pub enum Autosave { #[default] Off => "off", Focus => "focus", Idle => "idle" }
    pub enum BuildCompiler { #[default] Auto => "auto", Rstex => "rstex", Latexmk => "latexmk" }
    pub enum AgentBackend {
        #[default] Claude => "claude", Api => "api", Pi => "pi", Codex => "codex",
        Grok => "grok", Gemini => "gemini", #[serde(rename = "opencode")] OpenCode => "opencode",
        Copilot => "copilot", Custom => "custom",
    }
    pub enum Renderer { #[default] Auto => "cairo", Cairo => "cairo", Vulkan => "vulkan", Gl => "ngl" }
}
impl Renderer {
    pub fn gsk_name(self) -> &'static str {
        self.as_str()
    }
}

cfg_structs! {
    pub struct Config {
        pub editor: EditorCfg = EditorCfg::default(), pub build: BuildCfg = BuildCfg::default(), pub pdf: PdfCfg = PdfCfg::default(),
        pub agent: AgentCfg = AgentCfg::default(), pub spell: SpellCfg = SpellCfg::default(), pub keys: KeysCfg = KeysCfg::default(),
        pub typing: TypingCfg = TypingCfg::default(), pub completion: CompletionCfg = CompletionCfg::default(), pub vim: VimCfg = VimCfg::default(),
        pub history: HistoryCfg = HistoryCfg::default(), pub outline: OutlineCfg = OutlineCfg::default(), pub preview: PreviewCfg = PreviewCfg::default(),
        pub lint: LintCfg = LintCfg::default(), pub status: StatusCfg = StatusCfg::default(), pub git: GitCfg = GitCfg::default(),
        pub session: SessionCfg = SessionCfg::default(), pub references: ReferencesCfg = ReferencesCfg::default(),
    }
    pub struct EditorCfg {
        pub vim: bool = false, pub font: String = DEFAULT_FONT.into(), pub scheme_light: String = "Adwaita".into(), pub scheme_dark: String = "Adwaita-dark".into(),
        pub math_envs: Vec<String> = Vec::new(), pub wrap: bool = true, pub math_tint: u8 = 6, pub equation_numbers: bool = true, pub hover: bool = true,
        pub renderer: Renderer = Renderer::Auto, pub autosave: Autosave = Autosave::Off, pub recovery: bool = true,
        #[serde(deserialize_with = "de_line_spacing")] pub line_spacing: u8 = 0, pub show_right_margin: bool = false,
        #[serde(deserialize_with = "de_right_margin")] pub right_margin_position: u32 = 80,
    }
    pub struct BuildCfg {
        pub on_save: bool = true, pub on_agent_turn_end: bool = true, pub outdir: String = ".build".into(), pub copy_pdf: bool = true,
        pub fast_preamble: bool = true, pub timeout_s: u64 = 180, pub compiler: BuildCompiler = BuildCompiler::Auto,
        pub rstex: PathBuf = "rstex".into(), pub latexmk: PathBuf = "latexmk".into(),
    }
    pub struct PdfCfg {
        pub cache_mib: u32 = 48, pub dark_invert: bool = true, pub follow_cursor: bool = false, pub thumbnails: bool = false, pub trim_margins: bool = false,
    }
    pub struct AgentCfg {
        pub node: PathBuf = PathBuf::new(), pub claude: PathBuf = PathBuf::new(),
        pub adapter_dir: PathBuf = "~/.local/share/lemma/acp".into(), pub adapter_version: String = "0.89.1".into(),
        pub save_before_prompt: bool = true, pub snapshot_cap_mib: u32 = 4, pub idle_stop_min: u32 = 10, pub notify_on_turn_end: bool = true,
        pub default_mode: String = "default".into(), pub model: String = String::new(), pub effort: String = String::new(),
        pub backend: AgentBackend = AgentBackend::Claude,
        pub pi_adapter_dir: PathBuf = "~/.local/share/lemma/acp-pi".into(), pub pi_adapter_version: String = "0.1.7".into(),
        pub codex_adapter_dir: PathBuf = "~/.local/share/lemma/acp-codex".into(), pub codex_adapter_version: String = "2.2.2".into(),
        pub pi: AcpAgentCfg = AcpAgentCfg::default(), pub codex: AcpAgentCfg = AcpAgentCfg::default(), pub grok: AcpAgentCfg = AcpAgentCfg::default(),
        pub gemini: AcpAgentCfg = AcpAgentCfg::default(), pub opencode: AcpAgentCfg = AcpAgentCfg::default(), pub copilot: AcpAgentCfg = AcpAgentCfg::default(),
        pub custom: AcpAgentCfg = AcpAgentCfg::default(),
    }
    pub struct AcpAgentCfg {
        pub command: PathBuf = PathBuf::new(), pub args: Vec<String> = Vec::new(), pub env: BTreeMap<String, String> = BTreeMap::new(),
        pub name: String = String::new(), pub model: String = String::new(), pub effort: String = String::new(),
    }
    pub struct VimCfg { pub normal: BTreeMap<String, String> = BTreeMap::new() }
    pub struct SpellCfg { pub enabled: bool = true, pub language: String = "en_US".into(), pub word_lists: Vec<PathBuf> = Vec::new() }
    pub struct TypingCfg {
        pub autopair: bool = true, pub smart_dollar: bool = true, pub auto_end: bool = true,
        pub item_on_enter: bool = true, pub autosnippets: bool = true, pub replacements: bool = false,
    }
    pub struct CompletionCfg { pub auto: bool = true, pub min_word: u32 = 2, pub max_items: u32 = 50 }
    pub struct HistoryCfg { pub enabled: bool = true, pub max_mib: u32 = 200, pub max_days: u32 = 30, pub min_interval_s: u32 = 60 }
    pub struct OutlineCfg { pub follow_cursor: bool = true }
    pub struct PreviewCfg {
        pub math_hover: bool = true, pub delay_ms: u32 = 300, pub cache: u32 = 64, pub live: bool = true, pub envs: Vec<String> = vec!["tikzcd".into()],
    }
    pub struct LintCfg { pub chktex: bool = true, pub disabled: Vec<u32> = Vec::new(), pub enabled: Vec<u32> = Vec::new() }
    pub struct StatusCfg { pub word_count: bool = true }
    pub struct GitCfg { pub gutter: bool = true }
    pub struct SessionCfg { pub restore: bool = true }
    pub struct ReferencesCfg {
        pub library_bibs: Vec<PathBuf> = Vec::new(), pub pdf_dirs: Vec<PathBuf> = Vec::new(),
        pub zotero_dir: PathBuf = PathBuf::from("~/Zotero"), pub zotero_api: bool = true,
    }
}

impl AgentCfg {
    pub fn acp(&self, b: AgentBackend) -> Option<&AcpAgentCfg> {
        use AgentBackend as B;
        match b {
            B::Claude | B::Api => None,
            B::Pi => Some(&self.pi),
            B::Codex => Some(&self.codex),
            B::Grok => Some(&self.grok),
            B::Gemini => Some(&self.gemini),
            B::OpenCode => Some(&self.opencode),
            B::Copilot => Some(&self.copilot),
            B::Custom => Some(&self.custom),
        }
    }
    fn pick<'a>(&'a self, b: AgentBackend, f: fn(&AcpAgentCfg) -> &str, fb: &'a str) -> &'a str {
        self.acp(b).map(f).filter(|s| !s.is_empty()).unwrap_or(fb)
    }
    pub fn model_for(&self, b: AgentBackend) -> &str {
        self.pick(b, |t| &t.model, &self.model)
    }
    pub fn effort_for(&self, b: AgentBackend) -> &str {
        self.pick(b, |t| &t.effort, &self.effort)
    }
}
impl VimCfg {
    pub fn normal_bindings(&self) -> BTreeMap<String, String> {
        let mut m: BTreeMap<_, _> = DEFAULT_VIM_NORMAL
            .iter()
            .map(|&(k, a)| (k.into(), a.into()))
            .collect();
        for (k, a) in &self.normal {
            if a.is_empty() {
                m.remove(k);
            } else {
                m.insert(k.clone(), a.clone());
            }
        }
        m
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KeysCfg {
    pub bindings: BTreeMap<String, String>,
}

/// Parses `config.toml`; missing fields take defaults and `build.timeout_s` caps at one week.
pub fn parse(src: &str) -> Result<Config, String> {
    let mut cfg: Config = toml::from_str(src).map_err(|e| e.to_string())?;
    cfg.build.timeout_s = cfg.build.timeout_s.min(MAX_BUILD_TIMEOUT_S);
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_enums_clamping_errors_and_round_trip() {
        let c = Config::default();
        assert!(parse("").unwrap() == c && parse("\n# c\n").unwrap() == c);
        assert_eq!(c.vim.normal_bindings().len(), DEFAULT_VIM_NORMAL.len());
        assert!(c.editor.font == DEFAULT_FONT && c.build.outdir == ".build");
        assert!(c.build.timeout_s == 180 && c.pdf.cache_mib == 48 && c.pdf.dark_invert);
        assert!(!c.pdf.trim_margins && c.agent.backend == AgentBackend::Claude);
        assert!(c.agent.adapter_version == "0.89.1" && c.preview.envs == ["tikzcd"]);
        assert_eq!(c.references.zotero_dir, PathBuf::from("~/Zotero"));
        macro_rules! chk {
            (r $($s:literal => $r:ident $g:literal;)*) => {
                $(assert!(parse(&format!("[editor]\nrenderer = \"{}\"\n", $s)).unwrap().editor.renderer == Renderer::$r && Renderer::$r.gsk_name() == $g);)*
            };
            ($($ty:ty, $s:literal, $k:literal, $f:ident.$g:ident;)*) => {
                $(for v in <$ty>::ALL { assert_eq!(parse(&format!("[{}]\n{} = \"{}\"", $s, $k, v.as_str())).unwrap().$f.$g, v); })*
            };
        }
        chk! { r "auto" => Auto "cairo"; "cairo" => Cairo "cairo"; "vulkan" => Vulkan "vulkan"; "gl" => Gl "ngl"; }
        chk! { Autosave, "editor", "autosave", editor.autosave; BuildCompiler, "build", "compiler", build.compiler; AgentBackend, "agent", "backend", agent.backend; }
        let (hi, lo) = (
            parse("[editor]\nline_spacing = 50\nright_margin_position = 300\n[build]\ntimeout_s = 9223372036854775807\n").unwrap(),
            parse("[editor]\nright_margin_position = 10").unwrap(),
        );
        assert_eq!(hi.editor.line_spacing, MAX_LINE_SPACING);
        assert_eq!(hi.editor.right_margin_position, MAX_RIGHT_MARGIN);
        assert_eq!(hi.build.timeout_s, MAX_BUILD_TIMEOUT_S);
        assert_eq!(lo.editor.right_margin_position, MIN_RIGHT_MARGIN);
        let bads = "[editr]\nvim = false|[editor]\nvmi = false|[editor]\nmath_tint = 300|[editor]\nrenderer = \"ngl\"|[editor]\nautosave = true|[editor]\nrecovery = \"off\"|[editor]\nline_spacing = -1|[editor]\nright_margin_position = \"80\"|[agent]\nbackend = \"Pi\"|[agent.grok]\ncomand = \"g\"|[agent.claude]\ncommand = \"c\"|[build]\ntimeout_s = \"long\"|[lint]\ndisabled = [-1]|[references]\nzotero_api = \"yes\"|[pdf]\ntrim_margin = true|not toml [";
        assert!(bads.split('|').all(|s| parse(s).is_err()));
        let p = parse(
            "[editor]\nvim = true\nmath_envs = ['dmath']\nline_spacing = 4\n[pdf]\ncache_mib = 96\nthumbnails = true\ntrim_margins = true\n\
             [agent]\nbackend = \"custom\"\nmodel = \"opus\"\n[agent.grok]\nargs = [\"agent\"]\nmodel = \"grok-4.7\"\n\
             [agent.custom]\nname = \"Goose\"\ncommand = \"~/bin/goose\"\nenv = { G = \"1\" }\n\
             [keys]\n\"win.build\" = \"<Control>b\"\n[vim.normal]\n\"gr\" = \"\"\n\"<Space>a\" = \"win.toggle-agent\"\n\
             [lint]\ndisabled = [1, 8]\n[references]\nlibrary_bibs = [\"~/a.bib\"]\nzotero_api = false\n",
        ).unwrap();
        use AgentBackend as B;
        assert!(p.editor.vim && p.editor.wrap && p.editor.math_envs == ["dmath"]);
        assert!(p.pdf.cache_mib == 96 && p.pdf.trim_margins);
        assert!(p.agent.model_for(B::Grok) == "grok-4.7" && p.agent.model_for(B::Codex) == "opus");
        assert!(p.agent.effort_for(B::Grok).is_empty() && p.agent.acp(B::Claude).is_none());
        assert_eq!(p.agent.acp(B::Custom).unwrap().env["G"], "1");
        let vim = p.vim.normal_bindings();
        assert!(!vim.contains_key("gr") && vim["<Space>a"] == "win.toggle-agent");
        assert_eq!(p.keys.bindings["win.build"], "<Control>b");
        assert_eq!(parse(&toml::to_string(&p).unwrap()).unwrap(), p);
    }
}
