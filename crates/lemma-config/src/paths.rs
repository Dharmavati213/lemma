use std::ffi::OsString;
use std::path::{Path, PathBuf};

const APP_DIR: &str = "lemma";

/// Lemma's per-user directories, each already ending in `lemma/` (ARCHITECTURE §10.1).
///
/// | Field | Default |
/// |---|---|
/// | `config_dir` | `$XDG_CONFIG_HOME/lemma`, else `~/.config/lemma` |
/// | `state_dir` | `$XDG_STATE_HOME/lemma`, else `~/.local/state/lemma` |
/// | `data_dir` | `$XDG_DATA_HOME/lemma`, else `~/.local/share/lemma` |
/// | `runtime_dir` | `$XDG_RUNTIME_DIR/lemma`, else `cache_dir/run` |
/// | `cache_dir` | `$XDG_CACHE_HOME/lemma`, else `~/.cache/lemma` |
///
/// As the XDG base-directory spec requires, relative `XDG_*` values are ignored. Nothing is
/// created on disk.
///
/// On Windows an absolute `XDG_*` value still wins, but the defaults are Windows' own folders,
/// and the home directory is `%USERPROFILE%` unless `HOME` is set:
///
/// | Field | Default on Windows |
/// |---|---|
/// | `config_dir` | `%APPDATA%\lemma` |
/// | `state_dir` | `%LOCALAPPDATA%\lemma\state` |
/// | `data_dir` | `%LOCALAPPDATA%\lemma\data` |
/// | `runtime_dir` | `cache_dir\run` |
/// | `cache_dir` | `%LOCALAPPDATA%\lemma\cache` |
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub cache_dir: PathBuf,
    /// The user's home directory, used to expand `~` in configured paths.
    pub home: PathBuf,
}

