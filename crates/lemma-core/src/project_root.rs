use std::{ffi::OsString, fmt, fs, io, path::*};

const MAX_SYMLINK_HOPS: u32 = 40;

crate::pub_types! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum PathError { OutsideProject(PathBuf), Io(String) }
}
impl PathError {
    fn io(p: &Path, e: impl fmt::Display) -> Self {
        Self::Io(format!("{}: {e}", agent_path(p)))
    }
}
impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutsideProject(p) => write!(f, "path outside project root: {}", p.display()),
            Self::Io(m) => f.write_str(m),
        }
    }
}
impl std::error::Error for PathError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRoot(PathBuf);
impl ProjectRoot {
    pub fn new(dir: &Path) -> io::Result<Self> {
        let root = canonicalize(dir)?;
        if root.is_dir() {
            Ok(Self(root))
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{} is not a directory", root.display()),
            ))
        }
    }
    crate::getters! {
        path(&self) -> &Path => &self.0;
        relative<'a>(&self, p: &'a Path) -> Option<&'a Path> => below(&self.0, p);
        agent_name(&self, p: &Path) -> String => agent_path(self.relative(p).unwrap_or(p));
    }
    pub fn resolve(&self, p: &Path) -> Result<PathBuf, PathError> {
        let res = canonicalize_lenient(&self.0.join(p), 0)?;
        below(&self.0, &res)
            .map(|_| res.clone())
            .ok_or(PathError::OutsideProject(res))
    }
}

pub fn agent_path(path: &Path) -> String {
    let shown = path.display().to_string();
    #[cfg(windows)]
    let shown = windows::slashed(path, shown);
    shown
}
pub fn agent_text(text: &str, path: &Path) -> String {
    let (native, shown) = (path.display().to_string(), agent_path(path));
    if native == shown || native.is_empty() {
        text.into()
    } else {
        text.replace(&native, &shown)
    }
}
fn below<'a>(root: &Path, p: &'a Path) -> Option<&'a Path> {
    if let Ok(rest) = p.strip_prefix(root) {
        return Some(rest);
    }
    #[cfg(windows)]
    if let Some(v) = windows::verbatim(root)
        && let Ok(rest) = p.strip_prefix(&v)
    {
        return Some(rest);
    }
    None
}
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let c = fs::canonicalize(path)?;
    #[cfg(windows)]
    let c = windows::plain(c);
    Ok(c)
}

fn canonicalize_lenient(path: &Path, hops: u32) -> Result<PathBuf, PathError> {
    match canonicalize(path) {
        Ok(c) => return Ok(c),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(PathError::io(path, e)),
    }
    let comps: Vec<_> = path.components().collect();
    let mut split = comps.len();
    let (existing, meta) = loop {
        let pfx: PathBuf = comps[..split].iter().collect();
        match fs::symlink_metadata(&pfx) {
            Ok(m) => break (pfx, m),
            Err(e) if e.kind() == io::ErrorKind::NotFound && split > 1 => split -= 1,
            Err(e) => return Err(PathError::io(&pfx, e)),
        }
    };
    let tail: Vec<OsString> = comps[split..]
        .iter()
        .map(|c| match c {
            Component::Normal(n) => Ok(n.to_os_string()),
            _ => Err(PathError::OutsideProject(path.to_path_buf())),
        })
        .collect::<Result<_, _>>()?;
    let mut res = match canonicalize(&existing) {
        Ok(base) => base,
        Err(e) if e.kind() == io::ErrorKind::NotFound && meta.is_symlink() => {
            if hops >= MAX_SYMLINK_HOPS {
                return Err(PathError::io(path, "too many levels of symbolic links"));
            }
            let target = fs::read_link(&existing).map_err(|e| PathError::io(&existing, e))?;
            let mut next = existing.parent().unwrap_or(Path::new("/")).join(target);
            next.extend(&tail);
            return canonicalize_lenient(&next, hops + 1);
        }
        Err(e) => return Err(PathError::io(&existing, e)),
    };
    res.extend(&tail);
    Ok(res)
}

