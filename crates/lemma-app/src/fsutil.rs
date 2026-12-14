//! Cross-platform file system helpers: private files/dirs, atomic writes, and path utilities.

use std::cell::RefCell;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const RENAME_PATIENCE: Duration = Duration::from_millis(500);
const RENAME_PAUSE: Duration = Duration::from_millis(20);
static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static AT_EXIT: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

pub fn private_file_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o
}

pub fn private_dir_builder() -> DirBuilder {
    let mut b = DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b
}

pub fn private_temp_dir(prefix: &str) -> io::Result<PathBuf> {
    let mut b = tempfile::Builder::new();
    b.prefix(prefix);
    #[cfg(unix)]
    b.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    Ok(b.tempdir()?.keep())
}

pub fn remove_at_exit(dir: &Path) {
    AT_EXIT.with_borrow_mut(|d| d.push(dir.to_path_buf()));
}

pub fn remove_dirs_at_exit() {
    for dir in AT_EXIT.take() {
        if let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != io::ErrorKind::NotFound
        {
            tracing::info!("cannot remove {}: {e}", dir.display());
        }
    }
}

pub fn open_nonblocking(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NONBLOCK);
    o.open(path)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with_permissions(path, bytes, None)
}

pub fn write_atomic_with_permissions(
    path: &Path,
    bytes: &[u8],
    perms: Option<Permissions>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let pid = std::process::id();
    let (tmp, mut file) = loop {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand = parent.join(format!(".lemma-{pid}-{seq}.tmp"));
        match private_file_options()
            .write(true)
            .create_new(true)
            .open(&cand)
        {
            Ok(f) => break (cand, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let written = file.write_all(bytes).and_then(|()| {
        if let Some(p) = perms {
            file.set_permissions(p)?;
        }
        file.sync_data()
    });
    drop(file);
    let res = written.and_then(|()| rename_over(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        private_dir_builder().create(dir)?;
    }
    write_atomic(path, bytes)
}

fn rename_over(tmp: &Path, target: &Path) -> io::Result<()> {
    let started = Instant::now();
    loop {
        match std::fs::rename(tmp, target) {
            Err(e)
                if cfg!(windows)
                    && e.kind() == io::ErrorKind::PermissionDenied
                    && started.elapsed() < RENAME_PATIENCE =>
            {
                std::thread::sleep(RENAME_PAUSE);
            }
            res => return res,
        }
    }
}

pub fn clean_path(path: &Path) -> PathBuf {
    let out = lemma_core::path::normalize_lexical(path);
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub fn display_name(path: &Path) -> String {
    match path.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => path.display().to_string(),
    }
}

pub fn path_hash(path: &Path) -> String {
    format!(
        "{:016x}",
        lemma_core::fnv1a64(&[path.as_os_str().as_encoded_bytes()])
    )
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn tilde_path(path: &Path) -> String {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(glib::home_dir, PathBuf::from);
    match path.strip_prefix(&home) {
        Ok(r) if r.as_os_str().is_empty() => "~".into(),
        Ok(r) => format!("~/{}", r.display()),
        Err(_) => path.display().to_string(),
    }
}

pub fn read_regular_prefix(path: &Path, max_bytes: u64) -> Option<String> {
    lemma_core::read_regular_prefix(path, max_bytes)
}

pub fn read_regular_bounded(path: &Path, max_bytes: u64) -> Option<String> {
    let file = open_nonblocking(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(max_bytes as usize));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= max_bytes).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

pub fn is_executable(path: &Path) -> bool {
    lemma_core::process::is_executable(path)
}

pub fn program_file(path: &Path) -> Option<PathBuf> {
    lemma_core::process::program_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fsutil_helpers() {
        let a = private_temp_dir("lemma-test-").unwrap();
        let b = private_temp_dir("lemma-test-").unwrap();
        let name = a.file_name().and_then(|n| n.to_str()).unwrap();
        assert!(a != b && a.is_dir() && b.is_dir() && name.starts_with("lemma-test-"));
        #[cfg(unix)]
        let mode = |p: &Path| {
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(p).unwrap().permissions())
                & 0o777
        };
        #[cfg(unix)]
        assert_eq!(mode(&a), 0o700);
        let _ = (std::fs::remove_dir(&a), std::fs::remove_dir(&b));

        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, "").unwrap();
        #[cfg(unix)]
        {
            let tool = dir.path().join("tool");
            std::fs::write(&tool, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            assert_eq!(
                (program_file(&tool), program_file(&plain)),
                (Some(tool), None)
            );
        }
        #[cfg(windows)]
        {
            let tool = dir.path().join("tool.cmd");
            std::fs::write(&tool, "@echo off\r\n").unwrap();
            let base = dir.path().join("tool");
            assert_eq!(
                (
                    program_file(&base),
                    program_file(&tool),
                    program_file(&plain)
                ),
                (Some(tool.clone()), Some(tool.clone()), None)
            );
            std::fs::write(&base, "#!/bin/sh\n").unwrap();
            assert_eq!(program_file(&base), Some(tool));
        }
        assert_eq!(program_file(&dir.path().join("missing")), None);

        let target = dir.path().join("out.txt");
        write_atomic(&target, b"hello").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"hello");
        write_atomic(&target, b"world!").unwrap();
        assert_eq!(read_regular_bounded(&target, 6).as_deref(), Some("world!"));
        assert_eq!(
            (
                read_regular_bounded(&target, 5),
                read_regular_bounded(dir.path(), 1024)
            ),
            (None, None)
        );
        assert_eq!(
            (
                read_regular_prefix(&target, 3).as_deref(),
                read_regular_prefix(dir.path(), 16)
            ),
            (Some("wor"), None)
        );
        for (i, o) in [
            ("/p/ch/../refs", "/p/refs"),
            ("/p/./a/b.tex", "/p/a/b.tex"),
            ("/..", "/"),
            ("../a/b/../c", "../a/c"),
            ("a/..", "."),
        ] {
            assert_eq!(clean_path(Path::new(i)), PathBuf::from(o));
        }
        if let Some(h) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let h = PathBuf::from(h);
            assert_eq!(
                (tilde_path(&h), tilde_path(&h.join("docs/a.tex"))),
                ("~".into(), "~/docs/a.tex".into())
            );
        }
        assert_eq!(
            (
                display_name(Path::new("/p/main.tex")),
                display_name(Path::new("/"))
            ),
            ("main.tex".into(), "/".into())
        );
        let nested = dir.path().join("priv/data.json");
        write_atomic_private(&nested, b"secret").unwrap();
        assert_eq!(std::fs::read(&nested).unwrap(), b"secret");
        #[cfg(unix)]
        {
            assert_eq!(mode(nested.parent().unwrap()), 0o700);
            let p = std::os::unix::fs::PermissionsExt::from_mode(0o640);
            write_atomic_with_permissions(&target, b"perm", Some(p)).unwrap();
            assert_eq!(mode(&target), 0o640);
        }
        let h = path_hash(Path::new("/p/main.tex"));
        assert!(
            h.len() == 16
                && h.bytes().all(|b| b.is_ascii_hexdigit())
                && h != path_hash(Path::new("/p/other.tex"))
        );
        assert!(unix_now() > 0 && *lock(&std::sync::Mutex::new(42)) == 42);
    }
}
