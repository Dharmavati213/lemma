//! [`CompletionDb`]: loaded package tables, merged.

use crate::tables::{self, GenCmd, GenEnv, META, Package};
use crate::{CmdEntry, EnvEntry};
use lemma_snippets::{Chunk, parse_body};
use lemma_syntax::ArgKind;
use std::collections::HashMap;
use std::sync::LazyLock;

static BUILTIN_DB: LazyLock<CompletionDb> = LazyLock::new(|| {
    let mut db = CompletionDb::empty();
    for p in "latex-document latex-dev amsmath amssymb amsthm".split(' ') {
        db.load(p, true, 0);
    }
    db
});

#[derive(Clone, Debug)]
pub(crate) struct Table<T: 'static>(
    pub Vec<(&'static T, bool)>,
    pub Vec<&'static str>,
    HashMap<&'static str, usize>,
);
impl<T: 'static> Table<T> {
    fn new() -> Self {
        Self(Vec::new(), Vec::new(), HashMap::new())
    }
    fn insert(&mut self, name: &'static str, item: &'static T, builtin: bool) {
        self.2.entry(name).or_insert_with(|| {
            self.0.push((item, builtin));
            self.1.push(name);
            self.0.len() - 1
        });
    }
    fn get(&self, name: &str) -> Option<&'static T> {
        self.2.get(name).map(|&i| self.0[i].0)
    }
}

/// L1 tables plus the tables of packages loaded via [`Self::load_packages`].
#[derive(Clone, Debug)]
pub struct CompletionDb {
    loaded: Vec<&'static Package>,
    pub(crate) cmds: Table<GenCmd>,
    pub(crate) envs: Table<GenEnv>,
    args: HashMap<&'static str, ArgKind>,
}
impl Default for CompletionDb {
    fn default() -> Self {
        Self::builtin()
    }
}

impl CompletionDb {
    pub fn builtin() -> Self {
        BUILTIN_DB.clone()
    }
    pub fn empty() -> Self {
        let (cmds, envs) = (Table::new(), Table::new());
        Self {
            loaded: Vec::new(),
            cmds,
            envs,
            args: HashMap::new(),
        }
    }
    pub fn load_packages(&mut self, names: &[String]) {
        names.iter().for_each(|n| self.load(n.trim(), false, 0));
    }
    fn load(&mut self, name: &str, builtin: bool, depth: usize) {
        if depth > 16 || self.is_loaded(name) {
            return;
        }
        if let Some(pkg) = tables::package(name) {
            self.loaded.push(pkg);
            pkg.2
                .iter()
                .for_each(|c| self.cmds.insert(c.0.name, c, builtin));
            pkg.3
                .iter()
                .for_each(|e| self.envs.insert(e.0.name, e, builtin));
            pkg.4
                .iter()
                .for_each(|&(c, k)| _ = self.args.entry(c).or_insert(k));
            pkg.1
                .iter()
                .for_each(|inc| self.load(inc, builtin, depth + 1));
        }
    }
    pub(crate) fn is_loaded(&self, pkg: &str) -> bool {
        self.loaded.iter().any(|p| p.0 == pkg)
    }
    pub fn loaded_packages(&self) -> Vec<&'static str> {
        self.loaded.iter().map(|p| p.0).collect()
    }
    pub fn available_packages() -> Vec<&'static str> {
        META.1.iter().map(|p| p.0).collect()
    }
    pub fn counts(&self) -> (usize, usize) {
        (self.cmds.0.len(), self.envs.0.len())
    }
    pub fn commands(&self) -> impl Iterator<Item = &'static CmdEntry> + '_ {
        self.cmds.0.iter().map(|c| &c.0.0)
    }
    pub fn environments(&self) -> impl Iterator<Item = &'static EnvEntry> + '_ {
        self.envs.0.iter().map(|e| &e.0.0)
    }
    pub fn command(&self, name: &str) -> Option<&'static CmdEntry> {
        self.cmds.get(name).map(|c| &c.0)
    }
    pub fn environment(&self, name: &str) -> Option<&'static EnvEntry> {
        self.envs.get(name).map(|e| &e.0)
    }
    pub fn arg_kind(&self, cmd: &str) -> Option<ArgKind> {
        self.args
            .get(cmd)
            .or_else(|| self.args.get(cmd.strip_suffix('*')?))
            .copied()
    }
    pub fn env_snippet(&self, name: &str) -> Vec<Chunk> {
        let body = self.environment(name).map_or("\n  $0\n", |e| e.body);
        let esc = name.replace('$', "${$}");
        let stop = Chunk::Stop {
            n: 0,
            default: String::new(),
        };
        let (a, b) = (
            format!("\\begin{{{name}}}\n  "),
            format!("\n\\end{{{name}}}"),
        );
        parse_body(&format!("\\begin{{{esc}}}{body}\\end{{{esc}}}"))
            .unwrap_or_else(|_| vec![Chunk::Text(a), stop, Chunk::Text(b)])
    }
}

