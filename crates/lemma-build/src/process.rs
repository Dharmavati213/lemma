//! Running rsT (`rstex --until-stable`) and `latexmk`: spawning, external tool handback
//! (`bibtex`, `biber`, `makeindex`), cancellation, the timeout, collecting results, and clean-up.

use crate::paths::{normalize, resolve};
use crate::preamble::Format;
use crate::rstex::{self, AuxTool};
use crate::runaway::runaway_text;
use crate::{
    BuildRequest, LogReport, clean_command_line, command_line, locate_runaways, parse_blg,
    parse_log,
};
use lemma_core::{DiagSource, Diagnostic, Severity};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static STDERR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Time between SIGTERM and SIGKILL.
#[cfg(unix)]
const KILL_GRACE: Duration = Duration::from_millis(500);
/// How long [`Build::wait`] waits for a cancelled process group to disappear.
const GROUP_EXIT_LIMIT: Duration = Duration::from_millis(1500);
/// Larger logs (a runaway `\loop` printing forever) are parsed only up to this size.
pub(crate) const MAX_LOG_BYTES: u64 = 16 << 20;
/// Sources larger than this are not searched for runaway arguments.
const MAX_SOURCE_BYTES: u64 = 4 << 20;
/// How much of latexmk's own output is read when it fails without a TeX error (a program it
/// could not run is named some lines before its end), and how many of its last lines are shown.
const LATEXMK_OUTPUT_BYTES: u64 = 64 << 10;
const LATEXMK_TAIL_LINES: usize = 5;

#[derive(Debug, Default)]
struct GroupState {
    /// Set once [`Build::wait`] (or `Drop`'s reaper) has reaped latexmk and waited for the group;
    /// later cancels do nothing and any pending SIGKILL escalation exits immediately.
    finished: bool,
    /// Set once [`Group::escalate`] has sent `SIGKILL` (Unix), waking [`Group::wait_until_gone`].
    escalated: bool,
}

/// The process group of one build: latexmk and every TeX, biber or bibtex it starts. On Windows
/// it is a job object instead ([`lemma_core::process::Job`]).
#[derive(Debug)]
struct Group {
    /// latexmk's pid, which is also the group id.
    pgid: i32,
    #[cfg(windows)]
    job: lemma_core::process::Job,
    cancelled: AtomicBool,
    timed_out: AtomicBool,
    /// Synchronises build exit with SIGKILL escalation and group teardown.
    state: (Mutex<GroupState>, Condvar),
}

impl Group {
    #[cfg(unix)]
    fn new(pgid: libc::pid_t) -> Self {
        Group {
            pgid,
            cancelled: AtomicBool::new(false),
            timed_out: AtomicBool::new(false),
            state: (Mutex::new(GroupState::default()), Condvar::new()),
        }
    }

    #[cfg(windows)]
    fn new(pid: u32, job: lemma_core::process::Job) -> Self {
        Group {
            pgid: i32::try_from(pid).unwrap_or(i32::MAX),
            job,
            cancelled: AtomicBool::new(false),
            timed_out: AtomicBool::new(false),
            state: (Mutex::new(GroupState::default()), Condvar::new()),
        }
    }

    fn is_finished(&self) -> bool {
        self.state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finished
    }

    fn mark_finished(&self) {
        let mut state = self
            .state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.finished = true;
        self.state.1.notify_all();
    }

    /// SIGTERM to the whole group now, SIGKILL after [`KILL_GRACE`] if anything survived.
    /// Signalling latexmk alone leaves pdflatex running as an orphan. On Windows, which has no
    /// SIGTERM for these programs, the whole job ends at once.
    fn stop(self: &Arc<Self>, timed_out: bool) {
        if self.is_finished() || self.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        if timed_out {
            self.timed_out.store(true, Ordering::SeqCst);
        }
        #[cfg(windows)]
        self.job.terminate(1);
        #[cfg(unix)]
        self.escalate();
    }

    #[cfg(unix)]
    fn escalate(self: &Arc<Self>) {
        {
            let state = self
                .state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.finished {
                return;
            }
            self.signal(libc::SIGTERM);
        }
        let group = Arc::clone(self);
        let escalate = thread::Builder::new()
            .name("lemma-build-kill".into())
            .spawn(move || {
                let (lock, cvar) = &group.state;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (mut state, _) = cvar
                    .wait_timeout_while(guard, KILL_GRACE, |s| !s.finished)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !state.finished && group.alive() {
                    group.signal(libc::SIGKILL);
                    state.escalated = true;
                    cvar.notify_all();
                }
            });
        if escalate.is_err() {
            let mut state = self
                .state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.finished {
                self.signal(libc::SIGKILL);
                state.escalated = true;
                self.state.1.notify_all();
            }
        }
    }

    #[cfg(unix)]
    fn signal(&self, signal: libc::c_int) {
        // A group id of 0 or 1 would signal our own group or init; ours is always latexmk's pid.
        if self.pgid > 1 {
            // SAFETY: killpg takes plain integers and has no memory-safety preconditions.
            unsafe {
                libc::killpg(self.pgid, signal);
            }
        }
    }

    /// Whether any process (zombies included) is still in the group.
    #[cfg(unix)]
    fn alive(&self) -> bool {
        if self.pgid <= 1 {
            return false;
        }
        // SAFETY: signal 0 only checks that the group exists; no memory is involved.
        let result = unsafe { libc::killpg(self.pgid, 0) };
        result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    /// Whether any process is still in the job.
    #[cfg(windows)]
    fn alive(&self) -> bool {
        self.job.has_processes()
    }

    fn wait_until_gone(&self, limit: Duration) {
        if !self.alive() {
            return;
        }
        let deadline = Instant::now() + limit;
        let mut nap = Duration::from_millis(10);
        let (lock, cvar) = &self.state;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut saw_escalated = guard.escalated;
        while self.alive() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = nap.min(remaining);
            let (next, _) = cvar
                .wait_timeout_while(guard, wait, |s| !s.finished && s.escalated == saw_escalated)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next;
            if guard.escalated != saw_escalated {
                saw_escalated = guard.escalated;
                nap = Duration::from_millis(10);
            } else {
                nap = (nap * 2).min(Duration::from_millis(50));
            }
        }
    }
}

#[derive(Debug, Default)]
struct CancelInner {
    cancelled: bool,
    timed_out: bool,
    active: Option<Arc<Group>>,
    last_pgid: i32,
}

