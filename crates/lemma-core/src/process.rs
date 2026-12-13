//! Starting programs: without a console window on Windows, as a [`Job`] / Unix process group,
//! and [`run_with_timeout`] for bounded, pipe-deadlock-free execution with optional cancellation.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Cap on captured stdout bytes (excess is still drained so the child never blocks on a full pipe).
const MAX_STDOUT_BYTES: usize = 16 << 20;
/// Cap on captured stderr bytes (excess is still drained so the child never blocks on a full pipe).
const MAX_STDERR_BYTES: usize = 1 << 20;
/// Interval for checking an external `cancel: Option<&AtomicBool>` while parked on the watchdog
/// condvar. Unused (zero polling) when `cancel` is `None`.
const CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(25);

/// `Command::new(program)`. On Windows the program gets no console window: Lemma is a GUI
/// program, and every console program it starts (latexmk, git, node, …) would otherwise open a
/// window of its own. Elsewhere this is `Command::new`.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(windows::NO_WINDOW);
    }
    command
}

/// Output and termination state returned by [`run_with_timeout`].
#[derive(Debug)]
pub struct RunOutput {
    /// Exit status of the child process, or `None` when timed out or cancelled.
    pub status: Option<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Runs `cmd` in its own process group (Unix `setpgid(0, 0)`) or job object (Windows
/// `KILL_ON_JOB_CLOSE`), optionally feeding `stdin` and capturing `stdout`/`stderr` concurrently
/// inside [`std::thread::scope`] so pipes never deadlock and all I/O threads are joined before
/// returning.
///
/// On timeout or when `cancel` becomes `true`, kills the entire process group / job and reaps
/// the child process.
pub fn run_with_timeout(
    cmd: &mut Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> io::Result<RunOutput> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Ok(RunOutput {
            status: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            timed_out: false,
            cancelled: true,
        });
    }

    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    #[cfg(unix)]
    let (mut child, pgid) = {
        use std::os::unix::process::CommandExt as _;
        let child = cmd.process_group(0).spawn()?;
        let pgid = child.id();
        (child, pgid)
    };
    #[cfg(windows)]
    let (mut child, job) = windows::Job::spawn(cmd)?;

    let kill_target = || {
        #[cfg(unix)]
        kill_process_group(pgid);
        #[cfg(windows)]
        job.terminate(1);
    };

    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    struct WatchState {
        exited: bool,
        timed_out: bool,
        cancelled: bool,
    }

    let watch = (
        Mutex::new(WatchState {
            exited: false,
            timed_out: false,
            cancelled: false,
        }),
        Condvar::new(),
    );

    thread::scope(|scope| {
        if let (Some(mut pipe), Some(input)) = (stdin_pipe, stdin)
            && let Err(e) = thread::Builder::new()
                .name("lemma-run-stdin".into())
                .spawn_scoped(scope, move || {
                    // Child exiting early closes the pipe; that is not an error here.
                    let _ = pipe.write_all(input);
                })
        {
            kill_target();
            let _ = child.wait();
            return Err(e);
        }

        let stdout_handle = match thread::Builder::new()
            .name("lemma-run-stdout".into())
            .spawn_scoped(scope, move || {
                stdout_pipe.map_or_else(Vec::new, |p| read_capped_and_drain(p, MAX_STDOUT_BYTES))
            }) {
            Ok(h) => h,
            Err(e) => {
                kill_target();
                let _ = child.wait();
                return Err(e);
            }
        };

        let stderr_handle = match thread::Builder::new()
            .name("lemma-run-stderr".into())
            .spawn_scoped(scope, move || {
                stderr_pipe.map_or_else(Vec::new, |p| read_capped_and_drain(p, MAX_STDERR_BYTES))
            }) {
            Ok(h) => h,
            Err(e) => {
                kill_target();
                let _ = child.wait();
                return Err(e);
            }
        };

        let deadline = Instant::now().checked_add(timeout);
        let watch_ref = &watch;
        let kill_ref = &kill_target;
        if let Err(e) = thread::Builder::new()
            .name("lemma-run-watch".into())
            .spawn_scoped(scope, move || {
                let (lock, cvar) = watch_ref;
                let mut state = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !state.exited {
                    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                        state.cancelled = true;
                        kill_ref();
                        break;
                    }
                    let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                    if remaining == Some(Duration::ZERO) {
                        state.timed_out = true;
                        kill_ref();
                        break;
                    }
                    let wait_for = match (cancel.is_some(), remaining) {
                        (true, Some(rem)) => Some(rem.min(CANCEL_CHECK_INTERVAL)),
                        (true, None) => Some(CANCEL_CHECK_INTERVAL),
                        (false, rem) => rem,
                    };
                    state = match wait_for {
                        Some(dur) => {
                            cvar.wait_timeout(state, dur)
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .0
                        }
                        None => cvar
                            .wait(state)
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    };
                }
            })
        {
            kill_target();
            let _ = child.wait();
            return Err(e);
        }

        #[cfg(unix)]
        let (wait_res, timed_out, cancelled) = {
            // Wait without reaping so the zombie reserves `pgid` until the watchdog sees `exited`.
            wait_pid_no_reap(pgid);
            let (timed_out, cancelled) = {
                let (lock, cvar) = &watch;
                let mut state = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.exited = true;
                cvar.notify_all();
                (state.timed_out, state.cancelled)
            };
            let wait_res = child.wait();
            (wait_res, timed_out, cancelled)
        };

        #[cfg(windows)]
        let (wait_res, timed_out, cancelled) = {
            let wait_res = child.wait();
            let (timed_out, cancelled) = {
                let (lock, cvar) = &watch;
                let mut state = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.exited = true;
                cvar.notify_all();
                (state.timed_out, state.cancelled)
            };
            (wait_res, timed_out, cancelled)
        };

        let stdout = stdout_handle.join().unwrap_or_default();
        let stderr = stderr_handle.join().unwrap_or_default();
        let status = if timed_out || cancelled {
            None
        } else {
            Some(wait_res?)
        };
        Ok(RunOutput {
            status,
            stdout,
            stderr,
            timed_out,
            cancelled,
        })
    })
}

