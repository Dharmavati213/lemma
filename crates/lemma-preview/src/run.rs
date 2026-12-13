//! Running a TeX process: in its own process group (on Windows: a job), with stdin from
//! `/dev/null` and its output discarded (TeX writes a log), killed with the whole group when it
//! outlives its timeout, or when the application ends ([`stop_all`]).

use std::ffi::{OsStr, OsString};
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
#[cfg(windows)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::Duration;

/// Why a run did not finish.
#[derive(Debug)]
pub(crate) enum RunError {
    /// The program could not be started (not installed).
    Spawn(io::Error),
    /// It ran longer than its timeout and was killed.
    Timeout,
    /// [`stop_all`] killed it (or it was asked for afterwards).
    Stopped,
}

/// Set by [`stop_all`]: no TeX runs any more.
static STOPPED: AtomicBool = AtomicBool::new(false);

/// Active child runs, registered once at spawn and removed once before reaping so [`stop_all`]
/// and the timeout watchdog can never signal a recycled PID.
struct ActiveRuns {
    stopped: bool,
    #[cfg(unix)]
    pgids: Vec<u32>,
    #[cfg(windows)]
    jobs: Vec<Arc<lemma_core::process::Job>>,
}

static RUNNING: Mutex<ActiveRuns> = Mutex::new(ActiveRuns {
    stopped: false,
    #[cfg(unix)]
    pgids: Vec::new(),
    #[cfg(windows)]
    jobs: Vec::new(),
});

fn running() -> std::sync::MutexGuard<'static, ActiveRuns> {
    RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Kills every TeX run going on, with its process group, and refuses the runs asked for after
/// (see the crate's `stop_all`).
pub(crate) fn stop_all() {
    STOPPED.store(true, Ordering::SeqCst);
    let mut state = running();
    state.stopped = true;
    #[cfg(unix)]
    for &pid in &state.pgids {
        kill_group(pid);
    }
    #[cfg(windows)]
    for job in &state.jobs {
        job.terminate(1);
    }
}

/// Whether [`stop_all`] ran.
pub(crate) fn stopped() -> bool {
    STOPPED.load(Ordering::SeqCst)
}

/// The separator of kpathsea's path lists: `;` on Windows, where `:` belongs to drive names.
pub(crate) const LIST_SEPARATOR: &str = if cfg!(windows) { ";" } else { ":" };

/// Runs `program args…` in `cwd` with `texinputs` prepended to the TeX search path, waiting at
/// most `timeout`.
pub(crate) fn run(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    texinputs: &OsStr,
    timeout: Duration,
) -> Result<ExitStatus, RunError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .env("TEXINPUTS", texinputs)
        // Unwrapped log lines, as for builds (the log parser expects them).
        .env("max_print_line", "10000")
        .env("error_line", "254")
        .env("half_error_line", "238")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Register once under the lock so `stop_all` either refuses the run or kills it.
    #[cfg(unix)]
    let (mut child, pid) = {
        let mut state = running();
        if state.stopped {
            return Err(RunError::Stopped);
        }
        let child = command.process_group(0).spawn().map_err(RunError::Spawn)?;
        let pid = child.id();
        state.pgids.push(pid);
        (child, pid)
    };
    #[cfg(windows)]
    let (mut child, job) = {
        let mut state = running();
        if state.stopped {
            return Err(RunError::Stopped);
        }
        let (child, job) =
            lemma_core::process::Job::spawn(&mut command).map_err(RunError::Spawn)?;
        let job = Arc::new(job);
        state.jobs.push(Arc::clone(&job));
        (child, job)
    };

    struct WatchState {
        exited: bool,
        timed_out: bool,
    }
    let watch = (
        Mutex::new(WatchState {
            exited: false,
            timed_out: false,
        }),
        Condvar::new(),
    );

    let (wait_res, timed_out) = thread::scope(|scope| {
        let watch_ref = &watch;
        #[cfg(windows)]
        let job_ref = &job;
        let watchdog = thread::Builder::new()
            .name("lemma-preview-timeout".into())
            .spawn_scoped(scope, move || {
                let (lock, cvar) = watch_ref;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (mut st, _) = cvar
                    .wait_timeout_while(guard, timeout, |s| !s.exited)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !st.exited {
                    st.timed_out = true;
                    #[cfg(unix)]
                    {
                        let state = running();
                        if state.pgids.contains(&pid) {
                            kill_group(pid);
                        }
                    }
                    #[cfg(windows)]
                    job_ref.terminate(1);
                }
            });
        if let Err(e) = watchdog {
            #[cfg(unix)]
            {
                let mut state = running();
                if state.pgids.contains(&pid) {
                    kill_group(pid);
                }
                state.pgids.retain(|&p| p != pid);
            }
            #[cfg(windows)]
            {
                job.terminate(1);
                running().jobs.retain(|j| !Arc::ptr_eq(j, &job));
            }
            let _ = child.wait();
            return (Err(e), false);
        }

        #[cfg(unix)]
        let wait_res = {
            // Block until the child exits without reaping, so `pid` cannot be reused while it is
            // still registered in `RUNNING`.
            wait_pid_no_reap(pid);
            running().pgids.retain(|&p| p != pid);
            let (lock, cvar) = &watch;
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.exited = true;
            cvar.notify_all();
            drop(st);
            child.wait()
        };

        #[cfg(windows)]
        let wait_res = {
            let wait_res = child.wait();
            running().jobs.retain(|j| !Arc::ptr_eq(j, &job));
            let (lock, cvar) = &watch;
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.exited = true;
            cvar.notify_all();
            wait_res
        };

        let timed_out = watch
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .timed_out;
        (wait_res, timed_out)
    });

    if stopped() {
        return Err(RunError::Stopped);
    }
    if timed_out {
        return Err(RunError::Timeout);
    }
    wait_res.map_err(RunError::Spawn)
}