/// Shared cancellation state spanning every step of one build (a single `latexmk` process, or
/// multiple `rstex` passes plus `bibtex`/`biber`/`makeindex` tool runs).
#[derive(Debug, Default)]
struct CancelState {
    inner: Mutex<CancelInner>,
}

impl CancelState {
    fn with_group(group: &Arc<Group>) -> Self {
        Self {
            inner: Mutex::new(CancelInner {
                cancelled: false,
                timed_out: false,
                active: Some(Arc::clone(group)),
                last_pgid: group.pgid,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CancelInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Registers `group` as the active step. If cancellation or timeout already fired, stops
    /// `group` immediately.
    fn attach(&self, group: &Arc<Group>) {
        let stop_timed_out = {
            let mut inner = self.lock();
            inner.last_pgid = group.pgid;
            inner.active = Some(Arc::clone(group));
            if inner.cancelled {
                Some(inner.timed_out)
            } else {
                None
            }
        };
        if let Some(timed_out) = stop_timed_out {
            group.stop(timed_out);
        }
    }

    fn detach(&self) {
        self.lock().active = None;
    }

    fn stop(&self, timed_out: bool) {
        let active = {
            let mut inner = self.lock();
            inner.cancelled = true;
            if timed_out {
                inner.timed_out = true;
            }
            inner.active.clone()
        };
        if let Some(group) = active {
            group.stop(timed_out);
        }
    }

    fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    fn is_timed_out(&self) -> bool {
        self.lock().timed_out
    }

    fn pgid(&self) -> i32 {
        self.lock().last_pgid
    }
}

/// Stops a running build from another thread. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Canceller {
    cancel: Arc<CancelState>,
}

impl Canceller {
    /// killpg(pgid, SIGTERM); SIGKILL after 500 ms if still alive (on Windows: ends the job).
    /// Idempotent; does nothing once the build has finished.
    pub fn cancel(&self) {
        self.cancel.stop(false);
    }

    /// The active process-group id of the build (the compiler's or tool's pid).
    pub fn pgid(&self) -> i32 {
        self.cancel.pgid()
    }
}

/// How [`Build::wait`] drives the build after the initial process was spawned.
#[derive(Debug)]
enum Driver {
    Latexmk,
    Rstex {
        program: PathBuf,
        forced: bool,
        log_path: PathBuf,
        stderr_path: PathBuf,
    },
}

/// A running build (`rstex` or `latexmk`). Dropping it without [`Build::wait`] stops the build.
#[derive(Debug)]
pub struct Build {
    /// `None` only after `Drop` handed the child to a reaper thread.
    child: Option<Child>,
    group: Arc<Group>,
    cancel: Arc<CancelState>,
    driver: Driver,
    started: Instant,
    req: BuildRequest,
    /// The log of the precompiled preamble the build runs with ([`Build::start_with`]).
    preamble_log: Option<PathBuf>,
}

/// How a build ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildStatus {
    /// The compiler exited with code 0.
    Success,
    /// The compiler exited with a non-zero code (TeX errors, tool failure, or pass limit) or was
    /// killed by someone else.
    Errors,
    /// [`Canceller::cancel`] stopped it.
    Cancelled,
    /// The request's timeout stopped it.
    TimedOut,
    /// The compiler could not be started.
    SpawnFailed(String),
}

/// Everything the app needs after a build.
#[derive(Clone, Debug)]
pub struct BuildOutcome {
    pub status: BuildStatus,
    pub exit_code: Option<i32>,
    pub elapsed: Duration,
    /// The parsed `.log`, with the `.blg` diagnostics appended.
    pub report: LogReport,
    /// Set when the log says "Output written" (also on non-fatal TeX errors).
    pub pdf: Option<PathBuf>,
    /// The stamp of `pdf` when the build ended. A build that wrote no new PDF (latexmk's "All
    /// targets are up-to-date" or rstex's `passes=0 result=stable` leaves the last run's log,
    /// which still says "Output written") reports the stamp of the one before.
    pub pdf_stamp: Option<PdfStamp>,
    pub synctex: Option<PathBuf>,
}

impl BuildOutcome {
    /// Whether this build wrote (or kept) a PDF that the preview should display and copy:
    /// a successful build, or TeX errors that still shipped a PDF (rstex exit codes 1/11 or
    /// latexmk exit code 12).
    pub fn has_output(&self) -> bool {
        self.status == BuildStatus::Success
            || (self.status == BuildStatus::Errors
                && self.pdf.is_some()
                && matches!(self.exit_code, Some(1 | 11 | 12)))
    }

    /// The outcome for a build whose [`Build::start`] failed.
    pub fn spawn_failed(error: &io::Error) -> Self {
        BuildOutcome::without_run(BuildStatus::SpawnFailed(error.to_string()))
    }

    /// The outcome for a build that was stopped before latexmk built (during [`Build::clean`]).
    pub fn cancelled() -> Self {
        BuildOutcome::without_run(BuildStatus::Cancelled)
    }

    fn without_run(status: BuildStatus) -> Self {
        BuildOutcome {
            status,
            exit_code: None,
            elapsed: Duration::ZERO,
            report: LogReport::default(),
            pdf: None,
            pdf_stamp: None,
            synctex: None,
        }
    }
}

/// Identifies one version of a PDF: its size and its modification time, to the nanosecond.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PdfStamp {
    pub len: u64,
    pub modified: SystemTime,
}

impl PdfStamp {
    /// The stamp of `pdf` (blocking: call it off the main thread). `None` when it cannot be
    /// read, and when its modification time is a whole second: a file system that keeps
    /// whole seconds only (FAT, HFS+) would give two builds within a second the same stamp.
    pub fn of(pdf: &Path) -> Option<PdfStamp> {
        let meta = fs::metadata(pdf).ok()?;
        let modified = meta.modified().ok()?;
        let fraction = modified.duration_since(UNIX_EPOCH).ok()?.subsec_nanos();
        (fraction != 0).then_some(PdfStamp {
            len: meta.len(),
            modified,
        })
    }
}

impl Build {
    /// Creates the output and mirror directories, then spawns the configured compiler (`rstex`
    /// with `--until-stable` or `latexmk`) in the root's directory as the leader of a new process
    /// group (on Windows: in a new job), with stdin from `/dev/null`.
    pub fn start(req: &BuildRequest) -> io::Result<Build> {
        if let Some(program) = req.rstex_program() {
            return Build::launch_rstex(req, program, false);
        }
        let (args, env) = command_line(req);
        Build::launch(req, &args, env)
    }