fn read_capped_and_drain(mut pipe: impl Read, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = pipe.by_ref().take(cap as u64).read_to_end(&mut out);
    let _ = io::copy(&mut pipe, &mut io::sink());
    out
}

/// Sends `SIGKILL` to the process group `pgid` leads.
#[cfg(unix)]
pub fn kill_process_group(pgid: u32) {
    if let Ok(pgid) = libc::pid_t::try_from(pgid)
        && pgid > 1
    {
        // SAFETY: killpg only sends a signal to the child's own process group (process_group(0)).
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
}

/// Blocks until `pid` exits without reaping it, leaving the zombie to reserve its PID/PGID until
/// it is unregistered from a watchdog or process registry.
#[cfg(unix)]
pub fn wait_pid_no_reap(pid: u32) {
    let id = pid as libc::id_t;
    // SAFETY: a zeroed siginfo_t is valid for waitid to populate; WNOWAIT leaves the child
    // unreaped so its PID/PGID cannot be recycled before the watchdog observes `exited = true`.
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

/// Whether `path` is a file the user may run: one with an execute bit on Unix; on Windows one
/// whose extension is in `PATHEXT`.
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

/// Finds an executable named `program` directly (when it contains a path separator) or in `PATH`.
pub fn find_in_path(program: &OsStr) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let path = Path::new(program);
    if path.components().count() > 1 {
        return program_file(path);
    }
    let dirs = std::env::var_os("PATH")?;
    std::env::split_paths(&dirs).find_map(|dir| program_file(&dir.join(path)))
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

#[cfg(windows)]
pub use windows::{Job, is_running};

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::io::AsRawHandle as _;
    use std::os::windows::process::CommandExt as _;
    use std::process::{Child, Command};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, GetExitCodeProcess, OpenProcess, OpenThread,
        PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread, THREAD_SUSPEND_RESUME,
    };

    /// The creation flags of every program Lemma starts (see [`super::command`]).
    pub(super) const NO_WINDOW: u32 = CREATE_NO_WINDOW;

    /// A process and everything it starts: a job object that ends all of them when it is
    /// terminated or closed (also when Lemma itself ends, however it ends).
    #[derive(Debug)]
    pub struct Job {
        handle: HANDLE,
    }

    // SAFETY: a job object handle may be used from any thread.
    unsafe impl Send for Job {}
    // SAFETY: as above; every call on it is a plain system call.
    unsafe impl Sync for Job {}

    impl Job {
        /// Starts `command` in a new job. The process starts suspended and only runs once it is
        /// in the job, so nothing it starts can escape it. Replaces the command's creation flags
        /// with "no console window" (as [`super::command`] sets them).
        pub fn spawn(command: &mut Command) -> io::Result<(Child, Job)> {
            let job = Job::new()?;
            command.creation_flags(NO_WINDOW | CREATE_SUSPENDED);
            let mut child = command.spawn()?;
            // SAFETY: both handles are valid: the job's is ours, the child's is open while
            // `child` lives.
            let assigned =
                unsafe { AssignProcessToJobObject(job.handle, child.as_raw_handle()) } != 0;
            let started = if assigned {
                resume(child.id())
            } else {
                Err(io::Error::last_os_error())
            };
            if let Err(e) = started {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
            Ok((child, job))
        }

        fn new() -> io::Result<Job> {
            // SAFETY: no security attributes and no name: a private, unnamed job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Job { handle };
            // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION means "no limits".
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `limits` is the structure the information class names, with its size.
            let set = unsafe {
                SetInformationJobObject(
                    job.handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        /// Ends every process in the job at once, with exit code `code`.
        pub fn terminate(&self, code: u32) {
            // SAFETY: plain system call on our own handle.
            unsafe {
                TerminateJobObject(self.handle, code);
            }
        }

        /// Whether a process in the job is still running.
        pub fn has_processes(&self) -> bool {
            // SAFETY: an all-zero structure is a valid value for the call to fill in.
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is the structure the information class names, with its size.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            ok != 0 && info.ActiveProcesses > 0
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is ours and closed only here. Closing the last handle ends the
            // processes still in the job.
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }

    /// Resumes the thread of the suspended new process `pid` (it has exactly one).
    fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: a thread snapshot of the whole system; the process id is ignored for threads.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: an all-zero THREADENTRY32 with its size set is what Thread32First expects.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut resumed = false;
        // SAFETY: `entry` is a valid THREADENTRY32 for the snapshot to fill in.
        let mut more = unsafe { Thread32First(snapshot, &raw mut entry) } != 0;
        while more && !resumed {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: plain system calls; the thread handle is closed right away.
                unsafe {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        resumed = ResumeThread(thread) != u32::MAX;
                        CloseHandle(thread);
                    }
                }
            }
            // SAFETY: as for Thread32First.
            more = unsafe { Thread32Next(snapshot, &raw mut entry) } != 0;
        }
        // SAFETY: the snapshot handle is ours.
        unsafe {
            CloseHandle(snapshot);
        }
        if resumed {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "cannot resume the new process {pid}"
            )))
        }
    }

    /// Whether the process `pid` exists and has not exited.
    pub fn is_running(pid: u32) -> bool {
        // SAFETY: plain system calls; the handle is closed right away.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                // Access denied means it exists (another user's process).
                return io::Error::last_os_error().raw_os_error() == Some(5);
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(process, &raw mut code) != 0;
            CloseHandle(process);
            ok && code == STILL_ACTIVE as u32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_job_ends_the_process_and_its_children() {
        // cmd waits for its child, ping; terminating the job ends both.
        let mut cmd = command("cmd");
        cmd.args(["/c", "ping", "-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null());
        let (mut child, job) = Job::spawn(&mut cmd).expect("spawn");
        assert!(job.has_processes());
        assert!(is_running(child.id()));
        job.terminate(1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while job.has_processes() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!job.has_processes(), "every process in the job ended");
        let _ = child.wait();
        assert!(!is_running(u32::MAX - 3));
    }

    #[test]
    fn run_with_timeout_reports_missing_binary() {
        let mut cmd = command("lemma-no-such-binary-for-test");
        let err = run_with_timeout(&mut cmd, None, Duration::from_secs(2), None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn run_with_timeout_pre_cancelled_does_not_spawn() {
        let cancel = AtomicBool::new(true);
        let mut cmd = command("lemma-no-such-binary-for-test");
        let out = run_with_timeout(&mut cmd, None, Duration::from_secs(2), Some(&cancel)).unwrap();
        assert!(out.cancelled);
        assert!(!out.timed_out);
        assert!(out.status.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_captures_stdin_stdout_stderr_and_exit_code() {
        let mut cmd = command("sh");
        cmd.args(["-c", "cat; echo err-line >&2; exit 7"]);
        let input = vec![b'x'; 256 * 1024]; // larger than a 64 KiB OS pipe buffer
        let out = run_with_timeout(&mut cmd, Some(&input), Duration::from_secs(5), None).unwrap();
        assert!(!out.timed_out);
        assert!(!out.cancelled);
        assert_eq!(out.status.and_then(|s| s.code()), Some(7));
        assert_eq!(out.stdout, input);
        assert_eq!(out.stderr, b"err-line\n");
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_kills_process_group_on_timeout() {
        let mut cmd = command("sh");
        cmd.args(["-c", "sleep 30 & sleep 30"]);
        let started = Instant::now();
        let out = run_with_timeout(&mut cmd, None, Duration::from_millis(150), None).unwrap();
        assert!(out.timed_out);
        assert!(!out.cancelled);
        assert!(out.status.is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_stops_promptly_on_cancel() {
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(80));
                cancel.store(true, Ordering::Release);
            });
            let mut cmd = command("sh");
            cmd.args(["-c", "sleep 30 & sleep 30"]);
            let out =
                run_with_timeout(&mut cmd, None, Duration::from_secs(10), Some(&cancel)).unwrap();
            assert!(out.cancelled);
            assert!(!out.timed_out);
            assert!(out.status.is_none());
        });
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
