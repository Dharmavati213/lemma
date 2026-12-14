//! User settings (`config.toml`, `snippets.toml`, `prompts.toml`) and debounced live reload.

use crate::ui::Debouncer;
use crate::weak_cb;
use gio::prelude::*;
use lemma_config::{Config, EditorCfg, Paths, PromptTemplate};
use lemma_snippets::SnippetSet;
use lemma_syntax::ScanConfig;
use std::cell::RefCell;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

pub const RELOAD_DEBOUNCE: Duration = Duration::from_millis(300);

macro_rules! defs { ($($it:item)*) => { $($it)* }; }

defs! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] pub enum ConfigFile { Config, Snippets, Prompts }
    #[derive(Clone, Debug, PartialEq, Eq)] pub struct SettingsFiles { pub config: PathBuf, pub snippets: PathBuf, pub prompts: PathBuf }
    #[derive(Clone)] pub struct Settings { pub config: Rc<Config>, pub snippets: Rc<SnippetSet>, pub prompts: Rc<Vec<PromptTemplate>> }
    pub enum Reloaded { Config(Rc<Config>), Snippets(Rc<SnippetSet>), Prompts(Rc<Vec<PromptTemplate>>) }
    pub struct Watcher { monitors: Vec<gio::FileMonitor>, targets: Rc<Targets> }
    struct Targets { changed: Rc<dyn Fn(ConfigFile)>, debouncers: [Debouncer; 3], watched: RefCell<Vec<(ConfigFile, PathBuf, gio::FileMonitor)>> }
    pub struct LiveConfig { versions: RefCell<Vec<Rc<Config>>> }

    impl ConfigFile { pub const ALL: [ConfigFile; 3] = [Self::Config, Self::Snippets, Self::Prompts]; }

    impl SettingsFiles {
        pub fn locate(paths: Option<&Paths>) -> Option<Self> {
            match std::env::var_os("LEMMA_CONFIG") {
                Some(c) => Some(Self::next_to(PathBuf::from(c))),
                None => paths.map(|p| Self { config: p.config_file(), snippets: p.snippets_file(), prompts: p.prompts_file() }),
            }
        }
        pub fn next_to(config: PathBuf) -> Self {
            let dir = config.parent().map(Path::to_path_buf).unwrap_or_default();
            Self { snippets: dir.join("snippets.toml"), prompts: dir.join("prompts.toml"), config }
        }
        pub fn path(&self, file: ConfigFile) -> &Path {
            match file { ConfigFile::Config => &self.config, ConfigFile::Snippets => &self.snippets, ConfigFile::Prompts => &self.prompts }
        }
    }

    impl Default for Settings {
        fn default() -> Self { Self { config: Rc::new(Config::default()), snippets: Rc::new(SnippetSet::defaults()), prompts: Rc::new(lemma_config::default_prompts()) } }
    }

    pub fn load(files: Option<&SettingsFiles>) -> (Settings, Vec<String>) {
        let (mut s, mut errors) = (Settings::default(), Vec::new());
        let Some(files) = files else { return (s, errors); };
        for file in ConfigFile::ALL {
            let path = files.path(file);
            let text = match std::fs::read_to_string(path) {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => { errors.push(format!("cannot read {}: {e}", path.display())); continue; }
            };
            match parse(file, &text) {
                Ok(Reloaded::Config(c)) => s.config = c,
                Ok(Reloaded::Snippets(sn)) => s.snippets = sn,
                Ok(Reloaded::Prompts(p)) => s.prompts = p,
                Err(e) => errors.push(error_message(path, &e)),
            }
        }
        (s, errors)
    }

    pub fn parse(file: ConfigFile, text: &str) -> Result<Reloaded, String> {
        Ok(match file {
            ConfigFile::Config => Reloaded::Config(Rc::new(lemma_config::parse(text)?)),
            ConfigFile::Snippets => Reloaded::Snippets(Rc::new(SnippetSet::merged(SnippetSet::defaults(), SnippetSet::from_toml(text).map_err(|e| e.to_string())?))),
            ConfigFile::Prompts => Reloaded::Prompts(Rc::new(lemma_config::merge_prompts(lemma_config::default_prompts(), lemma_config::parse_prompts(text)?))),
        })
    }

    pub fn error_message(path: &Path, error: &str) -> String { format!("{} has errors, keeping the previous settings: {error}", path.display()) }

    pub async fn reload(files: &SettingsFiles, file: ConfigFile) -> Result<Reloaded, String> {
        let path = files.path(file);
        let text = match gio::File::for_path(path).load_contents_future().await {
            Ok((b, _)) => String::from_utf8(b.to_vec()).map_err(|_| format!("{} is not UTF-8", path.display()))?,
            Err(e) if e.matches(gio::IOErrorEnum::NotFound) => String::new(),
            Err(e) => return Err(format!("cannot read {}: {}", path.display(), e.message())),
        };
        parse(file, &text).map_err(|e| error_message(path, &e))
    }

    impl Watcher {
        pub fn start(files: &SettingsFiles, changed: impl Fn(ConfigFile) + 'static) -> Self {
            let targets = Rc::new(Targets { changed: Rc::new(changed), debouncers: std::array::from_fn(|_| Debouncer::new()), watched: RefCell::default() });
            let mut monitors = Vec::new();
            for file in ConfigFile::ALL {
                let path = files.path(file);
                if path.exists() && !path.is_file() { continue; }
                let link = path.to_path_buf();
                if let Some(m) = monitor(path, weak_cb!(&targets, |t| { t.update(file, &link); t.debounce(file); })) {
                    monitors.push(m);
                    targets.update(file, path);
                }
            }
            Self { monitors, targets }
        }
        pub fn len(&self) -> usize { self.monitors.len() }
        pub fn is_empty(&self) -> bool { self.monitors.is_empty() }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            self.monitors.iter().for_each(|m| { m.cancel(); });
            self.targets.watched.borrow_mut().drain(..).for_each(|(_, _, m)| { m.cancel(); });
            self.targets.debouncers.iter().for_each(Debouncer::cancel);
        }
    }

    impl Targets {
        fn update(self: &Rc<Self>, file: ConfigFile, path: &Path) {
            let target = lemma_core::canonicalize(path).ok().filter(|t| t.is_file() && std::path::absolute(path).ok().as_ref() != Some(t));
            let mut watched = self.watched.borrow_mut();
            if let Some(i) = watched.iter().position(|(f, _, _)| *f == file) {
                if Some(&watched[i].1) == target.as_ref() { return; }
                watched.remove(i).2.cancel();
            }
            if let Some(target) = target && let Some(m) = monitor(&target, weak_cb!(self, |t| t.debounce(file))) {
                watched.push((file, target, m));
            }
        }
        fn debounce(&self, file: ConfigFile) {
            let changed = self.changed.clone();
            self.debouncers[file as usize].trigger(RELOAD_DEBOUNCE, move || changed(file));
        }
    }

    fn monitor(path: &Path, f: impl Fn() + 'static) -> Option<gio::FileMonitor> {
        let file = gio::File::for_path(path);
        let dir = cfg!(windows).then(|| file.parent()).flatten();
        let flags = gio::FileMonitorFlags::WATCH_MOVES;
        let res = match &dir { Some(d) => d.monitor_directory(flags, gio::Cancellable::NONE), None => file.monitor_file(flags, gio::Cancellable::NONE) };
        let monitor = res.inspect_err(|e| tracing::warn!("cannot watch {}: {}", path.display(), e.message())).ok()?;
        let name = dir.and_then(|_| path.file_name()).map(|n| n.to_string_lossy().to_lowercase());
        monitor.connect_changed(move |_, ch, other, ev| {
            use gio::FileMonitorEvent as E;
            if matches!(ev, E::AttributeChanged | E::PreUnmount | E::Unmounted) { return; }
            let named = |gf: &gio::File| gf.basename().as_deref().and_then(Path::file_name).map(|b| b.to_string_lossy().to_lowercase()) == name;
            if name.is_none() || named(ch) || other.is_some_and(named) { f(); }
        });
        Some(monitor)
    }

    pub fn scan_config(cfg: &EditorCfg) -> Arc<ScanConfig> {
        let mut scan = ScanConfig::default();
        for env in cfg.math_envs.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if !scan.math_envs.iter().any(|e| e == env) { scan.math_envs.push(env.to_owned()); }
        }
        Arc::new(scan)
    }

    impl LiveConfig {
        pub fn new(config: Rc<Config>) -> Self { Self { versions: RefCell::new(vec![config]) } }
        pub fn get(&self) -> Rc<Config> { self.versions.borrow().last().cloned().expect("LiveConfig") }
        pub fn set(&self, config: Rc<Config>) { self.versions.borrow_mut().push(config); }
    }

    impl std::fmt::Debug for LiveConfig {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("LiveConfig").field("versions", &self.versions.borrow().len()).finish() }
    }
}

