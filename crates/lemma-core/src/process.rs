//! Process launching (no console on Windows, process groups / job objects) and [`run_with_timeout`].
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{ffi::OsStr, path::*, process::*, sync::*, thread, time::*};

const MAX_STDOUT_BYTES: usize = 16 << 20;
const MAX_STDERR_BYTES: usize = 1 << 20;
const CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(25);

pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, windows::NO_WINDOW);
    cmd
}

crate::pub_types! {
    #[derive(Debug)]
    pub struct RunOutput { pub status: Option<ExitStatus>, pub stdout: Vec<u8>, pub stderr: Vec<u8>, pub timed_out: bool, pub cancelled: bool }
}

fn read_capped(pipe: Option<impl Read>, cap: usize) -> Vec<u8> {
    let Some(mut p) = pipe else { return Vec::new() };
    let mut out = Vec::new();
    let _ = p.by_ref().take(cap as u64).read_to_end(&mut out);
    let _ = io::copy(&mut p, &mut io::sink());
    out
}

pub fn run_with_timeout(
    cmd: &mut Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> io::Result<RunOutput> {
    let is_can = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
    if is_can() {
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
        let c = std::os::unix::process::CommandExt::process_group(cmd, 0).spawn()?;
        let id = c.id();
        (c, id)
    };
    #[cfg(windows)]
    let (mut child, job) = windows::Job::spawn(cmd)?;
    let kill = || {
        #[cfg(unix)]
        kill_process_group(pgid);
        #[cfg(windows)]
        job.terminate(1);
    };
    let (in_p, out_p, err_p) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let watch = (Mutex::new((false, false, false)), Condvar::new());
    fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(PoisonError::into_inner)
    }
    thread::scope(|scope| {
        macro_rules! scoped {
            ($n:expr, $b:expr) => {
                thread::Builder::new()
                    .name($n.into())
                    .spawn_scoped(scope, $b)
                    .inspect_err(|_| {
                        kill();
                        let _ = child.wait();
                    })?
            };
        }
        if let (Some(mut p), Some(d)) = (in_p, stdin) {
            scoped!("lemma-run-stdin", move || {
                let _ = p.write_all(d);
            });
        }
        let out_h = scoped!("lemma-run-stdout", move || read_capped(
            out_p,
            MAX_STDOUT_BYTES
        ));
        let err_h = scoped!("lemma-run-stderr", move || read_capped(
            err_p,
            MAX_STDERR_BYTES
        ));
        let (dl, w) = (Instant::now().checked_add(timeout), &watch);
        scoped!("lemma-run-watch", move || {
            let mut st = lk(&w.0);
            while !st.0 {
                if is_can() {
                    (st.2, ()) = (true, kill());
                    break;
                }
                let rem = dl.map(|d| d.saturating_duration_since(Instant::now()));
                if rem == Some(Duration::ZERO) {
                    (st.1, ()) = (true, kill());
                    break;
                }
                let wait = if cancel.is_some() {
                    Some(rem.map_or(CANCEL_CHECK_INTERVAL, |r| r.min(CANCEL_CHECK_INTERVAL)))
                } else {
                    rem
                };
                st = match wait {
                    Some(d) => {
                        w.1.wait_timeout(st, d)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0
                    }
                    None => w.1.wait(st).unwrap_or_else(PoisonError::into_inner),
                };
            }
        });
        let mark = || {
            let mut st = lk(&watch.0);
            st.0 = true;
            watch.1.notify_all();
            (st.1, st.2)
        };
        #[cfg(unix)]
        let (wait_res, (timed_out, cancelled)) = {
            wait_pid_no_reap(pgid);
            let f = mark();
            (child.wait(), f)
        };
        #[cfg(windows)]
        let (wait_res, (timed_out, cancelled)) = (child.wait(), mark());
        let (stdout, stderr) = (
            out_h.join().unwrap_or_default(),
            err_h.join().unwrap_or_default(),
        );
        let status = (!timed_out && !cancelled).then_some(wait_res).transpose()?;
        Ok(RunOutput {
            status,
            stdout,
            stderr,
            timed_out,
            cancelled,
        })
    })
}

#[cfg(unix)]
pub fn kill_process_group(pgid: u32) {
    // SAFETY: killpg targets only the child's own process group (process_group(0)).
    if let Ok(p) = libc::pid_t::try_from(pgid)
        && p > 1
    {
        unsafe { libc::killpg(p, libc::SIGKILL) };
    }
}
#[cfg(unix)]
pub fn wait_pid_no_reap(pid: u32) {
    // SAFETY: zeroed siginfo_t is valid for waitid; WNOWAIT leaves the zombie unreaped.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        while libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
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

pub fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        path.metadata().is_ok_and(|m| {
            m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0
        })
    }
    #[cfg(windows)]
    {
        has_program_extension(path) && path.is_file()
    }
}
pub fn program_file(path: &Path) -> Option<PathBuf> {
    if is_executable(path) {
        return Some(path.to_path_buf());
    }
    #[cfg(windows)]
    if !has_program_extension(path) {
        for ext in program_extensions() {
            let mut n = path.as_os_str().to_owned();
            n.push(".");
            n.push(&ext);
            let c = PathBuf::from(n);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}
pub fn find_in_path(program: &OsStr) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let path = Path::new(program);
    if path.components().count() > 1 {
        return program_file(path);
    }
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|d| program_file(&d.join(path)))
}

