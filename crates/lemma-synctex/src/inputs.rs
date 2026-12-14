//! `Input:` records of a synctex file and path helpers.

use std::ffi::CString;
use std::path::{Path, PathBuf};

use lemma_core::path::normalize_lexical as norm;

#[derive(Debug)]
pub(crate) struct Input {
    pub tag: i32,
    pub name: CString,
    pub path: PathBuf,
    pub cwd: Option<PathBuf>,
    pub rel: Option<PathBuf>,
}

impl Input {
    pub(crate) fn new(tag: i32, name: CString) -> Self {
        let mut bytes = name.as_bytes();
        let foreign =
            cfg!(unix) && matches!(bytes, [d, b':', b'/' | b'\\', ..] if d.is_ascii_alphabetic());
        let slashed: Vec<u8>;
        if foreign {
            slashed = bytes
                .iter()
                .map(|&b| if b == b'\\' { b'/' } else { b })
                .collect();
            bytes = &slashed;
        }
        let rec = path_from(bytes);
        let sep = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
        let (cwd, rel) = if rec.has_root() || foreign {
            bytes
                .windows(3)
                .position(|w| sep(w[0]) && w[1] == b'.' && sep(w[2]))
                .map_or((None, None), |i| {
                    (
                        Some(norm(&path_from(&bytes[..i]))),
                        Some(norm(&path_from(&bytes[i + 3..]))),
                    )
                })
        } else {
            (None, Some(norm(&rec)))
        };
        Input {
            tag,
            path: norm(&rec),
            name,
            cwd,
            rel,
        }
    }
}

fn path_from(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    return PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes));
    #[cfg(windows)]
    return PathBuf::from(String::from_utf8_lossy(bytes).into_owned());
}

pub(crate) fn c_path(path: &Path) -> Option<CString> {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    #[cfg(windows)]
    let bytes = path.to_str()?.as_bytes();
    CString::new(bytes).ok()
}

pub(crate) fn common_suffix_len(a: &Path, b: &Path) -> usize {
    a.components()
        .rev()
        .zip(b.components().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_splitting_normalize_and_suffix() {
        let inp = |s: &str| Input::new(1, CString::new(s).unwrap());
        #[cfg(unix)]
        for (raw, cwd, rel, path) in [
            (
                "/home/u/paper/./chapters/./intro.tex",
                Some("/home/u/paper"),
                Some("chapters/intro.tex"),
                "/home/u/paper/chapters/intro.tex",
            ),
            (
                "C:/Users/u/paper/./chapters/./intro.tex",
                Some("C:/Users/u/paper"),
                Some("chapters/intro.tex"),
                "C:/Users/u/paper/chapters/intro.tex",
            ),
            (
                r"d:\Thesis\.\ch\a.tex",
                Some("d:/Thesis"),
                Some("ch/a.tex"),
                "d:/Thesis/ch/a.tex",
            ),
            (
                r"D:\Thesis/.\main.tex",
                Some("D:/Thesis"),
                Some("main.tex"),
                "D:/Thesis/main.tex",
            ),
            (
                "C:/texlive/2026/texmf-dist/tex/latex/amscls/amsart.cls",
                None,
                None,
                "C:/texlive/2026/texmf-dist/tex/latex/amscls/amsart.cls",
            ),
            (
                "/usr/share/texmf-dist/tex/latex/amscls/amsart.cls",
                None,
                None,
                "/usr/share/texmf-dist/tex/latex/amscls/amsart.cls",
            ),
            ("a:b/c.tex", None, Some("a:b/c.tex"), "a:b/c.tex"),
            (
                r"/home/u/paper/./odd\name.tex",
                Some("/home/u/paper"),
                Some(r"odd\name.tex"),
                r"/home/u/paper/odd\name.tex",
            ),
        ] {
            let i = inp(raw);
            assert_eq!(
                (
                    i.name.as_bytes(),
                    i.cwd.as_deref(),
                    i.rel.as_deref(),
                    i.path.as_path()
                ),
                (
                    raw.as_bytes(),
                    cwd.map(Path::new),
                    rel.map(Path::new),
                    Path::new(path)
                ),
                "{raw}"
            );
        }
        let i = inp("./chapters/../sections/a.tex");
        assert_eq!(
            (i.cwd, i.rel.as_deref(), i.path.as_path()),
            (
                None,
                Some(Path::new("sections/a.tex")),
                Path::new("sections/a.tex")
            )
        );
        assert_eq!(
            inp("../shared/macros.tex").rel.as_deref(),
            Some(Path::new("../shared/macros.tex"))
        );
        for (r, w) in [
            ("/a/./b/../c", "/a/c"),
            ("/../a", "/a"),
            ("a/../../b", "../b"),
            ("./a//b/", "a/b"),
            (".", ""),
        ] {
            assert_eq!(norm(Path::new(r)), Path::new(w));
        }
        let a = Path::new("/old/proj/chapters/yoneda.tex");
        for (b, n) in [
            ("/new/proj/chapters/yoneda.tex", 3),
            ("chapters/yoneda.tex", 2),
            ("/x/oneda.tex", 0),
            ("/old/proj/chapters/yoneda.tex", 5),
        ] {
            assert_eq!(common_suffix_len(a, Path::new(b)), n);
        }
    }
}
