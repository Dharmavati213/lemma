//! File system helpers whose details differ between Unix and Windows: private files and
//! directories, opening a file that may be a FIFO, and executable files; and temporary
//! directories that go when the app ends.
//!
//! Windows has no permission bits. Lemma's files there live in the user's profile (`%APPDATA%`,
//! `%LOCALAPPDATA%`), whose access control list already keeps other users out, so "private"
//! adds nothing; there are no FIFOs in the file system, and a file is a program by its extension
//! (`.exe`, `.cmd` and the rest of `PATHEXT`).

use std::cell::RefCell;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// `OpenOptions` whose newly created file only the user can read and write (mode 0600).
pub fn private_file_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
}

/// A recursive `DirBuilder` whose new directories only the user can enter (mode 0700).
pub fn private_dir_builder() -> DirBuilder {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder
}

/// A new directory in the system's temporary directory, with a random name that starts with
/// `prefix`, created anew (never one that existed) and only the user can enter (mode 0700): no
/// other user of the machine can have made it first, planted files or links in it, or read
/// it. It stays until the caller removes it. A fixed name (`/tmp/lemma-demo-<pid>`) could be
/// made in advance by someone else, with a link that a write then follows.
pub fn private_temp_dir(prefix: &str) -> io::Result<PathBuf> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir()?.keep())
}

thread_local! {
    /// The directories of [`remove_at_exit`].
    static AT_EXIT: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// Removes the temporary directory `dir`, with what it holds, when the app ends
/// ([`remove_dirs_at_exit`]), if nothing removed it before. A directory that is to go with its
/// window needs this too: a run that quits by itself (`--quit-after-ms`) ends without destroying
/// its window.
pub fn remove_at_exit(dir: &Path) {
    AT_EXIT.with_borrow_mut(|dirs| dirs.push(dir.to_path_buf()));
}

/// Removes the directories of [`remove_at_exit`]; the app calls it once its main loop has ended.
pub fn remove_dirs_at_exit() {
    for dir in AT_EXIT.take() {
        match std::fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                tracing::info!("cannot remove {}: {e}", dir.display());
            }
            _ => {}
        }
    }
}

/// Opens `path` for reading. On Unix with `O_NONBLOCK`: opening a FIFO would otherwise wait for a
/// writer (it does not change reads from a regular file).
pub fn open_nonblocking(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

/// How long [`write_atomic`] retries a rename on Windows while another program holds the target
/// open, and the pause between retries.
const RENAME_PATIENCE: Duration = Duration::from_millis(500);
const RENAME_PAUSE: Duration = Duration::from_millis(20);
static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically writes `bytes` to `path` via a unique private temporary file in `path`'s parent
/// directory, syncing data and renaming over `path`. On error the temporary file is removed.
/// On Windows, retries `PermissionDenied` renames briefly in case another program holds the file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with_permissions(path, bytes, None)
}

/// Like [`write_atomic`], applying `perms` to the temporary file before renaming over `path`
/// when given.
pub fn write_atomic_with_permissions(
    path: &Path,
    bytes: &[u8],
    perms: Option<std::fs::Permissions>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let (tmp, mut file) = loop {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".lemma-{pid}-{seq}.tmp"));
        match private_file_options()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let written = file.write_all(bytes).and_then(|()| {
        if let Some(perms) = perms {
            file.set_permissions(perms)?;
        }
        file.sync_data()
    });
    drop(file);
    let result = written.and_then(|()| rename_over(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Creates `path`'s parent directory as private (mode 0700 on Unix) if needed, then atomically
/// writes `bytes` to `path` (mode 0600 on Unix).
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
            result => return result,
        }
    }
}

/// Lexically folds `.` and `..` components in `path` without touching the file system.
pub fn clean_path(path: &Path) -> PathBuf {
    let out = lemma_core::path::normalize_lexical(path);
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// The file name of `path`, or its full display path when it has none.
pub fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// A stable 16-character lowercase hex hash (`fnv1a64`) of `path`'s raw encoded bytes.
pub fn path_hash(path: &Path) -> String {
    format!(
        "{:016x}",
        lemma_core::fnv1a64(&[path.as_os_str().as_encoded_bytes()])
    )
}

/// Current Unix timestamp in whole seconds (0 if the system clock precedes the epoch).
pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Locks `m`, recovering the inner value if a thread panicked while holding it.
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Abbreviates the user's home directory prefix in `path` to `~`.
pub fn tilde_path(path: &Path) -> String {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(glib::home_dir);
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Reads up to `max_bytes` from the start of the regular file at `path` as lossy UTF-8.
/// Opens non-blocking so named pipes never stall the caller.
pub fn read_regular_prefix(path: &Path, max_bytes: u64) -> Option<String> {
    let file = open_nonblocking(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Reads the regular file at `path` as lossy UTF-8 when its size is at most `max_bytes`.
/// Opens non-blocking so named pipes never stall the caller.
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
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether `path` is a file the user may run: one with an execute bit on Unix; on Windows one
/// whose extension is in `PATHEXT` (npm puts a `sh` script without one next to each `.cmd`).
pub fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(windows)]
    {
        has_program_extension(path) && path.is_file()
    }
}

/// Whether the extension of `path` is one of `PATHEXT`'s.
#[cfg(windows)]
fn has_program_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        program_extensions()
            .iter()
            .any(|x| x.eq_ignore_ascii_case(e))
    })
}