/// First `\documentclass[…]{name}` outside comments, before `\begin{document}`.
pub fn document_class(text: &str) -> Option<&str> {
    fn skip(mut s: &str) -> &str {
        while let Some(c) = s.trim_start().strip_prefix('%') {
            s = c.find('\n').map_or("", |i| &c[i + 1..]);
        }
        s.trim_start()
    }
    let mut i = 0;
    while let Some(off) = text[i..].find(['\\', '%']) {
        i += off;
        let tail = &text[i..];
        if tail.starts_with('%') {
            i += tail.find('\n').map_or(tail.len(), |n| n + 1);
        } else if let Some(after) = tail.strip_prefix("\\documentclass") {
            if !after.starts_with(|c: char| c.is_ascii_alphabetic()) {
                let mut r = skip(after);
                if let Some(opts) = r.strip_prefix('[') {
                    r = skip(&opts[opts.find(']')? + 1..]);
                }
                let arg = r.strip_prefix('{')?;
                let name = arg[..arg.find('}')?].trim();
                return (!name.is_empty()).then_some(name);
            }
            i += 14;
        } else if tail.starts_with("\\begin{document}") {
            return None;
        } else {
            i += 1 + text[i + 1..].chars().next().map_or(0, char::len_utf8);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_classes_and_builtin() {
        for (s, w) in [
            ("\\documentclass[11pt]{amsart}\n", Some("amsart")),
            (
                "% \\documentclass{book}\n\\documentclass[\n a4, % p\n]{ article }",
                Some("article"),
            ),
            ("\\documentclass{}", None),
            ("\\begin{document}\\documentclass{x}", None),
            ("50\\% \\documentclass{memoir}", Some("memoir")),
            ("no class", None),
        ] {
            assert_eq!(document_class(s), w, "{s}");
        }
        let mut db = CompletionDb::builtin();
        let l = db.loaded_packages();
        for p in "latex-document latex-dev amsmath amstext amsopn amsbsy amssymb amsfonts amsthm"
            .split(' ')
        {
            assert!(l.contains(&p), "{p}");
        }
        assert!(!db.is_loaded("hyperref") && db.command("cref").is_none());
        assert!(db.command("frac").is_some() && db.command("alpha").unwrap().glyph == Some('α'));
        assert!(db.environment("align*").unwrap().math && db.environment("proof").is_some());
        let (n0, _) = db.counts();
        let pkgs = [
            "class-amsart",
            "tikz-cd",
            "cleveref",
            "natbib",
            "graphicx",
            "nope",
        ]
        .map(Into::into);
        db.load_packages(&pkgs);
        assert!(
            db.command("subjclass").is_some()
                && db.is_loaded("tikz")
                && db.environment("tikzcd").is_some()
        );
        assert_eq!(db.command("cite").unwrap().snippet, r"\cite{$1}");
        assert!(db.counts().0 > n0);
        let n1 = db.counts();
        db.load_packages(&["cleveref".into()]);
        assert_eq!(db.counts(), n1);
        assert_eq!(db.arg_kind("cref*"), Some(ArgKind::Ref));
        assert_eq!(
            (db.arg_kind("includegraphics"), db.arg_kind("frac")),
            (Some(ArgKind::File), None)
        );
        let txt = |n| -> String {
            db.env_snippet(n)
                .iter()
                .map(|c| match c {
                    Chunk::Text(t) => t.clone(),
                    Chunk::Stop { n, .. } | Chunk::Mirror(n) => format!("${n}"),
                })
                .collect()
        };
        assert_eq!(
            txt("itemize"),
            "\\begin{itemize}\n  \\item $0\n\\end{itemize}"
        );
        assert_eq!(txt("alignat"), "\\begin{alignat}{$1}\n  $0\n\\end{alignat}");
        assert_eq!(txt("theorem"), "\\begin{theorem}\n  $0\n\\end{theorem}");
    }
}
