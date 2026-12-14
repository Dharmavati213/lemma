use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

const APP_DIR: &str = "lemma";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub home: PathBuf,
}

macro_rules! path_getters {
    ($($name:ident => $base:ident / $leaf:literal),* $(,)?) => {
        $(pub fn $name(&self) -> PathBuf { self.$base.join($leaf) })*
    };
}

impl Paths {
    pub fn from_env() -> Option<Self> {
        Self::from_vars(|k| std::env::var_os(k))
    }

    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Option<Self> {
        let abs = |k: &str| var(k).map(PathBuf::from).filter(|p| p.is_absolute());
        let base = |k: &str, fb: PathBuf| abs(k).map_or(fb, |p| p.join(APP_DIR));
        #[cfg(not(windows))]
        let (home, cfg, st, data, cache) = {
            let h = abs("HOME")?;
            let f = |r: &str| h.join(r).join(APP_DIR);
            (
                h.clone(),
                f(".config"),
                f(".local/state"),
                f(".local/share"),
                f(".cache"),
            )
        };
        #[cfg(windows)]
        let (home, cfg, st, data, cache) = {
            let h = abs("HOME").or_else(|| abs("USERPROFILE"))?;
            let r = abs("APPDATA").unwrap_or_else(|| h.join(r"AppData\Roaming"));
            let l = abs("LOCALAPPDATA")
                .unwrap_or_else(|| h.join(r"AppData\Local"))
                .join(APP_DIR);
            (
                h,
                r.join(APP_DIR),
                l.join("state"),
                l.join("data"),
                l.join("cache"),
            )
        };
        let cache_dir = base("XDG_CACHE_HOME", cache);
        Some(Self {
            runtime_dir: base("XDG_RUNTIME_DIR", cache_dir.join("run")),
            config_dir: base("XDG_CONFIG_HOME", cfg),
            state_dir: base("XDG_STATE_HOME", st),
            data_dir: base("XDG_DATA_HOME", data),
            cache_dir,
            home,
        })
    }

    path_getters! {
        config_file => config_dir / "config.toml", snippets_file => config_dir / "snippets.toml",
        prompts_file => config_dir / "prompts.toml", history_dir => state_dir / "history",
        recent_projects_file => state_dir / "recent_projects.json", review_dir => state_dir / "review",
        sessions_dir => state_dir / "sessions", last_session_file => state_dir / "sessions/last.json",
        recovery_dir => state_dir / "recovery", preview_cache_dir => cache_dir / "preview",
        library_file => state_dir / "library.json", pdf_notes_dir => state_dir / "pdf-notes",
        pdf_history_file => state_dir / "pdf-history.json", papers_dir => data_dir / "papers",
    }

    pub fn expand(&self, path: &Path) -> PathBuf {
        expand_tilde(path, &self.home)
    }
}

pub fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    path.strip_prefix("~")
        .map_or_else(|_| path.to_path_buf(), |r| home.join(r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn vars(s: &str) -> impl Fn(&str) -> Option<OsString> {
        let m: HashMap<String, OsString> = s
            .split('|')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_paths_xdg_and_tilde() {
        let fv = |s| Paths::from_vars(vars(s));
        let (p, h, pk) = (fv("HOME=/home/u").unwrap(), Path::new("/home/u"), Path::new);
        macro_rules! chk {
            ($($m:ident => $r:literal),*) => { $(assert_eq!(p.$m(), h.join($r));)* };
            (f $o:expr; $($f:ident => $r:expr),*) => { $(assert_eq!($o.$f, $r);)* };
        }
        chk! { f p; config_dir => h.join(".config/lemma"), state_dir => h.join(".local/state/lemma"), data_dir => h.join(".local/share/lemma"), cache_dir => h.join(".cache/lemma"), runtime_dir => h.join(".cache/lemma/run") }
        chk! {
            config_file => ".config/lemma/config.toml", snippets_file => ".config/lemma/snippets.toml", prompts_file => ".config/lemma/prompts.toml",
            history_dir => ".local/state/lemma/history", review_dir => ".local/state/lemma/review", sessions_dir => ".local/state/lemma/sessions",
            last_session_file => ".local/state/lemma/sessions/last.json", recovery_dir => ".local/state/lemma/recovery", preview_cache_dir => ".cache/lemma/preview",
            library_file => ".local/state/lemma/library.json", pdf_notes_dir => ".local/state/lemma/pdf-notes", pdf_history_file => ".local/state/lemma/pdf-history.json",
            papers_dir => ".local/share/lemma/papers"
        }
        let x = fv("HOME=/home/u|XDG_CONFIG_HOME=/cfg|XDG_STATE_HOME=/st|XDG_DATA_HOME=/data|XDG_CACHE_HOME=/cache|XDG_RUNTIME_DIR=/run/u").unwrap();
        chk! { f x; config_dir => pk("/cfg/lemma"), state_dir => pk("/st/lemma"), data_dir => pk("/data/lemma"), cache_dir => pk("/cache/lemma"), runtime_dir => pk("/run/u/lemma") }
        let r = fv("HOME=/home/u|XDG_CONFIG_HOME=rel|XDG_RUNTIME_DIR=").unwrap();
        assert!(r.config_dir == p.config_dir && r.runtime_dir == p.runtime_dir);
        assert!(fv("").is_none() && fv("HOME=rel").is_none());
        let t = "~/.config/x=/home/u/.config/x|~=/home/u|/abs/~/x=/abs/~/x|~other/x=~other/x|rel/x=rel/x";
        let ok = |a, b| expand_tilde(pk(a), h) == pk(b);
        assert!(
            t.split('|')
                .filter_map(|s| s.split_once('='))
                .all(|(a, b)| ok(a, b))
        );
        let ad = crate::AgentCfg::default().adapter_dir;
        assert_eq!(p.expand(&ad), h.join(".local/share/lemma/acp"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_and_xdg_overrides() {
        let fv = |s| Paths::from_vars(vars(s));
        let pk = Path::new;
        let p = fv(r"USERPROFILE=C:\Users\u|APPDATA=C:\Users\u\AppData\Roaming|LOCALAPPDATA=C:\Users\u\AppData\Local").unwrap();
        assert_eq!(p.config_dir, pk(r"C:\Users\u\AppData\Roaming\lemma"));
        assert_eq!(p.state_dir, pk(r"C:\Users\u\AppData\Local\lemma\state"));
        assert_eq!(p.data_dir, pk(r"C:\Users\u\AppData\Local\lemma\data"));
        assert_eq!(
            p.runtime_dir,
            pk(r"C:\Users\u\AppData\Local\lemma\cache\run")
        );
        let o = fv(r"HOME=D:\home|XDG_CONFIG_HOME=D:\cfg|XDG_STATE_HOME=rel").unwrap();
        assert_eq!(o.config_dir, pk(r"D:\cfg\lemma"));
        assert_eq!(o.state_dir, pk(r"D:\home\AppData\Local\lemma\state"));
        assert!(fv("USERPROFILE=relative").is_none());
    }
}
