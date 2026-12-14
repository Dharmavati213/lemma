//! Which file to build and with which engine (§6).
use crate::process::read_capped;
use crate::{norm, resolve, with_tex};
use lemma_syntax::{FileIndex, IncludeKind, ProjectIndex, parse_magic};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

crate::pub_types! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Engine { PdfLatex, LuaLatex, XeLatex, Latexmkrc }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum RootSource { MagicComment, Subfiles, SelfDocument, IncludeGraph, Fls, Remembered, Unknown }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct RootGuess { pub root: Option<PathBuf>, pub source: RootSource }
}

const UNICODE_ENGINE_PACKAGES: &[&str] = &["fontspec", "unicode-math", "polyglossia"];
const FLS_SEARCH_DEPTH: usize = 4;
const MAX_FLS_BYTES: u64 = 16 << 20;

pub fn detect_root(
    file: &Path,
    text: &str,
    idx: &ProjectIndex,
    remembered: Option<&Path>,
) -> RootGuess {
    let dir = file.parent().unwrap_or(Path::new(""));
    let g = |root, source| RootGuess {
        root: Some(root),
        source,
    };
    let magic = parse_magic(text);
    if let Some(root) = magic.root {
        return g(tex_file(resolve(dir, &root)), RootSource::MagicComment);
    }
    if let Some(parent) = magic.subfiles_parent {
        return g(tex_file(resolve(dir, &parent)), RootSource::Subfiles);
    }
    if is_complete_document(text) {
        return g(norm(file), RootSource::SelfDocument);
    }
    if let Some(root) = include_graph_root(file, idx, remembered) {
        return g(root, RootSource::IncludeGraph);
    }
    if let Some(root) = fls_root(file) {
        return g(root, RootSource::Fls);
    }
    if let Some(root) = remembered.map(norm)
        && root.parent().is_some_and(|p| norm(file).starts_with(p))
    {
        return g(root, RootSource::Remembered);
    }
    RootGuess {
        root: None,
        source: RootSource::Unknown,
    }
}

pub fn detect_engine(root_text: &str, root_dir: &Path) -> Engine {
    detect_engine_inner(root_text, Some(root_dir))
}
pub fn detect_engine_from_source(root_text: &str) -> Engine {
    detect_engine_inner(root_text, None)
}
fn detect_engine_inner(root_text: &str, root_dir: Option<&Path>) -> Engine {
    if let Some(p) = parse_magic(root_text).program.as_deref() {
        let low = p.to_ascii_lowercase();
        if low.starts_with("lua") {
            return Engine::LuaLatex;
        }
        if low.starts_with("xe") {
            return Engine::XeLatex;
        }
        if low.starts_with("pdf") || low == "latex" || low == "tex" {
            return Engine::PdfLatex;
        }
    }
    if root_dir.is_some_and(|d| {
        ["latexmkrc", ".latexmkrc"]
            .iter()
            .any(|rc| d.join(rc).is_file())
    }) {
        return Engine::Latexmkrc;
    }
    for line in root_text.lines() {
        let code = lemma_core::comment_start(line).map_or(line, |at| &line[..at]);
        let begin = find_begin_document(code);
        let head = begin.map_or(code, |at| &code[..at]);
        for cmd in ["\\usepackage", "\\RequirePackage"] {
            for (at, _) in head.match_indices(cmd) {
                if let Some(list) = cmd_brace_arg(&head[at + cmd.len()..])
                    && list
                        .split(',')
                        .any(|p| UNICODE_ENGINE_PACKAGES.contains(&p.trim()))
                {
                    return Engine::LuaLatex;
                }
            }
        }
        if begin.is_some() {
            break;
        }
    }
    Engine::PdfLatex
}

fn cmd_brace_arg(rest: &str) -> Option<&str> {
    if !rest.starts_with(|c: char| c.is_whitespace() || matches!(c, '[' | '{')) {
        return None;
    }
    let mut s = rest.trim_start();
    if let Some(after) = s.strip_prefix('[') {
        s = after.split_once(']')?.1.trim_start();
    }
    s.strip_prefix('{')?.split_once('}').map(|(a, _)| a)
}
fn find_begin_document(code: &str) -> Option<usize> {
    code.match_indices("\\begin").find_map(|(at, _)| {
        code[at + 6..]
            .trim_start()
            .starts_with("{document}")
            .then_some(at)
    })
}
fn is_complete_document(text: &str) -> bool {
    let mut has_class = false;
    for line in text.lines() {
        let code = lemma_core::comment_start(line).map_or(line, |at| &line[..at]);
        if !has_class {
            has_class = code
                .match_indices("\\documentclass")
                .any(|(at, _)| cmd_brace_arg(&code[at + 14..]).is_some_and(|a| !a.is_empty()));
        }
        if find_begin_document(code).is_some() {
            return has_class;
        }
    }
    false
}
fn tex_file(path: PathBuf) -> PathBuf {
    if path.extension().is_none_or(|e| e == "tex") || path.exists() {
        return with_tex(path);
    }
    let mut name = path.clone().into_os_string();
    name.push(".tex");
    let with_ext = PathBuf::from(name);
    if with_ext.exists() { with_ext } else { path }
}