    /// [`Build::start`] forcing a TeX pass even when nothing changed (`RSTEX_NO_SHORTCUT=1` for
    /// `rstex`, `-g` for `latexmk`).
    pub fn start_forced(req: &BuildRequest) -> io::Result<Build> {
        if let Some(program) = req.rstex_program() {
            return Build::launch_rstex(req, program, true);
        }
        let (mut args, env) = command_line(req);
        args.insert(args.len() - 1, "-g".into());
        Build::launch(req, &args, env)
    }

    /// [`Build::start`] with the precompiled preamble `format` (see [`crate::preamble`]): TeX
    /// starts with the preamble loaded, and the outcome's diagnostics begin with those of the
    /// run that loaded it. (Only used with `latexmk`; `rstex` checkpoints preambles natively.)
    pub fn start_with(req: &BuildRequest, format: &Format) -> io::Result<Build> {
        let (mut args, mut env) = command_line(req);
        format.apply(&mut args, &mut env);
        let mut build = Build::launch(req, &args, env)?;
        build.preamble_log = Some(format.log().to_path_buf());
        Ok(build)
    }

    /// Blocking: removes what the build of `req` generated, so that the next build starts from
    /// the sources, while keeping the PDF, SyncTeX, sources, and any source `.bbl`.
    ///
    /// Under `rstex`, cleans generated files directly without requiring `latexmk`. Under
    /// `latexmk`, runs `latexmk -c` (enforcing `req.timeout` and supporting cancellation via
    /// `started`) and also removes any leftover `rstex` state files.
    pub fn clean(req: &BuildRequest, started: impl FnOnce(Canceller)) -> io::Result<()> {
        if req.uses_rstex() {
            return rstex::clean_outputs(req);
        }
        let mut clean = Build::launch(req, &clean_command_line(req), Vec::new())?;
        started(clean.canceller());
        let (status, exit_code, _) = clean.wait_for_exit();
        match status {
            BuildStatus::Success => {
                rstex::clean_rstex_state_files(req);
                Ok(())
            }
            BuildStatus::Cancelled => Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "latexmk -c was stopped",
            )),
            BuildStatus::TimedOut => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "latexmk -c did not finish within {} s",
                    req.timeout.as_secs()
                ),
            )),
            _ => Err(io::Error::other(match exit_code {
                Some(code) => format!("latexmk -c failed with exit code {code}"),
                None => "latexmk -c was killed by a signal".to_owned(),
            })),
        }
    }

    /// Starts the first `rstex --until-stable` pass, capturing stdout into
    /// `<outdir>/<stem>.rstex.log` and stderr into a private temp file outside `out_dir`
    /// (keeping stderr separate from TeX stdout prevents protocol spoofing, and keeping it out
    /// of `out_dir` avoids perturbing `rstex`'s unchanged-build directory listing check).
    fn launch_rstex(req: &BuildRequest, program: PathBuf, forced: bool) -> io::Result<Build> {
        let (root_dir, stem) = root_parts(&req.root)?;
        let out_dir = prepare_output_dirs(req, &root_dir)?;
        let log_path = out_dir.join(file_name(stem, "rstex.log"));
        let seq = STDERR_SEQ.fetch_add(1, Ordering::Relaxed);
        let stderr_path =
            std::env::temp_dir().join(format!("lemma-rstex-{}-{seq}.stderr", std::process::id()));
        let (args, env) = rstex::command_line(req, forced);
        let stdout = File::create(&log_path).map_or_else(|_| Stdio::null(), Stdio::from);
        let stderr = File::create(&stderr_path).map_or_else(|_| Stdio::null(), Stdio::from);
        let started = Instant::now();
        let (child, group) = spawn_in_group(&program, &args, &env, &root_dir, stdout, stderr)?;
        let group = Arc::new(group);
        let cancel = Arc::new(CancelState::with_group(&group));
        Ok(Build {
            child: Some(child),
            group,
            cancel,
            driver: Driver::Rstex {
                program,
                forced,
                log_path,
                stderr_path,
            },
            started,
            req: req.clone(),
            preamble_log: None,
        })
    }

    /// What [`Build::start`] does for `latexmk`, with the arguments `args` and extra `env`.
    fn launch(
        req: &BuildRequest,
        args: &[OsString],
        env: Vec<(String, String)>,
    ) -> io::Result<Build> {
        let (root_dir, stem) = root_parts(&req.root)?;
        let output = root_dir
            .join(&req.outdir)
            .join(file_name(stem, "latexmk.log"));
        Build::launch_program(req, &req.latexmk, args, env, &output)
    }

    /// [`Build::launch`] of `program` instead of latexmk, its output going to `output`.
    pub(crate) fn launch_program(
        req: &BuildRequest,
        program: &Path,
        args: &[OsString],
        env: Vec<(String, String)>,
        output: &Path,
    ) -> io::Result<Build> {
        let (root_dir, _) = root_parts(&req.root)?;
        let _ = prepare_output_dirs(req, &root_dir)?;
        let (stdout, stderr) = match File::create(output) {
            Ok(file) => match file.try_clone() {
                Ok(copy) => (Stdio::from(file), Stdio::from(copy)),
                Err(_) => (Stdio::from(file), Stdio::null()),
            },
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        let started = Instant::now();
        let (child, group) = spawn_in_group(program, args, &env, &root_dir, stdout, stderr)?;
        let group = Arc::new(group);
        let cancel = Arc::new(CancelState::with_group(&group));
        Ok(Build {
            child: Some(child),
            group,
            cancel,
            driver: Driver::Latexmk,
            started,
            req: req.clone(),
            preamble_log: None,
        })
    }

    /// A handle that cancels this build from another thread.
    pub fn canceller(&self) -> Canceller {
        Canceller {
            cancel: Arc::clone(&self.cancel),
        }
    }

    /// Blocking: waits (enforcing `req.timeout`), running any auxiliary tools (`bibtex`, `biber`,
    /// `makeindex`) that `rstex --until-stable` requests, then parses `<outdir>/<jobname>.log`
    /// and any `.blg`.
    ///
    /// After a cancel or timeout it also waits (up to 1.5 s) until the whole process group has
    /// exited, so no TeX process is left writing into the output directory. Runaway arguments
    /// are located in the project files listed in the `.fls`, and relative `.blg` paths are
    /// resolved against the root's directory. If the compiler fails without any error in the log
    /// or `.blg`, an error on the root file names the missing program or carries the end of the
    /// driver's output as context.
    pub fn wait(mut self) -> BuildOutcome {
        match &self.driver {
            Driver::Latexmk => {
                let (status, exit_code, elapsed) = self.wait_for_exit();
                self.outcome(status, exit_code, elapsed, None, None)
            }
            Driver::Rstex { .. } => self.wait_rstex(),
        }
    }

    /// Drives the `rstex --until-stable` multi-pass + auxiliary tool (`bibtex`/`biber`/`makeindex`)
    /// loop under a shared timeout and [`CancelState`].
    fn wait_rstex(mut self) -> BuildOutcome {
        let Driver::Rstex {
            program,
            forced,
            log_path,
            stderr_path,
        } = &self.driver
        else {
            unreachable!("wait_rstex called for non-rstex driver");
        };
        let program = program.clone();
        let forced = *forced;
        let log_path = log_path.clone();
        let stderr_path = stderr_path.clone();

        let (root_dir, _) = match root_parts(&self.req.root) {
            Ok(parts) => parts,
            Err(_) => (PathBuf::from("."), OsStr::new("")),
        };
        let out_dir = resolve(&root_dir, Path::new(&self.req.outdir));

        let mut last_stderr = String::new();
        let mut tool_diag: Option<Diagnostic> = None;
        let (mut status, mut exit_code) = (BuildStatus::Errors, None);

        for round in 0..=rstex::MAX_TOOL_ROUNDS {
            let (step_status, step_code, _) = self.wait_for_exit();
            status = step_status;
            exit_code = step_code;

            last_stderr = read_capped(&stderr_path, LATEXMK_OUTPUT_BYTES).unwrap_or_default();
            let _ = fs::remove_file(&stderr_path);
            if !last_stderr.is_empty() {
                append_log(&log_path, &last_stderr);
            }

            if matches!(status, BuildStatus::Cancelled | BuildStatus::TimedOut) {
                break;
            }
            if exit_code != Some(rstex::STATUS_TOOL) {
                break;
            }

            let tools = rstex::parse_tool_requests(&last_stderr);
            if tools.is_empty() || round == rstex::MAX_TOOL_ROUNDS {
                status = BuildStatus::Errors;
                break;
            }

            let mut tools_ok = true;
            for req_tool in tools {
                match self.run_aux_tool(
                    req_tool.tool,
                    &req_tool.file,
                    &root_dir,
                    &out_dir,
                    &log_path,
                ) {
                    ToolOutcome::Ok => {}
                    ToolOutcome::Stopped(stop_status) => {
                        status = stop_status;
                        exit_code = None;
                        tools_ok = false;
                        break;
                    }
                    ToolOutcome::Failed { missing, code } => {
                        let root = std::path::absolute(&self.req.root)
                            .unwrap_or_else(|_| self.req.root.clone());
                        let root = normalize(&root);
                        let tail = output_end(&log_path).and_then(|s| output_tail(&s));
                        tool_diag = Some(rstex::tool_failure(
                            root,
                            req_tool.tool,
                            missing,
                            code,
                            tail,
                        ));
                        status = BuildStatus::Errors;
                        exit_code = code;
                        tools_ok = false;
                        break;
                    }
                }
            }
            if !tools_ok {
                break;
            }

            if self.cancel.is_timed_out()
                || self
                    .req
                    .timeout
                    .saturating_sub(self.started.elapsed())
                    .is_zero()
            {
                status = BuildStatus::TimedOut;
                exit_code = None;
                break;
            }
            if self.cancel.is_cancelled() {
                status = BuildStatus::Cancelled;
                exit_code = None;
                break;
            }

            let (args, env) = rstex::command_line(&self.req, forced);
            let stdout = open_append_stdio(&log_path);
            let stderr = File::create(&stderr_path).map_or_else(|_| Stdio::null(), Stdio::from);
            match spawn_in_group(&program, &args, &env, &root_dir, stdout, stderr) {
                Ok((child, group)) => {
                    let group = Arc::new(group);
                    self.cancel.attach(&group);
                    self.child = Some(child);
                    self.group = group;
                }
                Err(e) => {
                    return BuildOutcome::spawn_failed(&e);
                }
            }
        }

        let elapsed = self.started.elapsed();
        self.outcome(status, exit_code, elapsed, Some(&last_stderr), tool_diag)
    }

    fn run_aux_tool(
        &mut self,
        tool: AuxTool,
        file: &str,
        root_dir: &Path,
        out_dir: &Path,
        log_path: &Path,
    ) -> ToolOutcome {
        if self.cancel.is_timed_out()
            || self
                .req
                .timeout
                .saturating_sub(self.started.elapsed())
                .is_zero()
        {
            return ToolOutcome::Stopped(BuildStatus::TimedOut);
        }
        if self.cancel.is_cancelled() {
            return ToolOutcome::Stopped(BuildStatus::Cancelled);
        }
        let (prog, args, env) = rstex::tool_command(tool, file, root_dir, out_dir);
        append_log(
            log_path,
            &format!("\n--- running {} {} ---\n", prog.to_string_lossy(), file),
        );
        let (stdout, stderr) = open_append_pair(log_path);
        let (child, group) =
            match spawn_in_group_os(Path::new(&prog), &args, &env, out_dir, stdout, stderr) {
                Ok(pair) => pair,
                Err(e) => {
                    return ToolOutcome::Failed {
                        missing: e.kind() == io::ErrorKind::NotFound,
                        code: None,
                    };
                }
            };
        let group = Arc::new(group);
        self.cancel.attach(&group);
        self.child = Some(child);
        self.group = group;
        let (step_status, step_code, _) = self.wait_for_exit();
        if matches!(step_status, BuildStatus::Cancelled | BuildStatus::TimedOut) {
            return ToolOutcome::Stopped(step_status);
        }
        if tool.succeeded(step_code) {
            ToolOutcome::Ok
        } else {
            ToolOutcome::Failed {
                missing: false,
                code: step_code,
            }
        }
    }

    /// Blocking: waits for the current child process (stopping it at `req.timeout`) and, after a
    /// cancel or timeout, up to 1.5 s for the rest of its process group. Returns how the step
    /// ended, its exit code (`None` when a signal ended it) and elapsed time since build start.
    pub(crate) fn wait_for_exit(&mut self) -> (BuildStatus, Option<i32>, Duration) {
        let timeout = self.req.timeout.saturating_sub(self.started.elapsed());
        let (done, finished) = mpsc::channel::<()>();
        let cancel = Arc::clone(&self.cancel);
        let watchdog = thread::Builder::new()
            .name("lemma-build-timeout".into())
            .spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = finished.recv_timeout(timeout) {
                    cancel.stop(true);
                }
            });
        let exit = self.child.as_mut().and_then(|child| child.wait().ok());
        let elapsed = self.started.elapsed();
        drop(done);
        if let Ok(watchdog) = watchdog {
            let _ = watchdog.join();
        }
        let cancelled = self.group.cancelled.load(Ordering::SeqCst) || self.cancel.is_cancelled();
        if cancelled {
            self.group.wait_until_gone(GROUP_EXIT_LIMIT);
        }
        self.group.mark_finished();
        self.cancel.detach();

        let exit_code = exit.and_then(|status| status.code());
        let status = if self.group.timed_out.load(Ordering::SeqCst) || self.cancel.is_timed_out() {
            BuildStatus::TimedOut
        } else if cancelled {
            BuildStatus::Cancelled
        } else if exit_code == Some(0) {
            BuildStatus::Success
        } else {
            BuildStatus::Errors
        };
        (status, exit_code, elapsed)
    }

    fn outcome(
        &self,
        status: BuildStatus,
        exit_code: Option<i32>,
        elapsed: Duration,
        rstex_stderr: Option<&str>,
        tool_diag: Option<Diagnostic>,
    ) -> BuildOutcome {
        let root = std::path::absolute(&self.req.root).unwrap_or_else(|_| self.req.root.clone());
        let root = normalize(&root);
        let (root_dir, stem) = match root_parts(&root) {
            Ok((dir, stem)) => (dir, stem.to_owned()),
            Err(_) => (PathBuf::new(), root.as_os_str().to_owned()),
        };
        let out_dir = resolve(&root_dir, Path::new(&self.req.outdir));
        let output_file = |ext: &str| out_dir.join(file_name(&stem, ext));

        let parse = |log: &str| parse_log(log, &root_dir, &|p: &Path| root_dir.join(p).is_file());
        let mut report = read_capped(&output_file("log"), MAX_LOG_BYTES)
            .map(|log| parse(&log))
            .unwrap_or_default();
        // The preamble's warnings were logged when it was precompiled: first, as in its own log.
        if let Some(log) = self
            .preamble_log
            .as_deref()
            .and_then(|p| read_capped(p, MAX_LOG_BYTES))
        {
            let mut diagnostics = parse(&log).diagnostics;
            // A dump ships no pages, which its log says.
            diagnostics.retain(|d| !d.message.starts_with("No pages of output"));
            diagnostics.append(&mut report.diagnostics);
            report.diagnostics = diagnostics;
        }
        if report.diagnostics.iter().any(|d| runaway_text(d).is_some()) {
            let sources = project_sources(&output_file("fls"), &root, &root_dir, &out_dir);
            locate_runaways(&mut report, &sources);
        }
        let blg = uses_bibliography(&output_file("aux"), &output_file("fls"))
            .then(|| read_capped(&output_file("blg"), MAX_LOG_BYTES))
            .flatten();
        if let Some(blg) = blg {
            let mut diagnostics = parse_blg(&blg, &[]);
            for d in &mut diagnostics {
                if d.path.as_os_str().is_empty() {
                    d.path = root.clone();
                } else if d.path.is_relative() {
                    let path = resolve(&root_dir, &d.path);
                    if path.exists() {
                        d.path = path;
                    }
                }
            }
            report.diagnostics.extend(diagnostics);
        }
        let has_error = report
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error);
        if status == BuildStatus::Errors && !has_error {
            if let Some(diag) = tool_diag {
                report.diagnostics.push(diag);
            } else if let Some(stderr) = rstex_stderr {
                let tail = output_end(&output_file("rstex.log")).and_then(|s| output_tail(&s));
                report.diagnostics.push(rstex::rstex_failure(
                    root.clone(),
                    exit_code,
                    stderr,
                    tail,
                ));
            } else {
                let output = output_end(&output_file("latexmk.log"));
                report.diagnostics.push(latexmk_failure(
                    root.clone(),
                    exit_code,
                    output.as_deref().unwrap_or(""),
                ));
            }
        }
        let pdf = report
            .output
            .as_ref()
            .map(|(path, _)| path.with_extension("pdf"))
            .filter(|path| path.is_file());
        let pdf_stamp = pdf.as_deref().and_then(PdfStamp::of);
        let synctex = pdf
            .as_ref()
            .map(|path| path.with_extension("synctex.gz"))
            .filter(|path| path.is_file());
        BuildOutcome {
            status,
            exit_code,
            elapsed,
            report,
            pdf,
            pdf_stamp,
            synctex,
        }
    }
}

