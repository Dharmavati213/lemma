//! Lexical path helpers that never touch the file system.

use std::path::{Component, Path, PathBuf};

/// Drops `.` components and folds each `..` into the component before it, without touching the
/// file system.
///
/// A leading `..` of a relative path is kept; `..` at the root is dropped (`/..` is `/`).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::CurDir | Component::ParentDir) | None => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// File name suffixes of LaTeX / latexmk / rsT generated build artifacts (lowercase, including the
/// leading dot). Used to hide build clutter from file trees, agent listings, and SyncTeX inverse
/// search.
pub const TEX_ARTIFACT_SUFFIXES: &[&str] = &[
    ".acn",
    ".acr",
    ".alg",
    ".aux",
    ".bbl",
    ".bbl-save-error",
    ".bcf",
    ".bcf-save-error",
    ".blg",
    ".brf",
    ".dvi",
    ".fdb_latexmk",
    ".fls",
    ".glg",
    ".glo",
    ".gls",
    ".idx",
    ".ilg",
    ".ind",
    ".ist",
    ".loa",
    ".lof",
    ".log",
    ".lol",
    ".lot",
    ".nav",
    ".out",
    ".ps",
    ".rstex-fls",
    ".rstex-state",
    ".rstex-tmp",
    ".rstex-tools",
    ".run.xml",
    ".snm",
    ".synctex",
    ".synctex(busy)",
    ".synctex.gz",
    ".tdo",
    ".thm",
    ".toc",
    ".vrb",
    ".xdv",
];

/// True when a file name ends with a known TeX / latexmk / rsT generated artifact suffix
/// (ASCII case-insensitive).
pub fn is_tex_artifact_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    TEX_ARTIFACT_SUFFIXES.iter().any(|s| lower.ends_with(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tex_artifact_names_are_recognized() {
        for name in [
            "main.aux",
            "main.fdb_latexmk",
            "main.synctex.gz",
            "main.synctex(busy)",
            "main.run.xml",
            "main.rstex-state",
            "main.rstex-tools",
            "main.rstex-fls",
            "main.pdf.rstex-tmp",
            "main.rstex.log",
            "main.bcf-SAVE-ERROR",
            "MAIN.AUX",
        ] {
            assert!(is_tex_artifact_name(name), "expected artifact: {name}");
        }
        for name in ["main.tex", "refs.bib", "style.sty", "main.pdf", "README.md"] {
            assert!(!is_tex_artifact_name(name), "expected source: {name}");
        }
    }

    #[test]
    fn normalize_lexical_folds_dots() {
        assert_eq!(
            normalize_lexical(Path::new("/a/./b/../c.tex")),
            Path::new("/a/c.tex")
        );
        assert_eq!(
            normalize_lexical(Path::new("./main.tex")),
            Path::new("main.tex")
        );
        assert_eq!(normalize_lexical(Path::new("../x/../y")), Path::new("../y"));
        assert_eq!(normalize_lexical(Path::new("/../a")), Path::new("/a"));
        assert_eq!(normalize_lexical(Path::new("a/../../b")), Path::new("../b"));
        assert_eq!(normalize_lexical(Path::new("./a//b/")), Path::new("a/b"));
        assert_eq!(normalize_lexical(Path::new(".")), Path::new(""));
    }
}
