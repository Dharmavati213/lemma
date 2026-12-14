//! Lexical path helpers that never touch the file system.
use std::path::{Component, Path, PathBuf};

pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => drop(out.pop()),
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::CurDir | Component::ParentDir) | None => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

macro_rules! list { ($($s:literal),* $(,)?) => { &[$($s),*] }; }
pub const TEX_ARTIFACT_SUFFIXES: &[&str] = list! {
    ".acn", ".acr", ".alg", ".aux", ".bbl", ".bbl-save-error", ".bcf", ".bcf-save-error",
    ".blg", ".brf", ".dvi", ".fdb_latexmk", ".fls", ".glg", ".glo", ".gls", ".idx", ".ilg",
    ".ind", ".ist", ".loa", ".lof", ".log", ".lol", ".lot", ".nav", ".out", ".ps",
    ".rstex-fls", ".rstex-state", ".rstex-tmp", ".rstex-tools", ".run.xml", ".snm",
    ".synctex", ".synctex(busy)", ".synctex.gz", ".tdo", ".thm", ".toc", ".vrb", ".xdv",
};

pub fn is_tex_artifact_name(name: &str) -> bool {
    let b = name.as_bytes();
    TEX_ARTIFACT_SUFFIXES
        .iter()
        .any(|s| b.len() >= s.len() && b[b.len() - s.len()..].eq_ignore_ascii_case(s.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tex_artifacts_and_normalize() {
        let yes = "main.aux main.fdb_latexmk main.synctex.gz main.synctex(busy) main.run.xml main.rstex-state main.pdf.rstex-tmp main.bcf-SAVE-ERROR MAIN.AUX";
        let no = "main.tex refs.bib style.sty main.pdf README.md";
        assert!(
            yes.split(' ').all(is_tex_artifact_name) && !no.split(' ').any(is_tex_artifact_name)
        );
        for pair in "/a/./b/../c.tex=/a/c.tex|./main.tex=main.tex|../x/../y=../y|/../a=/a|a/../../b=../b|./a//b/=a/b|.=".split('|') {
            let (i, e) = pair.split_once('=').unwrap();
            assert_eq!(normalize_lexical(Path::new(i)), Path::new(e));
        }
    }
}
