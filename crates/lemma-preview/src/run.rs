//! Process-group TeX execution with poll-based timeout and process-wide [`stop_all`].

use crate::lock;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{ffi::*, io, path::Path, process::*, sync::Mutex, thread, time::*};

#[derive(Debug)]
pub(crate) enum RunError {
    Spawn(io::Error),
    Timeout,
    Stopped,
}

#[cfg(unix)]
type Handle = u32;
#[cfg(windows)]
type Handle = Arc<lemma_core::process::Job>;

static STOPPED: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
static RUNNING: Mutex<Vec<(u64, Handle)>> = Mutex::new(Vec::new());

fn kill_h(h: &Handle) {
    #[cfg(unix)]
    lemma_core::process::kill_process_group(*h);
    #[cfg(windows)]
    h.terminate(1);
}
pub(crate) fn stop_all() {
    STOPPED.store(true, Ordering::SeqCst);
    lock(&RUNNING).iter().for_each(|(_, h)| kill_h(h));
}
pub(crate) fn stopped() -> bool {
    STOPPED.load(Ordering::SeqCst)
}

pub(crate) fn run(
    p: &OsStr,
    a: &[OsString],
    cwd: &Path,
    ti: &OsStr,
    to: Duration,
) -> Result<ExitStatus, RunError> {
    let mut cmd = lemma_core::process::command(p);
    cmd.args(a)
        .current_dir(cwd)
        .env("TEXINPUTS", ti)
        .envs(lemma_build::LOG_ENV);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let (mut child, id) = {
        let mut g = lock(&RUNNING);
        if stopped() {
            return Err(RunError::Stopped);
        }
        #[cfg(unix)]
        let (h, c) = {
            let c = cmd.process_group(0).spawn().map_err(RunError::Spawn)?;
            (c.id(), c)
        };
        #[cfg(windows)]
        let (h, c) = lemma_core::process::Job::spawn(&mut cmd)
            .map(|(c, j)| (Arc::new(j), c))
            .map_err(RunError::Spawn)?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        g.push((id, h));
        (c, id)
    };
    let (deadline, mut ms) = (Instant::now() + to, 1u64);
    let err = |e| if stopped() { RunError::Stopped } else { e };
    loop {
        let polled = {
            let mut g = lock(&RUNNING);
            let r = child.try_wait();
            if !matches!(r, Ok(None)) {
                g.retain(|x| x.0 != id);
            }
            r
        };
        match polled {
            Ok(Some(st)) => return (!stopped()).then_some(st).ok_or(RunError::Stopped),
            Err(e) => return Err(err(RunError::Spawn(e))),
            Ok(None) => {}
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            let mut g = lock(&RUNNING);
            if let Some(i) = g.iter().position(|x| x.0 == id) {
                kill_h(&g.swap_remove(i).1);
            }
            drop(g);
            let _ = child.wait();
            return Err(err(RunError::Timeout));
        };
        thread::sleep(Duration::from_millis(ms).min(rem));
        ms = [2, 5, 10][usize::from(ms > 1) + usize::from(ms > 2)];
    }
}

pub(crate) fn texinputs(project_dir: Option<&Path>, inherited: Option<&OsStr>) -> OsString {
    let (sep, pfx) = if cfg!(windows) {
        (";", ".;")
    } else {
        (":", ".:")
    };
    let mut s = OsString::from(pfx);
    if let Some(dir) = project_dir.filter(|d| d.is_absolute()) {
        let bad = |&b: &u8| b";${},!".contains(&b) || (b == b':' && !cfg!(windows));
        if !dir.as_os_str().as_encoded_bytes().iter().any(bad) {
            s.push(dir);
            s.push(sep);
        }
    }
    if let Some(inh) = inherited.filter(|t| !t.is_empty()) {
        s.push(inh);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn texinputs_and_process_control() {
        #[cfg(unix)]
        let cases = [
            (None, None, ".:"),
            (Some("/u/t"), None, ".:/u/t:"),
            (Some("/u/t"), Some("/o//:"), ".:/u/t:/o//:"),
            (Some("/u/a:b"), None, ".:"),
            (Some("rel"), None, ".:"),
        ];
        #[cfg(windows)]
        let cases = [
            (None, None, ".;"),
            (Some(r"C:\u\t"), Some("D:/t//;"), r".;C:\u\t;D:/t//;"),
            (Some(r"C:\u\a;b"), None, ".;"),
        ];
        for (d, i, w) in cases {
            assert_eq!(texinputs(d.map(Path::new), i.map(OsStr::new)), w);
        }
        let dir = crate::test_dir();
        let (p, ti, s1) = (dir.path(), OsStr::new(".:"), Duration::from_secs(1));
        assert!(matches!(
            run(OsStr::new("lemma-no-such"), &[], p, ti, s1),
            Err(RunError::Spawn(_))
        ));
        #[cfg(unix)]
        {
            let (t, a) = (
                Instant::now(),
                ["-c", "sleep 5 & sleep 5"].map(OsString::from),
            );
            let r = run(OsStr::new("sh"), &a, p, ti, Duration::from_millis(200));
            assert!(matches!(r, Err(RunError::Timeout)) && t.elapsed() < Duration::from_secs(2));
            let a = ["-c", "test \"$TEXINPUTS\" = '.:' && exit 3"].map(OsString::from);
            assert_eq!(
                run(OsStr::new("sh"), &a, p, ti, Duration::from_secs(5))
                    .unwrap()
                    .code(),
                Some(3)
            );
        }
        #[cfg(windows)]
        {
            let (t, a) = (
                Instant::now(),
                ["/c", "ping", "-n", "6", "127.0.0.1"].map(OsString::from),
            );
            let r = run(
                OsStr::new("cmd"),
                &a,
                p,
                OsStr::new(".;"),
                Duration::from_millis(200),
            );
            assert!(matches!(r, Err(RunError::Timeout)) && t.elapsed() < Duration::from_secs(2));
        }
    }
}