enum ToolOutcome {
    Ok,
    Stopped(BuildStatus),
    Failed { missing: bool, code: Option<i32> },
}

fn prepare_output_dirs(req: &BuildRequest, root_dir: &Path) -> io::Result<PathBuf> {
    let out_dir = root_dir.join(&req.outdir);
    fs::create_dir_all(&out_dir)?;
    for dir in &req.mirror_dirs {
        if is_plain_relative(dir) {
            fs::create_dir_all(out_dir.join(dir))?;
        }
    }
    Ok(out_dir)
}

fn spawn_in_group(
    program: &Path,
    args: &[OsString],
    env: &[(String, String)],
    cwd: &Path,
    stdout: Stdio,
    stderr: Stdio,
) -> io::Result<(Child, Group)> {
    let env_os: Vec<(OsString, OsString)> = env
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    spawn_in_group_os(program, args, &env_os, cwd, stdout, stderr)
}

fn spawn_in_group_os(
    program: &Path,
    args: &[OsString],
    env: &[(OsString, OsString)],
    cwd: &Path,
    stdout: Stdio,
    stderr: Stdio,
) -> io::Result<(Child, Group)> {
    let mut command = lemma_core::process::command(program);
    command
        .args(args)
        .envs(env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    let cannot_run =
        |e: io::Error| io::Error::new(e.kind(), format!("cannot run {}: {e}", program.display()));
    #[cfg(unix)]
    let pair = {
        let child = command.process_group(0).spawn().map_err(cannot_run)?;
        let pgid = libc::pid_t::try_from(child.id())
            .map_err(|_| io::Error::other("child pid does not fit in pid_t"))?;
        (child, Group::new(pgid))
    };
    #[cfg(windows)]
    let pair = {
        let (child, job) = lemma_core::process::Job::spawn(&mut command).map_err(cannot_run)?;
        let pid = child.id();
        (child, Group::new(pid, job))
    };
    Ok(pair)
}

fn open_append_stdio(path: &Path) -> Stdio {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_or_else(|_| Stdio::null(), Stdio::from)
}

fn open_append_pair(path: &Path) -> (Stdio, Stdio) {
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => match file.try_clone() {
            Ok(copy) => (Stdio::from(file), Stdio::from(copy)),
            Err(_) => (Stdio::from(file), Stdio::null()),
        },
        Err(_) => (Stdio::null(), Stdio::null()),
    }
}