/// The program `path` names, if there is one: `path` itself when it is executable, or on Windows
/// (where `node` means `node.exe` and `npm` means `npm.cmd`) `path` with the first extension of
/// `PATHEXT` that names a file, when `path` has none of them.
pub fn program_file(path: &Path) -> Option<PathBuf> {
    if is_executable(path) {
        return Some(path.to_path_buf());
    }
    #[cfg(windows)]
    {
        if !has_program_extension(path) {
            for extension in program_extensions() {
                let mut name = path.as_os_str().to_owned();
                name.push(".");
                name.push(&extension);
                let candidate = PathBuf::from(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// The extensions of programs, from `PATHEXT` (`.COM;.EXE;.BAT;.CMD` when it is unset), without
/// their dots.
#[cfg(windows)]
fn program_extensions() -> Vec<String> {
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    pathext
        .split(';')
        .map(|e| e.trim().trim_start_matches('.').to_owned())
        .filter(|e| !e.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_temp_dirs_are_new_and_private() {
        let a = private_temp_dir("lemma-test-").unwrap();
        let b = private_temp_dir("lemma-test-").unwrap();
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
        assert!(
            a.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("lemma-test-"))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        std::fs::remove_dir(a).unwrap();
        std::fs::remove_dir(b).unwrap();
    }

    #[test]
    fn programs_are_found_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let tool = dir.path().join("tool");
            std::fs::write(&tool, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(program_file(&tool), Some(tool));
            assert_eq!(program_file(&plain), None);
        }
        #[cfg(windows)]
        {
            let tool = dir.path().join("tool.cmd");
            std::fs::write(&tool, "@echo off\r\n").unwrap();
            assert_eq!(program_file(&dir.path().join("tool")), Some(tool.clone()));
            assert_eq!(program_file(&tool), Some(tool));
            assert_eq!(program_file(&plain), None);
            // npm's shell script for Git Bash, next to `tool.cmd`, is not a program here.
            std::fs::write(dir.path().join("tool"), "#!/bin/sh\n").unwrap();
            assert_eq!(
                program_file(&dir.path().join("tool")),
                Some(dir.path().join("tool.cmd"))
            );
        }
        assert_eq!(program_file(&dir.path().join("missing")), None);
    }

    #[test]
    fn write_atomic_clean_path_tilde_and_read_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out.txt");
        write_atomic(&target, b"hello").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"hello");
        write_atomic(&target, b"world!").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"world!");
        assert_eq!(read_regular_bounded(&target, 6).as_deref(), Some("world!"));
        assert_eq!(read_regular_bounded(&target, 5), None);
        assert_eq!(read_regular_bounded(dir.path(), 1024), None);

        assert_eq!(
            clean_path(Path::new("/p/ch/../refs")),
            PathBuf::from("/p/refs")
        );
        assert_eq!(
            clean_path(Path::new("/p/./a/b.tex")),
            PathBuf::from("/p/a/b.tex")
        );
        assert_eq!(clean_path(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(
            clean_path(Path::new("../a/b/../c")),
            PathBuf::from("../a/c")
        );
        assert_eq!(clean_path(Path::new("a/..")), PathBuf::from("."));

        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            let home = PathBuf::from(home);
            assert_eq!(tilde_path(&home), "~");
            assert_eq!(tilde_path(&home.join("docs/a.tex")), "~/docs/a.tex");
        }

        assert_eq!(display_name(Path::new("/p/main.tex")), "main.tex");
        assert_eq!(display_name(Path::new("/")), "/");
        assert_eq!(read_regular_prefix(&target, 3).as_deref(), Some("wor"));
        assert_eq!(read_regular_prefix(dir.path(), 16), None);
        let nested = dir.path().join("priv").join("data.json");
        write_atomic_private(&nested, b"secret").unwrap();
        assert_eq!(std::fs::read(&nested).unwrap(), b"secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(nested.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            let perms = std::fs::Permissions::from_mode(0o640);
            write_atomic_with_permissions(&target, b"perm", Some(perms)).unwrap();
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        let h = path_hash(Path::new("/p/main.tex"));
        assert_eq!(h.len(), 16);
        assert!(h.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(h, path_hash(Path::new("/p/other.tex")));
        assert!(unix_now() > 0);
        let m = std::sync::Mutex::new(42);
        assert_eq!(*lock(&m), 42);
    }
}