fn include_graph_root(
    file: &Path,
    idx: &ProjectIndex,
    remembered: Option<&Path>,
) -> Option<PathBuf> {
    let target = norm(file);
    let files: HashMap<PathBuf, &FileIndex> = idx
        .files
        .iter()
        .map(|(p, fi)| (norm(p), fi.as_ref()))
        .collect();
    let mut roots: Vec<_> = files
        .iter()
        .filter(|(p, fi)| {
            fi.has_documentclass
                && fi.has_begin_document
                && **p != target
                && reaches(&files, p, &target)
        })
        .map(|(p, _)| p)
        .collect();
    roots.sort();
    let rem = remembered.map(norm);
    roots
        .iter()
        .find(|r| Some(r.as_path()) == rem.as_deref())
        .or(roots.first())
        .map(|r| (*r).clone())
}

fn reaches(files: &HashMap<PathBuf, &FileIndex>, root: &Path, target: &Path) -> bool {
    let (root_dir, target_bib) = (
        root.parent().unwrap_or(Path::new("")),
        target.extension() == Some("bib".as_ref()),
    );
    let (mut seen, mut todo) = (
        HashSet::from([root.to_path_buf()]),
        vec![root.to_path_buf()],
    );
    while let Some(cur) = todo.pop() {
        let Some(fi) = files.get(&cur) else { continue };
        let cur_dir = cur.parent().unwrap_or(Path::new(""));
        for inc in &fi.includes {
            let is_bib = matches!(
                inc.kind,
                IncludeKind::Bibliography | IncludeKind::BibResource
            );
            let is_tex = matches!(
                inc.kind,
                IncludeKind::Input
                    | IncludeKind::Include
                    | IncludeKind::Subfile
                    | IncludeKind::Import
            );
            if !(is_tex || (target_bib && is_bib)) {
                continue;
            }
            let ext = if is_bib { "bib" } else { "tex" };
            for base in [root_dir, cur_dir] {
                let w = resolve(base, Path::new(inc.target.trim()));
                let cands = if w.extension().is_some_and(|e| e == ext) {
                    [Some(w), None]
                } else {
                    let mut n = w.clone().into_os_string();
                    n.push(".");
                    n.push(ext);
                    [Some(PathBuf::from(n)), Some(w)]
                };
                for c in cands.into_iter().flatten() {
                    if c == target {
                        return true;
                    }
                    if is_tex && files.contains_key(&c) && seen.insert(c.clone()) {
                        todo.push(c);
                    }
                }
            }
        }
    }
    false
}