fn append_log(path: &Path, text: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(text.as_bytes());
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        if let Driver::Rstex { stderr_path, .. } = &self.driver {
            let _ = fs::remove_file(stderr_path);
        }
        if self.group.is_finished() {
            return;
        }
        self.cancel.stop(false);
        if let Some(mut child) = self.child.take() {
            let group = Arc::clone(&self.group);
            let cancel = Arc::clone(&self.cancel);
            let _ = thread::Builder::new()
                .name("lemma-build-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                    group.wait_until_gone(GROUP_EXIT_LIMIT);
                    group.mark_finished();
                    cancel.detach();
                });
        }
    }
}

/// The root's directory (`.` for a bare file name) and its file stem.
pub(crate) fn root_parts(root: &Path) -> io::Result<(PathBuf, &OsStr)> {
    let stem = root.file_stem().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a file: {}", root.display()),
        )
    })?;
    let dir = match root.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok((dir, stem))
}

/// `<stem>.<ext>`; the stem may itself contain dots.
pub(crate) fn file_name(stem: &OsStr, ext: &str) -> PathBuf {
    let mut name = stem.to_os_string();
    name.push(".");
    name.push(ext);
    PathBuf::from(name)
}

/// A mirror directory must stay inside the output directory.
fn is_plain_relative(dir: &Path) -> bool {
    dir.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Reads at most `cap` bytes of `path`, replacing invalid UTF-8 (logs may contain any bytes).
/// Only regular files are read (symlinks are followed): a FIFO would block, and a device such as
/// /dev/zero never ends.
pub(crate) fn read_capped(path: &Path, cap: u64) -> Option<String> {
    lemma_core::read_regular_prefix(path, cap)
}

/// Whether this run used a bibliography, so that the `.blg` belongs to it: the `.aux` asks BibTeX
/// for a database (`\bibdata`), or the `.fls` shows biblatex writing its `.bcf` or the document
/// reading its `.bbl`. latexmk never deletes an old `.blg`, so after the bibliography is removed
/// the file stays behind with the last run's messages.
fn uses_bibliography(aux: &Path, fls: &Path) -> bool {
    let bibdata = read_capped(aux, MAX_LOG_BYTES).is_some_and(|aux| aux.contains("\\bibdata{"));
    bibdata
        || read_capped(fls, MAX_LOG_BYTES).is_some_and(|fls| {
            fls.lines().any(|line| {
                let ext = |prefix: &str, ext: &str| {
                    line.strip_prefix(prefix)
                        .is_some_and(|p| Path::new(p).extension().is_some_and(|e| e == ext))
                };
                ext("OUTPUT ", "bcf") || ext("INPUT ", "bbl")
            })
        })
}

/// The root plus the project files (`.tex`, `.sty`, `.cls`, `.ltx` under the root's directory,
/// outside the output directory) that the `.fls` lists as inputs, with their text. When the
/// output directory is the root's directory (`outdir = "."`) or above it, it holds the sources
/// too, and only the extension tells them apart.
fn project_sources(
    fls: &Path,
    root: &Path,
    root_dir: &Path,
    out_dir: &Path,
) -> Vec<(PathBuf, String)> {
    let out_dir_holds_sources = root_dir.starts_with(out_dir);
    let mut paths = vec![root.to_path_buf()];
    if let Some(fls) = read_capped(fls, MAX_LOG_BYTES) {
        let pwd = fls
            .lines()
            .find_map(|l| l.strip_prefix("PWD "))
            .map_or_else(|| root_dir.to_path_buf(), PathBuf::from);
        for input in fls.lines().filter_map(|l| l.strip_prefix("INPUT ")) {
            let path = resolve(&pwd, Path::new(input));
            let is_source = path
                .extension()
                .is_some_and(|e| ["tex", "sty", "cls", "ltx"].iter().any(|s| e == *s));
            if is_source
                && path.starts_with(root_dir)
                && (out_dir_holds_sources || !path.starts_with(out_dir))
                && !paths.contains(&path)
            {
                paths.push(path);
            }
        }
    }
    paths
        .into_iter()
        .filter_map(|path| {
            let text = read_capped(&path, MAX_SOURCE_BYTES)?;
            Some((path, text))
        })
        .collect()
}

/// The end of latexmk's output (its last [`LATEXMK_OUTPUT_BYTES`]).
fn output_end(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(LATEXMK_OUTPUT_BYTES)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The last few lines of latexmk's `output` that say something: without blank lines, its
/// `-----` rules, and the advice it closes every failure with ("Sometimes, the -f option can be
/// used…", the same whatever failed).
fn output_tail(output: &str) -> Option<String> {
    let said = output
        .rfind("Latexmk: Sometimes, the -f option")
        .map_or(output, |advice| &output[..advice]);
    let lines: Vec<&str> = said
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty() && !l.trim_start().starts_with("---"))
        .collect();
    let tail = lines[lines.len().saturating_sub(LATEXMK_TAIL_LINES)..].join("\n");
    (!tail.is_empty()).then_some(tail)
}

/// A program latexmk could not run because it is not installed (or not on `PATH`): its name
/// and the line that says so, which the shell (`sh: 1: biber: not found`, `sh: line 1: biber:
/// command not found`) or Windows' `cmd` (`'biber' is not recognized as an internal or external
/// command,`) printed into latexmk's `output`.
fn missing_program(output: &str) -> Option<(&str, &str)> {
    output.lines().map(str::trim).find_map(|line| {
        let name = match line.strip_prefix('\'') {
            Some(quoted) => {
                quoted
                    .split_once("' is not recognized as an internal or external command")?
                    .0
            }
            None => {
                let said = line
                    .strip_suffix(": command not found")
                    .or_else(|| line.strip_suffix(": not found"))?;
                // `<shell>: [<line>: ]<program>`, the shell's name first.
                let (shell, rest) = said.split_once(": ")?;
                if !shell.ends_with("sh") {
                    return None;
                }
                rest.rsplit(": ").next()?
            }
        };
        let plain = !name.is_empty() && !name.contains(char::is_whitespace);
        plain.then_some((name, line))
    })
}

/// The error of a latexmk that failed although TeX reported none, with the end of its `output`:
/// a program it could not run is named, else its exit code is given with the last lines it
/// printed.
fn latexmk_failure(root: PathBuf, exit_code: Option<i32>, output: &str) -> Diagnostic {
    let (message, context) = match missing_program(output) {
        Some((program, line)) => (
            format!(
                "{program} was not found: install it with your TeX distribution (latexmk could \
                 not run it)"
            ),
            Some(line.to_owned()),
        ),
        None => (
            match exit_code {
                Some(code) => format!("latexmk failed with exit code {code}"),
                None => "latexmk was killed by a signal".to_owned(),
            },
            output_tail(output),
        ),
    };
    Diagnostic {
        path: root,
        line: None,
        severity: Severity::Error,
        message,
        context,
        source: DiagSource::Tex,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Compiler;
    #[cfg(unix)]
    use std::process::Command;

    #[test]
    fn pdf_stamps_tell_versions_apart_but_not_within_a_whole_second() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pdf = dir.path().join("main.pdf");
        assert_eq!(PdfStamp::of(&pdf), None, "no file");
        fs::write(&pdf, "%PDF-1.5 one").unwrap();
        let at = |nanos| UNIX_EPOCH + Duration::new(1_800_000_000, nanos);
        let touch = |nanos| {
            let file = File::options().write(true).open(&pdf).unwrap();
            file.set_modified(at(nanos)).unwrap();
        };
        touch(250_000_000);
        let first = PdfStamp::of(&pdf).expect("a stamp");
        assert_eq!(
            first,
            PdfStamp {
                len: 12,
                modified: at(250_000_000)
            }
        );
        assert_eq!(PdfStamp::of(&pdf), Some(first), "an untouched file");
        // The same size a microsecond later (NTFS keeps 100 ns), or another size at the same time.
        touch(250_001_000);
        assert_ne!(PdfStamp::of(&pdf), Some(first));
        fs::write(&pdf, "%PDF-1.5 two!").unwrap();
        touch(250_000_000);
        assert_ne!(PdfStamp::of(&pdf), Some(first));
        // Whole seconds: perhaps a file system that keeps no fractions.
        touch(0);
        assert_eq!(PdfStamp::of(&pdf), None);
    }

    #[test]
    fn root_parts_of_bare_and_nested_names() {
        let (dir, stem) = root_parts(Path::new("main.tex")).expect("parts");
        assert_eq!((dir.as_path(), stem), (Path::new("."), OsStr::new("main")));
        let (dir, stem) = root_parts(Path::new("/p/my.thesis.tex")).expect("parts");
        assert_eq!(
            (dir.as_path(), stem),
            (Path::new("/p"), OsStr::new("my.thesis"))
        );
        assert!(root_parts(Path::new("/")).is_err());
        assert_eq!(
            file_name(stem, "synctex.gz"),
            Path::new("my.thesis.synctex.gz")
        );
    }

    #[test]
    fn mirror_dirs_stay_inside() {
        assert!(is_plain_relative(Path::new("chapters/part1")));
        assert!(is_plain_relative(Path::new("./chapters")));
        assert!(!is_plain_relative(Path::new("../shared")));
        assert!(!is_plain_relative(Path::new("/tmp/x")));
    }

    #[test]
    fn start_reports_a_missing_latexmk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let req = BuildRequest {
            root: dir.path().join("main.tex"),
            engine: crate::Engine::PdfLatex,
            outdir: ".build".into(),
            mirror_dirs: vec![PathBuf::from("chapters"), PathBuf::from("../escape")],
            timeout: Duration::from_secs(5),
            compiler: Compiler::Latexmk,
            rstex: PathBuf::from("rstex"),
            latexmk: dir.path().join("no-such-latexmk"),
        };
        let err = Build::start(&req).expect_err("must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().starts_with("cannot run "), "{err}");
        // The directories are created before the spawn; the escaping one is not.
        assert!(dir.path().join(".build/chapters").is_dir());
        assert!(!dir.path().join("escape").exists());
        let outcome = BuildOutcome::spawn_failed(&err);
        assert!(
            matches!(outcome.status, BuildStatus::SpawnFailed(ref m) if m.starts_with("cannot run "))
        );
    }

    #[test]
    fn clean_reports_a_missing_latexmk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let req = BuildRequest {
            root: dir.path().join("main.tex"),
            engine: crate::Engine::PdfLatex,
            outdir: ".build".into(),
            mirror_dirs: Vec::new(),
            timeout: Duration::from_secs(5),
            compiler: Compiler::Latexmk,
            rstex: PathBuf::from("rstex"),
            latexmk: dir.path().join("no-such-latexmk"),
        };
        let err = Build::clean(&req, |_| {}).expect_err("must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().starts_with("cannot run "), "{err}");
    }

    /// `Build::clean` runs latexmk with the clean-up's arguments in the root's directory, reports
    /// an exit code other than 0, and can be stopped.
    #[cfg(unix)]
    #[test]
    fn clean_runs_latexmk_c_in_the_root_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let latexmk = dir.path().join("fake-latexmk");
        // Copied into place by `cp`: had this process written it, a child forked meanwhile by a
        // test on another thread could still hold it open for writing ("Text file busy").
        let source = dir.path().join("fake-latexmk.src");
        fs::write(
            &source,
            "#!/bin/sh\npwd -P > args.txt\necho \"$*\" >> args.txt\n[ -f fail ] && exit 3\n\
             [ -f slow ] && sleep 30\nexit 0\n",
        )
        .expect("write");
        let copied = Command::new("cp").arg(&source).arg(&latexmk).status();
        assert!(copied.is_ok_and(|s| s.success()));
        fs::set_permissions(&latexmk, fs::Permissions::from_mode(0o755)).expect("chmod");
        let req = BuildRequest {
            root: dir.path().join("main.tex"),
            engine: crate::Engine::LuaLatex,
            outdir: ".build".into(),
            mirror_dirs: Vec::new(),
            timeout: Duration::from_secs(20),
            compiler: Compiler::Latexmk,
            rstex: PathBuf::from("rstex"),
            latexmk,
        };
        Build::clean(&req, |_| {}).expect("clean");
        let args = fs::read_to_string(dir.path().join("args.txt")).expect("args");
        let cwd = fs::canonicalize(dir.path()).expect("canonical");
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                cwd.to_str().expect("utf-8 path"),
                "-lualatex -bibtex-cond1 -c -outdir=.build ./main.tex"
            ]
        );
        fs::write(dir.path().join("fail"), "").expect("write");
        let err = Build::clean(&req, |_| {}).expect_err("exit code 3");
        assert_eq!(err.to_string(), "latexmk -c failed with exit code 3");
        fs::remove_file(dir.path().join("fail")).expect("remove");
        fs::write(dir.path().join("slow"), "").expect("write");
        let started = Instant::now();
        let err = Build::clean(&req, |canceller| canceller.cancel()).expect_err("stopped");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted, "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn output_tail_keeps_the_last_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("out.log");
        let text: String = (1..=20).map(|i| format!("line {i}\n\n")).collect();
        fs::write(&path, text).expect("write");
        let output = output_end(&path).expect("the output");
        assert_eq!(
            output_tail(&output).as_deref(),
            Some("line 16\nline 17\nline 18\nline 19\nline 20")
        );
        assert_eq!(output_end(&dir.path().join("missing")), None);
        assert_eq!(output_tail(""), None);
    }

    /// The end of latexmk 4.87's output when biber is not installed (the build wrote a PDF and
    /// its log has no error).
    const BIBER_MISSING: &str = "Latexmk: applying rule 'biber .build/main'...