#[cfg(windows)]
fn program_extensions() -> Vec<String> {
    std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
        .split(';')
        .map(|e| e.trim().trim_start_matches('.').into())
        .filter(|e: &String| !e.is_empty())
        .collect()
}
#[cfg(windows)]
fn has_program_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        program_extensions()
            .iter()
            .any(|x| x.eq_ignore_ascii_case(e))
    })
}

#[cfg(windows)]
pub use windows::{Job, is_running};
#[cfg(windows)]
mod windows {
    use std::os::windows::{io::AsRawHandle as _, process::CommandExt as _};
    use std::{io, mem::zeroed, process::*, ptr};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE};
    use windows_sys::Win32::System::{Diagnostics::ToolHelp::*, JobObjects::*, Threading::*};

    pub(super) const NO_WINDOW: u32 = CREATE_NO_WINDOW;
    #[derive(Debug)]
    pub struct Job {
        handle: HANDLE,
    }
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn spawn(command: &mut Command) -> io::Result<(Child, Job)> {
            let job = unsafe {
                let handle = CreateJobObjectW(ptr::null(), ptr::null());
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let (job, mut lim): (_, JOBOBJECT_EXTENDED_LIMIT_INFORMATION) =
                    (Job { handle }, zeroed());
                lim.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let sz = size_of_val(&lim) as u32;
                if SetInformationJobObject(
                    job.handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const lim).cast(),
                    sz,
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                job
            };
            command.creation_flags(NO_WINDOW | CREATE_SUSPENDED);
            let mut child = command.spawn()?;
            let res = if unsafe { AssignProcessToJobObject(job.handle, child.as_raw_handle()) } != 0
            {
                resume(child.id())
            } else {
                Err(io::Error::last_os_error())
            };
            if let Err(e) = res {
                let _ = (child.kill(), child.wait());
                return Err(e);
            }
            Ok((child, job))
        }
        pub fn terminate(&self, code: u32) {
            unsafe { TerminateJobObject(self.handle, code) };
        }
        pub fn has_processes(&self) -> bool {
            unsafe {
                let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = zeroed();
                let sz = size_of_val(&info) as u32;
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    sz,
                    ptr::null_mut(),
                ) != 0
                    && info.ActiveProcesses > 0
            }
        }
    }
    impl Drop for Job {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.handle) };
        }
    }
    fn resume(pid: u32) -> io::Result<()> {
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut e: THREADENTRY32 = zeroed();
            e.dwSize = size_of_val(&e) as u32;
            let (mut ok, mut more) = (false, Thread32First(snap, &raw mut e) != 0);
            while more && !ok {
                if e.th32OwnerProcessID == pid {
                    let th = OpenThread(THREAD_SUSPEND_RESUME, 0, e.th32ThreadID);
                    if !th.is_null() {
                        (ok, _) = (ResumeThread(th) != u32::MAX, CloseHandle(th));
                    }
                }
                more = Thread32Next(snap, &raw mut e) != 0;
            }
            CloseHandle(snap);
            if ok {
                Ok(())
            } else {
                Err(io::Error::other(format!("cannot resume {pid}")))
            }
        }
    }
    pub fn is_running(pid: u32) -> bool {
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p.is_null() {
                return io::Error::last_os_error().raw_os_error() == Some(5);
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(p, &raw mut code) != 0;
            CloseHandle(p);
            ok && code == STILL_ACTIVE as u32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn job_ends_process_and_children() {
        let mut cmd = command("cmd");
        cmd.args(["/c", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null());
        let (mut child, job) = Job::spawn(&mut cmd).unwrap();
        assert!(job.has_processes() && is_running(child.id()));
        job.terminate(1);
        let dl = Instant::now() + Duration::from_secs(5);
        while job.has_processes() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!job.has_processes() && !is_running(u32::MAX - 3));
        let _ = child.wait();
    }
    #[test]
    fn missing_binary_and_pre_cancel() {
        let (mut cmd, s2) = (
            command("lemma-no-such-binary-for-test"),
            Duration::from_secs(2),
        );
        assert_eq!(
            run_with_timeout(&mut cmd, None, s2, None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        let c = AtomicBool::new(true);
        let o = run_with_timeout(&mut cmd, None, s2, Some(&c)).unwrap();
        assert!(o.cancelled && !o.timed_out && o.status.is_none());
    }
    #[cfg(unix)]
    #[test]
    fn unix_capture_timeout_and_cancel() {
        let run = |s: &str, inp, ms, c| {
            let mut cmd = command("sh");
            cmd.args(["-c", s]);
            run_with_timeout(&mut cmd, inp, Duration::from_millis(ms), c).unwrap()
        };
        let inp = vec![b'x'; 256 * 1024];
        let o = run("cat; echo err-line >&2; exit 7", Some(&inp), 5000, None);
        assert!(
            !o.timed_out
                && !o.cancelled
                && o.status.and_then(|s| s.code()) == Some(7)
                && o.stdout == inp
                && o.stderr == b"err-line\n"
        );
        let (t0, o) = (Instant::now(), run("sleep 30 & sleep 30", None, 150, None));
        assert!(
            o.timed_out
                && !o.cancelled
                && o.status.is_none()
                && t0.elapsed() < Duration::from_secs(2)
        );
        let (cancel, t0) = (AtomicBool::new(false), Instant::now());
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(80));
                cancel.store(true, Ordering::Release);
            });
            let o = run("sleep 30 & sleep 30", None, 10_000, Some(&cancel));
            assert!(o.cancelled && !o.timed_out && o.status.is_none());
        });
        assert!(t0.elapsed() < Duration::from_secs(2));
    }
}