#[cfg(windows)]
mod windows {
    use std::path::{Component, Path, PathBuf, Prefix};
    pub(super) fn plain(path: PathBuf) -> PathBuf {
        let (Some(Component::Prefix(p)), Some(t)) = (path.components().next(), path.to_str())
        else {
            return path;
        };
        let s = match p.kind() {
            Prefix::VerbatimDisk(_) => t[4..].into(),
            Prefix::VerbatimUNC(..) => format!(r"\\{}", &t[8..]),
            _ => return path,
        };
        let short = s.encode_utf16().count() < 260;
        let pl = PathBuf::from(s);
        let ok = pl.components().all(|c| match c {
            Component::Normal(n) => win32_name(n),
            _ => true,
        });
        if short && ok { pl } else { path }
    }
    pub(super) fn slashed(path: &Path, shown: String) -> String {
        if matches!(path.components().next(), Some(Component::Prefix(p)) if p.kind().is_verbatim())
        {
            shown
        } else {
            shown.replace('\\', "/")
        }
    }
    pub(super) fn verbatim(path: &Path) -> Option<PathBuf> {
        let (Some(Component::Prefix(p)), Some(t)) = (path.components().next(), path.to_str())
        else {
            return None;
        };
        match p.kind() {
            Prefix::Disk(_) => Some(PathBuf::from(format!(r"\\?\{t}"))),
            Prefix::UNC(..) => Some(PathBuf::from(format!(r"\\?\UNC\{}", &t[2..]))),
            _ => None,
        }
    }
    fn win32_name(name: &std::ffi::OsStr) -> bool {
        let Some(name) = name.to_str() else {
            return false;
        };
        if name.is_empty()
            || name.ends_with(['.', ' '])
            || name.chars().any(|c| c < ' ' || r#"<>:"/\|?*"#.contains(c))
        {
            return false;
        }
        let u = name
            .split('.')
            .next()
            .unwrap_or(name)
            .trim_end()
            .to_ascii_uppercase();
        let dev = matches!(&*u, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$");
        let port = (u.starts_with("COM") || u.starts_with("LPT"))
            && u.chars().count() == 4
            && u.chars()
                .nth(3)
                .is_some_and(|d| "0123456789¹²³".contains(d));
        !dev && !port
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[test]
    fn resolve_escapes_relative_symlinks_and_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let (proj, out) = (tmp.path().join("proj"), tmp.path().join("outside"));
        fs::create_dir_all(proj.join("sub")).unwrap();
        fs::create_dir_all(&out).unwrap();
        for (p, s) in [("main.tex", "\\documentclass{article}"), ("sub/a.tex", "a")] {
            fs::write(proj.join(p), s).unwrap();
        }
        fs::write(out.join("secret.txt"), "secret").unwrap();
        let (root, out) = (ProjectRoot::new(&proj).unwrap(), canonicalize(out).unwrap());
        let (r, res) = (root.path(), |s: &str| root.resolve(Path::new(s)));
        let refused = |x| matches!(x, Err(PathError::OutsideProject(_)));
        assert!(
            r.is_absolute()
                && ProjectRoot::new(&r.join("main.tex")).is_err()
                && ProjectRoot::new(&r.join("missing")).is_err()
        );
        macro_rules! ok { ($($p:literal => $e:literal;)*) => { $(assert_eq!(res($p), Ok(if $e.is_empty() { r.to_path_buf() } else { r.join($e) }));)* }; }
        ok! { "main.tex" => "main.tex"; "./sub/../sub/a.tex" => "sub/a.tex"; "." => ""; "new.tex" => "new.tex"; "chapters/two/new.tex" => "chapters/two/new.tex"; }
        let sib = r.with_file_name("proj2");
        fs::create_dir_all(&sib).unwrap();
        assert!(
            "../outside/secret.txt|sub/../../outside/new.txt|..|newdir/../../outside/x"
                .split('|')
                .all(|p| refused(res(p)))
        );
        assert!(
            refused(root.resolve(&out.join("secret.txt")))
                && refused(root.resolve(&sib.join("x.tex")))
        );
        #[cfg(unix)]
        assert!(refused(res("newdir/../x.tex")));
        #[cfg(windows)]
        assert_eq!(res("newdir/../x.tex"), Ok(r.join("x.tex")));
        let file = r.join("sub/a.tex");
        macro_rules! eq { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        eq! {
            root.resolve(&file) => Ok(file.clone()); root.relative(&file) => Some(Path::new("sub/a.tex")); root.relative(&out) => None;
            agent_path(Path::new("chapters/two/intro.tex")) => "chapters/two/intro.tex"; root.agent_name(&file) => "sub/a.tex";
            root.agent_name(&out.join("secret.txt")) => agent_path(&out.join("secret.txt"));
            PathError::OutsideProject("/etc/passwd".into()).to_string() => "path outside project root: /etc/passwd";
        }
        let through = r.join("main.tex/x.tex");
        match res("main.tex/x.tex") {
            Err(PathError::Io(m)) => assert!(m.starts_with(&format!("{}: ", agent_path(&through)))),
            other => assert_eq!(other, Ok(through)),
        }
        #[cfg(unix)]
        {
            macro_rules! lnk { ($($d:expr => $n:literal;)*) => { $(symlink($d, r.join($n)).unwrap();)* }; }
            lnk! {
                out.as_path() => "link"; out.join("secret.txt") => "secret-link.txt"; out.join("not-yet.txt") => "dangling-out";
                "sub/not-yet.tex" => "dangling-in"; "loop-b" => "loop-a"; "loop-a" => "loop-b"; r.join("sub") => "alias";
            }
            assert!(
                "link/secret.txt|link/new.txt|secret-link.txt|dangling-out"
                    .split('|')
                    .all(|p| refused(res(p)))
            );
            assert!(
                res("loop-a").is_err()
                    && res("dangling-in") == Ok(r.join("sub/not-yet.tex"))
                    && res("alias/a.tex") == Ok(r.join("sub/a.tex"))
            );
            let alias = r.with_file_name("proj-alias");
            symlink(r, &alias).unwrap();
            eq! {
                ProjectRoot::new(&alias).unwrap().path() => r; root.resolve(&alias.join("main.tex")) => Ok(r.join("main.tex"));
                agent_path(Path::new(r"odd\name.tex")) => r"odd\name.tex"; agent_text(r"read /p/a\b", Path::new(r"/p/a\b")) => r"read /p/a\b";
            }
        }
    }
}