fn fls_root(file: &Path) -> Option<PathBuf> {
    let target = lemma_core::canonicalize(file).unwrap_or_else(|_| norm(file));
    for anc in file.parent()?.ancestors().take(FLS_SEARCH_DEPTH) {
        for dir in [anc.join(".build"), anc.to_path_buf()] {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for p in entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension() == Some("fls".as_ref()))
            {
                let Some(fls) = read_capped(&p, MAX_FLS_BYTES) else {
                    continue;
                };
                let Some(pwd) = fls
                    .lines()
                    .find_map(|l| l.strip_prefix("PWD "))
                    .map(PathBuf::from)
                else {
                    continue;
                };
                if fls
                    .lines()
                    .filter_map(|l| l.strip_prefix("INPUT "))
                    .any(|i| resolve(&pwd, Path::new(i)) == target)
                {
                    let mut name = p.file_stem()?.to_os_string();
                    name.push(".tex");
                    let root = pwd.join(name);
                    if root.is_file() {
                        return Some(root);
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn engine_and_root_detection() {
        let dir = tempfile::tempdir().unwrap();
        macro_rules! chk {
            (eng $($t:literal => $e:ident;)*) => { $(assert_eq!(detect_engine($t, dir.path()), Engine::$e, "{:?}", $t);)* };
            (root $idx:expr; $($f:literal, $t:expr, $r:expr => $w:expr;)*) => {
                $(let r: Option<&str> = $r; assert_eq!(detect_root(Path::new($f), $t, &$idx, r.map(Path::new)), $w);)*
            };
        }
        chk! { eng
            "\\documentclass{article}\n" => PdfLatex; "% !TEX program = lualatex\n" => LuaLatex;
            "%!TeX TS-program = xelatex\n" => XeLatex; "% !TEX program = pdflatex\n\\usepackage{fontspec}\n" => PdfLatex;
            "\\usepackage[math-style=ISO]{unicode-math}\n" => LuaLatex; "\\usepackage{amsmath, polyglossia}\n" => LuaLatex;
            "% \\usepackage{fontspec}\n" => PdfLatex; "\\usepackage{fontspecx}\n" => PdfLatex;
            "% !TEX program = latexmk\n\\usepackage{fontspec}\n" => LuaLatex;
            "\\documentclass{article}\n\\begin{document}\n\\usepackage{fontspec}\n" => PdfLatex;
        }
        for rc in ["latexmkrc", ".latexmkrc"] {
            let d = tempfile::tempdir().unwrap();
            fs::write(d.path().join(rc), "$pdf_mode = 4;\n").unwrap();
            assert_eq!(
                detect_engine("\\usepackage{fontspec}\n", d.path()),
                Engine::Latexmkrc
            );
            assert_eq!(
                detect_engine("% !TEX program = xelatex\n", d.path()),
                Engine::XeLatex
            );
        }
        let none = ProjectIndex::default();
        let doc = "\\documentclass{article}\n\\begin{document}\nx\n\\end{document}\n";
        let found = |p: &str, source| RootGuess {
            root: Some(PathBuf::from(p)),
            source,
        };
        let unk = RootGuess {
            root: None,
            source: RootSource::Unknown,
        };
        chk! { root none;
            "/p/ch/a.tex", "% !TEX root = ../main.tex\n", None => found("/p/main.tex", RootSource::MagicComment);
            "/p/ch/a.tex", "%!TeX root=../main\n", None => found("/p/main.tex", RootSource::MagicComment);
            "/p/ch/a.tex", "\\documentclass[../main]{subfiles}\n", None => found("/p/main.tex", RootSource::Subfiles);
            "/p/./main.tex", doc, None => found("/p/main.tex", RootSource::SelfDocument);
            "/p/ch/a.tex", "% \\documentclass{a}\n\\begin{document}\n", Some("/p/main.tex") => found("/p/main.tex", RootSource::Remembered);
            "/q/notes.tex", "\\section{A}\n", Some("/p/main.tex") => unk.clone();
            "/p/a.tex", "\\section{A}\n", None => unk.clone();
        }
        use IncludeKind::*;
        let mut idx = ProjectIndex::default();
        macro_rules! add { ($($p:literal, $c:expr => [$($k:ident : $t:literal),*];)*) => { $({
            let fi = FileIndex {
                includes: vec![$(lemma_syntax::Include { kind: $k, target: $t.into(), line: 0 }),*],
                has_documentclass: $c, has_begin_document: $c, ..FileIndex::default()
            };
            idx.files.insert(PathBuf::from($p), Arc::new(fi));
        })* }; }
        add! {
            "/p/main.tex", true => [Input: "chapters/intro", Graphics: "fig/a"];
            "/p/chapters/intro.tex", false => [Include: "chapters/sub/deep"];
            "/p/chapters/sub/deep.tex", false => [];
            "/p/other.tex", true => [Input: "chapters/sub/deep.tex"];
            "/p/fig/a.tex", false => [];
            "/q/rel.tex", true => [Subfile: "parts/x"];
            "/q/parts/x.tex", false => [Input: "y"];
            "/q/parts/y.tex", false => [];
        }
        chk! { root idx;
            "/p/chapters/intro.tex", "", None => found("/p/main.tex", RootSource::IncludeGraph);
            "/p/chapters/sub/deep.tex", "", Some("/p/other.tex") => found("/p/other.tex", RootSource::IncludeGraph);
            "/p/fig/a.tex", "", None => unk;
            "/q/parts/y.tex", "", None => found("/q/rel.tex", RootSource::IncludeGraph);
        }
        let p = lemma_core::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(p.join(".build")).unwrap();
        fs::create_dir_all(p.join("chapters")).unwrap();
        fs::write(p.join("thesis.tex"), "\\documentclass{book}").unwrap();
        fs::write(p.join("chapters/one.tex"), "\\chapter{One}").unwrap();
        fs::write(
            p.join(".build/thesis.fls"),
            format!("PWD {}\nINPUT ./chapters/one.tex\n", p.display()),
        )
        .unwrap();
        assert_eq!(
            detect_root(&p.join("chapters/one.tex"), "", &none, None),
            RootGuess {
                root: Some(p.join("thesis.tex")),
                source: RootSource::Fls
            }
        );
        assert_eq!(
            detect_root(&p.join("chapters/two.tex"), "", &none, None).source,
            RootSource::Unknown
        );
    }
}