/// SIGKILL to the process group `pid` leads (TeX starts no children here, but a package may).
#[cfg(unix)]
fn kill_group(pid: u32) {
    if let Ok(pgid) = libc::pid_t::try_from(pid)
        && pgid > 1
    {
        // SAFETY: killpg only sends a signal; the group is the child's own (process_group(0)).
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
}

/// Blocks until `pid` exits without reaping it, leaving the zombie to reserve its PID/PGID until
/// it is unregistered from [`RUNNING`].
#[cfg(unix)]
fn wait_pid_no_reap(pid: u32) {
    let id = pid as libc::id_t;
    // SAFETY: zeroed siginfo_t is valid for waitid to fill in; WNOWAIT leaves the child unreaped.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        while libc::waitid(
            libc::P_PID,
            id,
            &raw mut info,
            libc::WEXITED | libc::WNOWAIT,
        ) == -1
        {
            if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
        }
    }
}

/// The TeX search path for a run whose own files are in the working directory and whose
/// project lives in `project_dir`: `.`, the project directory (unless its name would confuse
/// kpathsea), then what `TEXINPUTS` already says (or the default path). The entries are separated
/// by [`LIST_SEPARATOR`].
pub(crate) fn texinputs(project_dir: Option<&Path>, inherited: Option<&OsStr>) -> OsString {
    let mut s = OsString::from(".");
    s.push(LIST_SEPARATOR);
    if let Some(dir) = project_dir {
        let text = dir.as_os_str().as_encoded_bytes();
        // On Windows a colon belongs to the drive name, not to the list.
        let unsafe_for_kpathsea = text.iter().any(|b| {
            matches!(b, b';' | b'$' | b'{' | b'}' | b',' | b'!') || (*b == b':' && !cfg!(windows))
        });
        if !unsafe_for_kpathsea && dir.is_absolute() {
            s.push(dir.as_os_str());
            s.push(LIST_SEPARATOR);
        }
    }
    if let Some(inherited) = inherited.filter(|t| !t.is_empty()) {
        s.push(inherited);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[cfg(windows)]
    #[test]
    fn windows_texinputs_are_separated_by_semicolons() {
        assert_eq!(texinputs(None, None), OsString::from(".;"));
        assert_eq!(
            texinputs(
                Some(Path::new(r"C:\Users\u\thesis")),
                Some(OsStr::new("D:/tex//;"))
            ),
            OsString::from(r".;C:\Users\u\thesis;D:/tex//;")
        );
        assert_eq!(
            texinputs(Some(Path::new(r"C:\Users\u\a;b")), None),
            OsString::from(".;"),
            "a semicolon would split the path"
        );
    }

    #[cfg(unix)]
    #[test]
    fn texinputs_keep_the_project_and_the_default() {
        assert_eq!(texinputs(None, None), OsString::from(".:"));
        assert_eq!(
            texinputs(Some(Path::new("/home/u/thesis")), None),
            OsString::from(".:/home/u/thesis:")
        );
        assert_eq!(
            texinputs(
                Some(Path::new("/home/u/thesis")),
                Some(OsStr::new("/opt/tex//:"))
            ),
            OsString::from(".:/home/u/thesis:/opt/tex//:")
        );
        assert_eq!(
            texinputs(Some(Path::new("/home/u/a:b")), None),
            OsString::from(".:"),
            "a colon would split the path"
        );
        assert_eq!(
            texinputs(Some(Path::new("rel")), None),
            OsString::from(".:")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_process_is_killed_at_its_timeout() {
        let dir = crate::test_dir();
        let started = Instant::now();
        let r = run(
            OsStr::new("sh"),
            &["-c".into(), "sleep 5 & sleep 5".into()],
            dir.path(),
            OsStr::new(".:"),
            Duration::from_millis(200),
        );
        assert!(matches!(r, Err(RunError::Timeout)), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_missing_program_is_a_spawn_error() {
        let dir = crate::test_dir();
        let r = run(
            OsStr::new("lemma-no-such-program"),
            &[],
            dir.path(),
            OsStr::new(".:"),
            Duration::from_secs(1),
        );
        assert!(matches!(r, Err(RunError::Spawn(_))), "{r:?}");
    }

    #[cfg(windows)]
    #[test]
    fn a_slow_windows_process_is_killed_at_its_timeout() {
        let dir = crate::test_dir();
        let started = Instant::now();
        let r = run(
            OsStr::new("cmd"),
            &[
                "/c".into(),
                "ping".into(),
                "-n".into(),
                "6".into(),
                "127.0.0.1".into(),
            ],
            dir.path(),
            OsStr::new(".;"),
            Duration::from_millis(200),
        );
        assert!(matches!(r, Err(RunError::Timeout)), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn exit_statuses_come_back() {
        let dir = crate::test_dir();
        let r = run(
            OsStr::new("sh"),
            &["-c".into(), "test \"$TEXINPUTS\" = '.:' && exit 3".into()],
            dir.path(),
            OsStr::new(".:"),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(r.code(), Some(3));
    }
}