impl Deref for LiveConfig {
    type Target = Config;
    fn deref(&self) -> &Config {
        let ptr = Rc::as_ptr(self.versions.borrow().last().expect("LiveConfig"));
        // SAFETY: `versions` is append-only until `self` drops; `Config` is immutable behind `Rc`.
        unsafe { &*ptr }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    macro_rules! run_all { ($($s:tt)*) => { $($s)* }; }

    #[test]
    fn files_load_scan_and_live_config() {
        run_all! {
            let f = SettingsFiles::next_to("/tmp/x/my.toml".into());
            assert_eq!((&f.config, &f.snippets, &f.prompts), (&PathBuf::from("/tmp/x/my.toml"), &PathBuf::from("/tmp/x/snippets.toml"), &PathBuf::from("/tmp/x/prompts.toml")));
            assert_eq!(SettingsFiles::next_to("/dev/null".into()).path(ConfigFile::Snippets), Path::new("/dev/snippets.toml"));
            let dir = crate::fsutil::private_temp_dir("lemma-settings-").unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            let files = SettingsFiles::next_to(dir.join("config.toml"));
            std::fs::write(&files.config, "[editor]\nvim = true\n").unwrap();
            std::fs::write(&files.snippets, "[[snippet]]\ntrigger = \"zz\"\nbody = 'zeta'\nauto = true\n").unwrap();
            std::fs::write(&files.prompts, "[[prompt]]\nname = \"Shorten\"\nprompt = \"p\"\n").unwrap();
            let (s, errs) = load(Some(&files));
            assert!(errs.is_empty() && s.config.editor.vim && s.snippets.len() == SnippetSet::defaults().len() + 1);
            assert_eq!((s.prompts.len(), s.prompts[6].name.as_str()), (7, "Shorten"));
            std::fs::write(&files.config, "[editor]\nvim = 3\n").unwrap();
            std::fs::write(&files.prompts, "[[prompt]]\nname = 1\n").unwrap();
            let (s, errs) = load(Some(&files));
            assert!(errs.len() == 2 && errs[0].contains("config.toml has errors") && !s.config.editor.vim && s.prompts.len() == 6);
            std::fs::remove_dir_all(&dir).unwrap();
            let (s, errs) = load(Some(&SettingsFiles::next_to("/dev/null".into())));
            assert!(errs.is_empty() && *s.config == Config::default() && s.snippets.len() == SnippetSet::defaults().len());
            let mut cfg = EditorCfg::default();
            assert_eq!(*scan_config(&cfg), ScanConfig::default());
            cfg.math_envs = vec!["mathpar".into(), "align".into(), " ".into()];
            let scan = scan_config(&cfg);
            assert_eq!((scan.math_envs.len(), scan.math_envs.last().map(String::as_str)), (ScanConfig::default().math_envs.len() + 1, Some("mathpar")));
            let live = LiveConfig::new(Rc::new(Config::default()));
            let old: &Config = &live;
            let mut next = Config::default();
            next.editor.vim = true;
            live.set(Rc::new(next));
            assert!(live.editor.vim && !old.editor.vim && live.get().editor.vim);
        }
    }
}