------------
Running 'biber  \".build/main.bcf\"'
------------
sh: line 1: biber: command not found
Latexmk: Error return from 'biber .build/main'
Latexmk: Could not open biber log file '.build/main.blg'
Latexmk: Errors, so I did not complete making targets
Collected error summary (may duplicate other messages):
  biber .build/main: Could not open biber log file '.build/main.blg'

Latexmk: Sometimes, the -f option can be used to get latexmk
  to try to force complete processing.
  But normally, you will need to correct the file(s) that caused the
  error, and then rerun latexmk.
  In some cases, it is best to clean out generated files before rerunning
  latexmk after you've corrected the files.
";

    /// A program latexmk could not run is named, as the shells and Windows' `cmd` say it.
    #[test]
    fn a_program_latexmk_could_not_run_is_named() {
        for (line, program) in [
            ("sh: line 1: biber: command not found", "biber"),
            ("sh: 1: lualatex: not found", "lualatex"),
            ("/bin/sh: 1: makeindex: not found", "makeindex"),
            ("sh: xelatex: command not found", "xelatex"),
            (
                "'pdflatex' is not recognized as an internal or external command,",
                "pdflatex",
            ),
        ] {
            let output = format!("Running 'x'\n{line}\nLatexmk: Errors\n");
            assert_eq!(missing_program(&output), Some((program, line)), "{line}");
        }
        // TeX's and latexmk's own messages are something else.
        for output in [
            "! LaTeX Error: File `tikz-cd.sty' not found.\n",
            "Latexmk: Missing input file: not found\n",
            "Package foo Warning: font bar: not found\n",
        ] {
            assert_eq!(missing_program(output), None, "{output}");
        }

        let root = PathBuf::from("/p/main.tex");
        let failure = latexmk_failure(root.clone(), Some(12), BIBER_MISSING);
        assert_eq!(
            failure.message,
            "biber was not found: install it with your TeX distribution (latexmk could not run \
             it)"
        );
        assert_eq!(
            failure.context.as_deref(),
            Some("sh: line 1: biber: command not found")
        );
        assert_eq!(
            (failure.path, failure.line, failure.severity),
            (root, None, Severity::Error)
        );
    }

    /// Other failures show what latexmk said last, without the advice it closes every failure
    /// with.
    #[test]
    fn a_failure_shows_what_latexmk_said_before_its_advice() {
        let output = BIBER_MISSING.replace("sh: line 1: biber: command not found\n", "");
        let failure = latexmk_failure(PathBuf::from("/p/main.tex"), Some(12), &output);
        assert_eq!(failure.message, "latexmk failed with exit code 12");
        assert_eq!(
            failure.context.as_deref(),
            Some(
                "Latexmk: Error return from 'biber .build/main'\n\
                 Latexmk: Could not open biber log file '.build/main.blg'\n\
                 Latexmk: Errors, so I did not complete making targets\n\
                 Collected error summary (may duplicate other messages):\n  \
                 biber .build/main: Could not open biber log file '.build/main.blg'"
            )
        );
        let killed = latexmk_failure(PathBuf::from("/p/main.tex"), None, "");
        assert_eq!(killed.message, "latexmk was killed by a signal");
        assert_eq!(killed.context, None);
    }

    /// A cancelled build whose process ignores SIGTERM is escalated to SIGKILL after `KILL_GRACE`.
    #[cfg(unix)]
    #[test]
    fn cancel_escalates_to_sigkill_when_sigterm_is_ignored() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("stubborn.src");
        let stubborn = dir.path().join("stubborn");
        let ready = dir.path().join("ready");
        fs::write(
            &source,
            format!(
                "#!/bin/sh\ntrap '' TERM\necho ok > '{}'\nwhile true; do sleep 1; done\n",
                ready.display()
            ),
        )
        .expect("write");
        let copied = Command::new("cp").arg(&source).arg(&stubborn).status();
        assert!(copied.is_ok_and(|s| s.success()));
        fs::set_permissions(&stubborn, fs::Permissions::from_mode(0o755)).expect("chmod");
        let req = BuildRequest {
            root: dir.path().join("main.tex"),
            engine: crate::Engine::PdfLatex,
            outdir: ".build".into(),
            mirror_dirs: Vec::new(),
            timeout: Duration::from_secs(20),
            compiler: Compiler::Latexmk,
            rstex: PathBuf::from("rstex"),
            latexmk: stubborn,
        };
        let build = Build::start(&req).expect("start");
        let canceller = build.canceller();
        let waiter = thread::spawn(move || build.wait());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.is_file() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ready.is_file(), "stubborn script installed SIGTERM trap");
        let started = Instant::now();
        canceller.cancel();
        let outcome = waiter.join().expect("wait");
        assert_eq!(outcome.status, BuildStatus::Cancelled);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= KILL_GRACE.saturating_sub(Duration::from_millis(50))
                && elapsed < Duration::from_secs(3),
            "expected SIGKILL after KILL_GRACE, got {elapsed:?}"
        );
    }
}