impl Paths {
    /// Computes the paths from the process environment. `None` when `HOME` is unset or relative.
    pub fn from_env() -> Option<Self> {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// Computes the paths from `var`, a lookup of environment variables (`HOME`, `XDG_*`).
    /// `None` when `HOME` is missing or not absolute.
    #[cfg(not(windows))]
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Option<Self> {
        let home = var("HOME").map(PathBuf::from).filter(|p| p.is_absolute())?;
        let base = |name: &str, fallback: &str| {
            var(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(fallback))
                .join(APP_DIR)
        };
        let cache_dir = base("XDG_CACHE_HOME", ".cache");
        let runtime_dir = var("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map_or_else(|| cache_dir.join("run"), |p| p.join(APP_DIR));
        Some(Self {
            config_dir: base("XDG_CONFIG_HOME", ".config"),
            state_dir: base("XDG_STATE_HOME", ".local/state"),
            data_dir: base("XDG_DATA_HOME", ".local/share"),
            runtime_dir,
            cache_dir,
            home,
        })
    }

    /// Computes the paths from `var`, a lookup of environment variables (`HOME` or
    /// `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `XDG_*`). `None` when there is no absolute home
    /// directory.
    #[cfg(windows)]
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Option<Self> {
        let absolute = |name: &str| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
        let home = absolute("HOME").or_else(|| absolute("USERPROFILE"))?;
        let roaming = absolute("APPDATA").unwrap_or_else(|| home.join(r"AppData\Roaming"));
        let local = absolute("LOCALAPPDATA")
            .unwrap_or_else(|| home.join(r"AppData\Local"))
            .join(APP_DIR);
        let base =
            |name: &str, fallback: PathBuf| absolute(name).map_or(fallback, |p| p.join(APP_DIR));
        let cache_dir = base("XDG_CACHE_HOME", local.join("cache"));
        let runtime_dir = base("XDG_RUNTIME_DIR", cache_dir.join("run"));
        Some(Self {
            config_dir: base("XDG_CONFIG_HOME", roaming.join(APP_DIR)),
            state_dir: base("XDG_STATE_HOME", local.join("state")),
            data_dir: base("XDG_DATA_HOME", local.join("data")),
            runtime_dir,
            cache_dir,
            home,
        })
    }

    /// `config_dir/config.toml`.
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// `config_dir/snippets.toml` (user snippets, merged over the defaults).
    pub fn snippets_file(&self) -> PathBuf {
        self.config_dir.join("snippets.toml")
    }

    /// `config_dir/prompts.toml` (user quick actions, merged over the defaults).
    pub fn prompts_file(&self) -> PathBuf {
        self.config_dir.join("prompts.toml")
    }

    /// `state_dir/history/` (local history, one directory per project).
    pub fn history_dir(&self) -> PathBuf {
        self.state_dir.join("history")
    }

    /// `state_dir/recent_projects.json` (recently opened project folders).
    pub fn recent_projects_file(&self) -> PathBuf {
        self.state_dir.join("recent_projects.json")
    }

    /// `state_dir/review/` (persisted agent-edit reviews).
    pub fn review_dir(&self) -> PathBuf {
        self.state_dir.join("review")
    }

    /// `state_dir/sessions/` (M3: one `<fnv(root)>.json` per project: open tabs, positions,
    /// panel layout).
    pub fn sessions_dir(&self) -> PathBuf {
        self.state_dir.join("sessions")
    }

    /// `state_dir/sessions/last.json`: the project and file a window last had open, which
    /// `lemma` without a FILE reopens.
    pub fn last_session_file(&self) -> PathBuf {
        self.sessions_dir().join("last.json")
    }

    /// `state_dir/recovery/` (one `<fnv(path)>.json` per document with unsaved changes: their
    /// text, offered again after a crash).
    pub fn recovery_dir(&self) -> PathBuf {
        self.state_dir.join("recovery")
    }

    /// `cache_dir/preview/` (M3: the math preview's preamble formats, one directory per
    /// project root).
    pub fn preview_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("preview")
    }

    /// `state_dir/library.json` (local reference library index and metadata).
    pub fn library_file(&self) -> PathBuf {
        self.state_dir.join("library.json")
    }

    /// `state_dir/pdf-notes/` (notes and annotations associated with reference PDFs).
    pub fn pdf_notes_dir(&self) -> PathBuf {
        self.state_dir.join("pdf-notes")
    }

    /// `state_dir/pdf-history.json` (recently opened reference PDFs and reading positions).
    pub fn pdf_history_file(&self) -> PathBuf {
        self.state_dir.join("pdf-history.json")
    }

    /// `data_dir/papers/` (locally stored reference PDFs).
    pub fn papers_dir(&self) -> PathBuf {
        self.data_dir.join("papers")
    }

    /// Expands a leading `~` in `path` with this user's home directory.
    pub fn expand(&self, path: &Path) -> PathBuf {
        expand_tilde(path, &self.home)
    }
}

/// Replaces a leading `~` component of `path` with `home`; any other path is returned unchanged
/// (`~user/…` is not supported and stays as it is).
pub fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[cfg(not(windows))]
    #[test]
    fn defaults_hang_off_home() {
        let p = Paths::from_vars(vars(&[("HOME", "/home/u")])).unwrap();
        assert_eq!(p.config_dir, PathBuf::from("/home/u/.config/lemma"));
        assert_eq!(p.state_dir, PathBuf::from("/home/u/.local/state/lemma"));
        assert_eq!(p.data_dir, PathBuf::from("/home/u/.local/share/lemma"));
        assert_eq!(p.cache_dir, PathBuf::from("/home/u/.cache/lemma"));
        assert_eq!(p.runtime_dir, PathBuf::from("/home/u/.cache/lemma/run"));
        assert_eq!(p.home, PathBuf::from("/home/u"));
        assert_eq!(
            p.config_file(),
            PathBuf::from("/home/u/.config/lemma/config.toml")
        );
        assert_eq!(
            p.snippets_file(),
            PathBuf::from("/home/u/.config/lemma/snippets.toml")
        );
        assert_eq!(
            p.review_dir(),
            PathBuf::from("/home/u/.local/state/lemma/review")
        );
        assert_eq!(
            p.prompts_file(),
            PathBuf::from("/home/u/.config/lemma/prompts.toml")
        );
        assert_eq!(
            p.history_dir(),
            PathBuf::from("/home/u/.local/state/lemma/history")
        );
        assert_eq!(
            p.sessions_dir(),
            PathBuf::from("/home/u/.local/state/lemma/sessions")
        );
        assert_eq!(
            p.last_session_file(),
            PathBuf::from("/home/u/.local/state/lemma/sessions/last.json")
        );
        assert_eq!(
            p.recovery_dir(),
            PathBuf::from("/home/u/.local/state/lemma/recovery")
        );
        assert_eq!(
            p.preview_cache_dir(),
            PathBuf::from("/home/u/.cache/lemma/preview")
        );
        assert_eq!(
            p.library_file(),
            PathBuf::from("/home/u/.local/state/lemma/library.json")
        );
        assert_eq!(
            p.pdf_notes_dir(),
            PathBuf::from("/home/u/.local/state/lemma/pdf-notes")
        );
        assert_eq!(
            p.pdf_history_file(),
            PathBuf::from("/home/u/.local/state/lemma/pdf-history.json")
        );
        assert_eq!(
            p.papers_dir(),
            PathBuf::from("/home/u/.local/share/lemma/papers")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn xdg_variables_win_when_absolute() {
        let p = Paths::from_vars(vars(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "/cfg"),
            ("XDG_STATE_HOME", "/st"),
            ("XDG_DATA_HOME", "/data"),
            ("XDG_CACHE_HOME", "/cache"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ]))
        .unwrap();
        assert_eq!(p.config_dir, PathBuf::from("/cfg/lemma"));
        assert_eq!(p.state_dir, PathBuf::from("/st/lemma"));
        assert_eq!(p.data_dir, PathBuf::from("/data/lemma"));
        assert_eq!(p.cache_dir, PathBuf::from("/cache/lemma"));
        assert_eq!(p.runtime_dir, PathBuf::from("/run/user/1000/lemma"));
        assert_eq!(p.library_file(), PathBuf::from("/st/lemma/library.json"));
        assert_eq!(p.pdf_notes_dir(), PathBuf::from("/st/lemma/pdf-notes"));
        assert_eq!(
            p.pdf_history_file(),
            PathBuf::from("/st/lemma/pdf-history.json")
        );
        assert_eq!(p.papers_dir(), PathBuf::from("/data/lemma/papers"));
    }

    #[cfg(not(windows))]
    #[test]
    fn relative_xdg_values_are_ignored() {
        let p = Paths::from_vars(vars(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "relative/cfg"),
            ("XDG_RUNTIME_DIR", ""),
        ]))
        .unwrap();
        assert_eq!(p.config_dir, PathBuf::from("/home/u/.config/lemma"));
        assert_eq!(p.runtime_dir, PathBuf::from("/home/u/.cache/lemma/run"));
    }

    #[cfg(not(windows))]
    #[test]
    fn missing_or_relative_home_gives_none() {
        assert!(Paths::from_vars(vars(&[])).is_none());
        assert!(Paths::from_vars(vars(&[("HOME", "home/u")])).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_defaults_are_appdata_and_localappdata() {
        let p = Paths::from_vars(vars(&[
            ("USERPROFILE", r"C:\Users\u"),
            ("APPDATA", r"C:\Users\u\AppData\Roaming"),
            ("LOCALAPPDATA", r"C:\Users\u\AppData\Local"),
        ]))
        .unwrap();
        assert_eq!(p.home, PathBuf::from(r"C:\Users\u"));
        assert_eq!(
            p.config_dir,
            PathBuf::from(r"C:\Users\u\AppData\Roaming\lemma")
        );
        assert_eq!(
            p.state_dir,
            PathBuf::from(r"C:\Users\u\AppData\Local\lemma\state")
        );
        assert_eq!(
            p.data_dir,
            PathBuf::from(r"C:\Users\u\AppData\Local\lemma\data")
        );
        assert_eq!(
            p.cache_dir,
            PathBuf::from(r"C:\Users\u\AppData\Local\lemma\cache")
        );
        assert_eq!(
            p.runtime_dir,
            PathBuf::from(r"C:\Users\u\AppData\Local\lemma\cache\run")
        );
        assert_eq!(
            p.config_file(),
            PathBuf::from(r"C:\Users\u\AppData\Roaming\lemma\config.toml")
        );
        // HOME and absolute XDG values win, as on Linux (the tests rely on it).
        let p = Paths::from_vars(vars(&[
            ("HOME", r"D:\home"),
            ("USERPROFILE", r"C:\Users\u"),
            ("XDG_CONFIG_HOME", r"D:\cfg"),
            ("XDG_STATE_HOME", "relative"),
        ]))
        .unwrap();
        assert_eq!(p.home, PathBuf::from(r"D:\home"));
        assert_eq!(p.config_dir, PathBuf::from(r"D:\cfg\lemma"));
        assert_eq!(
            p.state_dir,
            PathBuf::from(r"D:\home\AppData\Local\lemma\state")
        );
        assert!(Paths::from_vars(vars(&[("USERPROFILE", "relative")])).is_none());
    }

    #[cfg(not(windows))]
    #[test]
    fn tilde_expansion() {
        let home = Path::new("/home/u");
        assert_eq!(
            expand_tilde(Path::new("~/.config/nvim/x.txt"), home),
            PathBuf::from("/home/u/.config/nvim/x.txt")
        );
        assert_eq!(expand_tilde(Path::new("~"), home), PathBuf::from("/home/u"));
        assert_eq!(
            expand_tilde(Path::new("/abs/~/x"), home),
            PathBuf::from("/abs/~/x")
        );
        assert_eq!(
            expand_tilde(Path::new("~other/x"), home),
            PathBuf::from("~other/x")
        );
        assert_eq!(
            expand_tilde(Path::new("rel/x"), home),
            PathBuf::from("rel/x")
        );
        let p = Paths::from_vars(vars(&[("HOME", "/home/u")])).unwrap();
        assert_eq!(
            p.expand(&crate::AgentCfg::default().adapter_dir),
            PathBuf::from("/home/u/.local/share/lemma/acp")
        );
    }
}
