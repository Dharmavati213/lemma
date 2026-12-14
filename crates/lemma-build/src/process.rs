//! Running rsT (`rstex --until-stable`) and `latexmk`.
use crate::preamble::{Format, cached_preamble_diagnostics};
use crate::rstex::{self, AuxTool};
use crate::texlog::runaway_text;
use crate::{
    BuildRequest, LogReport, clean_command_line, command_line, diag, locate_runaways, norm,
    parse_blg, parse_log, resolve,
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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static STDERR_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(unix)]
const KILL_GRACE: Duration = Duration::from_millis(500);
const GROUP_EXIT_LIMIT: Duration = Duration::from_millis(1500);
pub(crate) const MAX_LOG_BYTES: u64 = 16 << 20;
const MAX_SOURCE_BYTES: u64 = 4 << 20;
const LATEXMK_OUTPUT_BYTES: u64 = 64 << 10;
const LATEXMK_TAIL_LINES: usize = 5;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
struct Group {
    pgid: i32,
    #[cfg(windows)]
    job: lemma_core::process::Job,
    stopped: AtomicBool,
    state: (Mutex<(bool, bool)>, Condvar),
}

impl Group {
    #[cfg(unix)]
    fn new(pgid: libc::pid_t) -> Self {
        Self {
            pgid,
            stopped: AtomicBool::new(false),
            state: (Mutex::new((false, false)), Condvar::new()),
        }
    }
    #[cfg(windows)]
    fn new(pid: u32, job: lemma_core::process::Job) -> Self {
        Self {
            pgid: i32::try_from(pid).unwrap_or(i32::MAX),
            job,
            stopped: AtomicBool::new(false),
            state: (Mutex::new((false, false)), Condvar::new()),
        }
    }
    fn mark_finished(&self) {
        lock(&self.state.0).0 = true;
        self.state.1.notify_all();
    }
    fn stop(self: &Arc<Self>) {
        if lock(&self.state.0).0 || self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        #[cfg(windows)]
        self.job.terminate(1);
        #[cfg(unix)]
        {
            if lock(&self.state.0).0 {
                return;
            }
            self.signal(libc::SIGTERM);
            let group = Arc::clone(self);
            let kill_now = |g: &Group, s: &mut (bool, bool)| {
                if !s.0 && g.alive() {
                    g.signal(libc::SIGKILL);
                    s.1 = true;
                    g.state.1.notify_all();
                }
            };
            let sp = thread::Builder::new()
                .name("lemma-build-kill".into())
                .spawn(move || {
                    let res =
                        group
                            .state
                            .1
                            .wait_timeout_while(lock(&group.state.0), KILL_GRACE, |s| !s.0);
                    kill_now(&group, &mut res.unwrap_or_else(PoisonError::into_inner).0);
                });
            if sp.is_err() {
                kill_now(self, &mut lock(&self.state.0));
            }
        }
    }
    #[cfg(unix)]
    fn signal(&self, sig: libc::c_int) {
        if self.pgid > 1 {
            // SAFETY: killpg takes plain integers with no memory-safety preconditions.
            unsafe {
                libc::killpg(self.pgid, sig);
            }
        }
    }
    #[cfg(unix)]
    fn alive(&self) -> bool {
        // SAFETY: signal 0 only probes whether the process group exists.
        self.pgid > 1
            && ((unsafe { libc::killpg(self.pgid, 0) }) == 0
                || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    }
    #[cfg(windows)]
    fn alive(&self) -> bool {
        self.job.has_processes()
    }
    fn wait_until_gone(&self, limit: Duration) {
        if !self.alive() {
            return;
        }
        let (deadline, mut nap) = (Instant::now() + limit, Duration::from_millis(10));
        let mut guard = lock(&self.state.0);
        let mut saw_esc = guard.1;
        while self.alive() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let res = self
                .state
                .1
                .wait_timeout_while(guard, nap.min(rem), |s| !s.0 && s.1 == saw_esc);
            guard = res.unwrap_or_else(PoisonError::into_inner).0;
            if guard.1 != saw_esc {
                (saw_esc, nap) = (guard.1, Duration::from_millis(10));
            } else {
                nap = (nap * 2).min(Duration::from_millis(50));
            }
        }
    }
}

#[derive(Debug, Default)]
struct CancelState(Mutex<(bool, bool, Option<Arc<Group>>, i32)>);
impl CancelState {
    fn with_group(g: &Arc<Group>) -> Self {
        Self(Mutex::new((false, false, Some(Arc::clone(g)), g.pgid)))
    }
    fn attach(&self, g: &Arc<Group>) {
        let cancelled = {
            let mut s = lock(&self.0);
            (s.2, s.3) = (Some(Arc::clone(g)), g.pgid);
            s.0
        };
        if cancelled {
            g.stop();
        }
    }
    fn stop(&self, timed_out: bool) {
        let active = {
            let mut s = lock(&self.0);
            (s.0, s.1) = (true, s.1 | timed_out);
            s.2.clone()
        };
        if let Some(g) = active {
            g.stop();
        }
    }
}

crate::pub_types! {
    #[derive(Debug)]
    enum Driver { Latexmk, Rstex { program: PathBuf, forced: bool, log_path: PathBuf, stderr_path: PathBuf } }
    #[derive(Clone, Debug)]
    pub struct Canceller { cancel: Arc<CancelState> }
    #[derive(Debug)]
    pub struct Build { child: Option<Child>, group: Arc<Group>, cancel: Arc<CancelState>, driver: Driver, started: Instant, req: BuildRequest, preamble_log: Option<PathBuf> }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum BuildStatus { Success, Errors, Cancelled, TimedOut, SpawnFailed(String) }
    #[derive(Clone, Debug)]
    pub struct BuildOutcome { pub status: BuildStatus, pub exit_code: Option<i32>, pub elapsed: Duration, pub report: LogReport, pub pdf: Option<PathBuf>, pub pdf_stamp: Option<PdfStamp>, pub synctex: Option<PathBuf> }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PdfStamp { pub len: u64, pub modified: SystemTime }
}

impl Canceller {
    pub fn cancel(&self) {
        self.cancel.stop(false);
    }
    pub fn pgid(&self) -> i32 {
        lock(&self.cancel.0).3
    }
}
impl BuildOutcome {
    pub fn has_output(&self) -> bool {
        self.status == BuildStatus::Success
            || (self.status == BuildStatus::Errors
                && self.pdf.is_some()
                && matches!(self.exit_code, Some(1 | 11 | 12)))
    }
    pub fn spawn_failed(error: &io::Error) -> Self {
        Self::empty(BuildStatus::SpawnFailed(error.to_string()))
    }
    pub fn cancelled() -> Self {
        Self::empty(BuildStatus::Cancelled)
    }
    fn empty(status: BuildStatus) -> Self {
        Self {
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
impl PdfStamp {
    pub fn of(pdf: &Path) -> Option<PdfStamp> {
        let meta = fs::metadata(pdf).ok()?;
        let modified = meta.modified().ok()?;
        (modified.duration_since(UNIX_EPOCH).ok()?.subsec_nanos() != 0).then_some(PdfStamp {
            len: meta.len(),
            modified,
        })
    }
}

impl Build {
    pub fn start(req: &BuildRequest) -> io::Result<Build> {
        Self::start_mode(req, false)
    }
    pub fn start_forced(req: &BuildRequest) -> io::Result<Build> {
        Self::start_mode(req, true)
    }
    fn start_mode(req: &BuildRequest, forced: bool) -> io::Result<Build> {
        if let Some(program) = req.rstex_program() {
            let (root_dir, stem) = root_parts(&req.root)?;
            let out_dir = prepare_output_dirs(req, &root_dir)?;
            let log_path = out_dir.join(file_name(stem, "rstex.log"));
            let seq = STDERR_SEQ.fetch_add(1, Ordering::Relaxed);
            let stderr_path = std::env::temp_dir()
                .join(format!("lemma-rstex-{}-{seq}.stderr", std::process::id()));
            let (args, env) = rstex::command_line(req, forced);
            let out = File::create(&log_path).map_or_else(|_| Stdio::null(), Stdio::from);
            let err = File::create(&stderr_path).map_or_else(|_| Stdio::null(), Stdio::from);
            let drv = Driver::Rstex {
                program: program.clone(),
                forced,
                log_path,
                stderr_path,
            };
            return Self::spawn(req, &program, &args, &env, &root_dir, out, err, drv);
        }
        let (mut args, env) = command_line(req);
        if forced {
            args.insert(args.len() - 1, "-g".into());
        }
        Self::launch(req, &args, env)
    }
    pub fn start_with(req: &BuildRequest, format: &Format) -> io::Result<Build> {
        let (mut args, mut env) = command_line(req);
        format.apply(&mut args, &mut env);
        let mut build = Self::launch(req, &args, env)?;
        build.preamble_log = Some(format.log().to_path_buf());
        Ok(build)
    }
    pub fn clean(req: &BuildRequest, started: impl FnOnce(Canceller)) -> io::Result<()> {
        if req.uses_rstex() {
            return rstex::clean_outputs(req);
        }
        let mut clean = Self::launch(req, &clean_command_line(req), Vec::new())?;
        started(clean.canceller());
        let (status, code, _) = clean.wait_for_exit();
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
            _ => Err(io::Error::other(code.map_or_else(
                || "latexmk -c was killed by a signal".into(),
                |c| format!("latexmk -c failed with exit code {c}"),
            ))),
        }
    }
    fn launch(
        req: &BuildRequest,
        args: &[OsString],
        env: Vec<(String, String)>,
    ) -> io::Result<Build> {
        let (root_dir, stem) = root_parts(&req.root)?;
        let out = root_dir
            .join(&req.outdir)
            .join(file_name(stem, "latexmk.log"));
        Self::launch_program(req, &req.latexmk, args, env, &out)
    }
    pub(crate) fn launch_program(
        req: &BuildRequest,
        program: &Path,
        args: &[OsString],
        env: Vec<(String, String)>,
        output: &Path,
    ) -> io::Result<Build> {
        let (root_dir, _) = root_parts(&req.root)?;
        let _ = prepare_output_dirs(req, &root_dir)?;
        let (out, err) = stdio_pair(File::create(output));
        Self::spawn(
            req,
            program,
            args,
            &env,
            &root_dir,
            out,
            err,
            Driver::Latexmk,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn spawn<K: AsRef<OsStr>, V: AsRef<OsStr>>(
        req: &BuildRequest,
        program: &Path,
        args: &[OsString],
        env: &[(K, V)],
        cwd: &Path,
        stdout: Stdio,
        stderr: Stdio,
        driver: Driver,
    ) -> io::Result<Build> {
        let started = Instant::now();
        let (child, group) = spawn_in_group(program, args, env, cwd, stdout, stderr)?;
        let group = Arc::new(group);
        let cancel = Arc::new(CancelState::with_group(&group));
        Ok(Build {
            child: Some(child),
            group,
            cancel,
            driver,
            started,
            req: req.clone(),
            preamble_log: None,
        })
    }
    pub fn canceller(&self) -> Canceller {
        Canceller {
            cancel: Arc::clone(&self.cancel),
        }
    }
    pub fn wait(mut self) -> BuildOutcome {
        match &self.driver {
            Driver::Latexmk => {
                let (s, c, e) = self.wait_for_exit();
                self.outcome(s, c, e, None, None)
            }
            Driver::Rstex { .. } => self.wait_rstex(),
        }
    }
    fn stopped_status(&self) -> Option<BuildStatus> {
        let s = lock(&self.cancel.0);
        if s.1
            || self
                .req
                .timeout
                .saturating_sub(self.started.elapsed())
                .is_zero()
        {
            Some(BuildStatus::TimedOut)
        } else if s.0 {
            Some(BuildStatus::Cancelled)
        } else {
            None
        }
    }
    fn attach_next(&mut self, child: Child, group: Group) {
        let group = Arc::new(group);
        self.cancel.attach(&group);
        (self.child, self.group) = (Some(child), group);
    }
    fn wait_rstex(mut self) -> BuildOutcome {
        let Driver::Rstex {
            program,
            forced,
            log_path,
            stderr_path,
        } = &self.driver
        else {
            unreachable!()
        };
        let (program, forced, log_path, stderr_path) = (
            program.clone(),
            *forced,
            log_path.clone(),
            stderr_path.clone(),
        );
        let root_dir = root_parts(&self.req.root).map_or_else(|_| PathBuf::from("."), |(d, _)| d);
        let out_dir = resolve(&root_dir, Path::new(&self.req.outdir));
        let (mut last_stderr, mut tool_diag, mut status, mut exit_code) =
            (String::new(), None, BuildStatus::Errors, None);
        'rounds: for round in 0..=rstex::MAX_TOOL_ROUNDS {
            let (s, code, _) = self.wait_for_exit();
            (status, exit_code) = (s, code);
            last_stderr = read_capped(&stderr_path, LATEXMK_OUTPUT_BYTES).unwrap_or_default();
            let _ = fs::remove_file(&stderr_path);
            if !last_stderr.is_empty() {
                append_log(&log_path, &last_stderr);
            }
            if matches!(status, BuildStatus::Cancelled | BuildStatus::TimedOut)
                || exit_code != Some(rstex::STATUS_TOOL)
            {
                break;
            }
            let tools = rstex::parse_tool_requests(&last_stderr);
            if tools.is_empty() || round == rstex::MAX_TOOL_ROUNDS {
                status = BuildStatus::Errors;
                break;
            }
            for req_tool in tools {
                match self.run_aux_tool(
                    req_tool.tool,
                    &req_tool.file,
                    &root_dir,
                    &out_dir,
                    &log_path,
                ) {
                    Ok(()) => {}
                    Err(Err(stop)) => {
                        (status, exit_code) = (stop, None);
                        break 'rounds;
                    }
                    Err(Ok((missing, code))) => {
                        let abs = std::path::absolute(&self.req.root)
                            .unwrap_or_else(|_| self.req.root.clone());
                        let tail = output_end(&log_path).and_then(|s| output_tail(&s));
                        tool_diag = Some(rstex::tool_failure(
                            norm(&abs),
                            req_tool.tool,
                            missing,
                            code,
                            tail,
                        ));
                        (status, exit_code) = (BuildStatus::Errors, code);
                        break 'rounds;
                    }
                }
            }
            if let Some(stop) = self.stopped_status() {
                (status, exit_code) = (stop, None);
                break;
            }
            let (args, env) = rstex::command_line(&self.req, forced);
            let out = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .map_or_else(|_| Stdio::null(), Stdio::from);
            let err = File::create(&stderr_path).map_or_else(|_| Stdio::null(), Stdio::from);
            match spawn_in_group(&program, &args, &env, &root_dir, out, err) {
                Ok((c, g)) => self.attach_next(c, g),
                Err(e) => return BuildOutcome::spawn_failed(&e),
            }
        }
        self.outcome(
            status,
            exit_code,
            self.started.elapsed(),
            Some(&last_stderr),
            tool_diag,
        )
    }
    fn run_aux_tool(
        &mut self,
        tool: AuxTool,
        file: &str,
        root_dir: &Path,
        out_dir: &Path,
        log_path: &Path,
    ) -> Result<(), Result<(bool, Option<i32>), BuildStatus>> {
        if let Some(stop) = self.stopped_status() {
            return Err(Err(stop));
        }
        let (prog, args, env) = rstex::tool_command(tool, file, root_dir, out_dir);
        append_log(
            log_path,
            &format!("\n--- running {} {file} ---\n", prog.to_string_lossy()),
        );
        let (out, err) = stdio_pair(OpenOptions::new().create(true).append(true).open(log_path));
        let (c, g) = spawn_in_group(Path::new(&prog), &args, &env, out_dir, out, err)
            .map_err(|e| Ok((e.kind() == io::ErrorKind::NotFound, None)))?;
        self.attach_next(c, g);
        let (s, code, _) = self.wait_for_exit();
        if matches!(s, BuildStatus::Cancelled | BuildStatus::TimedOut) {
            Err(Err(s))
        } else if tool.succeeded(code) {
            Ok(())
        } else {
            Err(Ok((false, code)))
        }
    }
    pub(crate) fn wait_for_exit(&mut self) -> (BuildStatus, Option<i32>, Duration) {
        let timeout = self.req.timeout.saturating_sub(self.started.elapsed());
        let ((done, finished), cancel) = (mpsc::channel::<()>(), Arc::clone(&self.cancel));
        let wd = thread::Builder::new()
            .name("lemma-build-timeout".into())
            .spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = finished.recv_timeout(timeout) {
                    cancel.stop(true);
                }
            });
        let exit = self.child.as_mut().and_then(|c| c.wait().ok());
        let elapsed = self.started.elapsed();
        drop(done);
        if let Ok(w) = wd {
            let _ = w.join();
        }
        let (cancelled, timed_out) = {
            let s = lock(&self.cancel.0);
            (self.group.stopped.load(Ordering::SeqCst) || s.0, s.1)
        };
        if cancelled {
            self.group.wait_until_gone(GROUP_EXIT_LIMIT);
        }
        self.group.mark_finished();
        lock(&self.cancel.0).2 = None;
        let code = exit.and_then(|s| s.code());
        let status = if timed_out {
            BuildStatus::TimedOut
        } else if cancelled {
            BuildStatus::Cancelled
        } else if code == Some(0) {
            BuildStatus::Success
        } else {
            BuildStatus::Errors
        };
        (status, code, elapsed)
    }
    fn outcome(
        &self,
        status: BuildStatus,
        exit_code: Option<i32>,
        elapsed: Duration,
        rstex_stderr: Option<&str>,
        tool_diag: Option<Diagnostic>,
    ) -> BuildOutcome {
        let abs = std::path::absolute(&self.req.root).unwrap_or_else(|_| self.req.root.clone());
        let root = norm(&abs);
        let (root_dir, stem) = root_parts(&root).map_or_else(
            |_| (PathBuf::new(), root.as_os_str().to_owned()),
            |(d, s)| (d, s.to_owned()),
        );
        let out_dir = resolve(&root_dir, Path::new(&self.req.outdir));
        let out_file = |ext| out_dir.join(file_name(&stem, ext));
        let mut report = read_capped(&out_file("log"), MAX_LOG_BYTES)
            .map(|log| parse_log(&log, &root_dir, &|p| root_dir.join(p).is_file()))
            .unwrap_or_default();
        if let Some(mut pre) = self
            .preamble_log
            .as_deref()
            .and_then(|p| cached_preamble_diagnostics(p, &root_dir))
        {
            pre.append(&mut report.diagnostics);
            report.diagnostics = pre;
        }
        if report.diagnostics.iter().any(|d| runaway_text(d).is_some()) {
            locate_runaways(
                &mut report,
                &project_sources(&out_file("fls"), &root, &root_dir, &out_dir),
            );
        }
        if uses_bibliography(&out_file("aux"), &out_file("fls"))
            && let Some(blg) = read_capped(&out_file("blg"), MAX_LOG_BYTES)
        {
            let mut diags = parse_blg(&blg, &[]);
            for d in &mut diags {
                if d.path.as_os_str().is_empty() {
                    d.path = root.clone();
                } else if d.path.is_relative() {
                    let p = resolve(&root_dir, &d.path);
                    if p.exists() {
                        d.path = p;
                    }
                }
            }
            report.diagnostics.extend(diags);
        }
        if status == BuildStatus::Errors
            && !report
                .diagnostics
                .iter()
                .any(|d| d.severity == Severity::Error)
        {
            let d = if let Some(d) = tool_diag {
                d
            } else if let Some(stderr) = rstex_stderr {
                let tail = output_end(&out_file("rstex.log")).and_then(|s| output_tail(&s));
                rstex::rstex_failure(root.clone(), exit_code, stderr, tail)
            } else {
                let end = output_end(&out_file("latexmk.log"));
                latexmk_failure(root.clone(), exit_code, end.as_deref().unwrap_or(""))
            };
            report.diagnostics.push(d);
        }
        let pdf = report
            .output
            .as_ref()
            .map(|(p, _)| p.with_extension("pdf"))
            .filter(|p| p.is_file());
        let pdf_stamp = pdf.as_deref().and_then(PdfStamp::of);
        let synctex = pdf
            .as_ref()
            .map(|p| p.with_extension("synctex.gz"))
            .filter(|p| p.is_file());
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

fn prepare_output_dirs(req: &BuildRequest, root_dir: &Path) -> io::Result<PathBuf> {
    let out_dir = root_dir.join(&req.outdir);
    fs::create_dir_all(&out_dir)?;
    for dir in &req.mirror_dirs {
        if dir
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        {
            fs::create_dir_all(out_dir.join(dir))?;
        }
    }
    Ok(out_dir)
}
fn spawn_in_group<K: AsRef<OsStr>, V: AsRef<OsStr>>(
    program: &Path,
    args: &[OsString],
    env: &[(K, V)],
    cwd: &Path,
    stdout: Stdio,
    stderr: Stdio,
) -> io::Result<(Child, Group)> {
    let mut cmd = lemma_core::process::command(program);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k.as_ref(), v.as_ref())))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    let err =
        |e: io::Error| io::Error::new(e.kind(), format!("cannot run {}: {e}", program.display()));
    #[cfg(unix)]
    {
        let child = cmd.process_group(0).spawn().map_err(err)?;
        let pgid = libc::pid_t::try_from(child.id())
            .map_err(|_| io::Error::other("child pid does not fit in pid_t"))?;
        Ok((child, Group::new(pgid)))
    }
    #[cfg(windows)]
    {
        let (child, job) = lemma_core::process::Job::spawn(&mut cmd).map_err(err)?;
        let pid = child.id();
        Ok((child, Group::new(pid, job)))
    }
}
fn stdio_pair(file: io::Result<File>) -> (Stdio, Stdio) {
    file.map_or((Stdio::null(), Stdio::null()), |f| {
        let err = f.try_clone().map_or_else(|_| Stdio::null(), Stdio::from);
        (Stdio::from(f), err)
    })
}
fn append_log(path: &Path, text: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(text.as_bytes());
    }
}
impl Drop for Build {
    fn drop(&mut self) {
        if let Driver::Rstex { stderr_path, .. } = &self.driver {
            let _ = fs::remove_file(stderr_path);
        }
        if lock(&self.group.state.0).0 {
            return;
        }
        self.cancel.stop(false);
        if let Some(mut child) = self.child.take() {
            let (group, cancel) = (Arc::clone(&self.group), Arc::clone(&self.cancel));
            let _ = thread::Builder::new()
                .name("lemma-build-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                    group.wait_until_gone(GROUP_EXIT_LIMIT);
                    group.mark_finished();
                    lock(&cancel.0).2 = None;
                });
        }
    }
}

pub(crate) fn root_parts(root: &Path) -> io::Result<(PathBuf, &OsStr)> {
    let stem = root.file_stem().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a file: {}", root.display()),
        )
    })?;
    let dir = root
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    Ok((dir, stem))
}
pub(crate) fn file_name(stem: &OsStr, ext: &str) -> PathBuf {
    let mut name = stem.to_os_string();
    name.push(".");
    name.push(ext);
    PathBuf::from(name)
}
pub(crate) fn read_capped(path: &Path, cap: u64) -> Option<String> {
    lemma_core::read_regular_prefix(path, cap)
}
fn uses_bibliography(aux: &Path, fls: &Path) -> bool {
    let ext = |p: &str, e: &str| Path::new(p).extension() == Some(OsStr::new(e));
    read_capped(aux, MAX_LOG_BYTES).is_some_and(|a| a.contains("\\bibdata{"))
        || read_capped(fls, MAX_LOG_BYTES).is_some_and(|f| {
            f.lines().any(|l| {
                l.strip_prefix("OUTPUT ").is_some_and(|p| ext(p, "bcf"))
                    || l.strip_prefix("INPUT ").is_some_and(|p| ext(p, "bbl"))
            })
        })
}
fn project_sources(
    fls: &Path,
    root: &Path,
    root_dir: &Path,
    out_dir: &Path,
) -> Vec<(PathBuf, String)> {
    let (out_holds, mut paths) = (root_dir.starts_with(out_dir), vec![root.to_path_buf()]);
    if let Some(fls) = read_capped(fls, MAX_LOG_BYTES) {
        let pwd = fls
            .lines()
            .find_map(|l| l.strip_prefix("PWD "))
            .map_or_else(|| root_dir.to_path_buf(), PathBuf::from);
        for input in fls.lines().filter_map(|l| l.strip_prefix("INPUT ")) {
            let path = resolve(&pwd, Path::new(input));
            let is_src = path
                .extension()
                .is_some_and(|e| ["tex", "sty", "cls", "ltx"].iter().any(|s| e == *s));
            if is_src
                && path.starts_with(root_dir)
                && (out_holds || !path.starts_with(out_dir))
                && !paths.contains(&path)
            {
                paths.push(path);
            }
        }
    }
    paths
        .into_iter()
        .filter_map(|p| Some((p.clone(), read_capped(&p, MAX_SOURCE_BYTES)?)))
        .collect()
}
fn output_end(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(
        file.metadata()
            .ok()?
            .len()
            .saturating_sub(LATEXMK_OUTPUT_BYTES),
    ))
    .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}
fn output_tail(output: &str) -> Option<String> {
    let said = output
        .rfind("Latexmk: Sometimes, the -f option")
        .map_or(output, |i| &output[..i]);
    let lines: Vec<_> = said
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty() && !l.trim_start().starts_with("---"))
        .collect();
    let tail = lines[lines.len().saturating_sub(LATEXMK_TAIL_LINES)..].join("\n");
    (!tail.is_empty()).then_some(tail)
}
fn missing_program(output: &str) -> Option<(&str, &str)> {
    output.lines().map(str::trim).find_map(|line| {
        let name = if let Some(q) = line.strip_prefix('\'') {
            q.split_once("' is not recognized as an internal or external command")?
                .0
        } else {
            let (shell, rest) = line
                .strip_suffix(": command not found")
                .or_else(|| line.strip_suffix(": not found"))?
                .split_once(": ")?;
            shell.ends_with("sh").then(|| rest.rsplit(": ").next())??
        };
        (!name.is_empty() && !name.contains(char::is_whitespace)).then_some((name, line))
    })
}
fn latexmk_failure(root: PathBuf, code: Option<i32>, output: &str) -> Diagnostic {
    let (msg, ctx) = match missing_program(output) {
        Some((p, line)) => (
            format!(
                "{p} was not found: install it with your TeX distribution (latexmk could not run it)"
            ),
            Some(line.into()),
        ),
        None => (
            code.map_or_else(
                || "latexmk was killed by a signal".into(),
                |c| format!("latexmk failed with exit code {c}"),
            ),
            output_tail(output),
        ),
    };
    diag(root, None, Severity::Error, msg, ctx, DiagSource::Tex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compiler, Engine, test_req};
    #[cfg(unix)]
    use std::process::Command;

    #[test]
    fn stamps_parts_missing_and_failures() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("main.pdf");
        assert_eq!(PdfStamp::of(&pdf), None);
        fs::write(&pdf, "%PDF-1.5 one").unwrap();
        let at = |ns| UNIX_EPOCH + Duration::new(1_800_000_000, ns);
        let touch = |ns| {
            File::options()
                .write(true)
                .open(&pdf)
                .unwrap()
                .set_modified(at(ns))
                .unwrap()
        };
        touch(250_000_000);
        let first = PdfStamp::of(&pdf).unwrap();
        assert_eq!(
            first,
            PdfStamp {
                len: 12,
                modified: at(250_000_000)
            }
        );
        touch(250_001_000);
        assert_ne!(PdfStamp::of(&pdf), Some(first));
        touch(0);
        assert!(PdfStamp::of(&pdf).is_none() && root_parts(Path::new("/")).is_err());
        assert_eq!(
            (
                root_parts(Path::new("main.tex")).unwrap(),
                file_name(OsStr::new("my.thesis"), "synctex.gz")
            ),
            (
                (PathBuf::from("."), OsStr::new("main")),
                PathBuf::from("my.thesis.synctex.gz")
            )
        );
        let mut req = test_req(
            dir.path().join("main.tex"),
            Engine::PdfLatex,
            Compiler::Latexmk,
        );
        (req.mirror_dirs, req.latexmk) = (
            vec!["chapters".into(), "../escape".into()],
            dir.path().join("no-such"),
        );
        let err = Build::start(&req).expect_err("must fail");
        assert!(
            err.kind() == io::ErrorKind::NotFound
                && dir.path().join(".build/chapters").is_dir()
                && !dir.path().join("escape").exists()
        );
        assert!(matches!(
            BuildOutcome::spawn_failed(&err).status,
            BuildStatus::SpawnFailed(_)
        ));
        assert_eq!(
            Build::clean(&req, |_| {}).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let log = dir.path().join("out.log");
        fs::write(
            &log,
            (1..=20)
                .map(|i| format!("line {i}\n\n"))
                .collect::<String>(),
        )
        .unwrap();
        assert_eq!(
            output_tail(&output_end(&log).unwrap()).as_deref(),
            Some("line 16\nline 17\nline 18\nline 19\nline 20")
        );
        for (line, prog) in [
            ("sh: line 1: biber: command not found", "biber"),
            ("sh: 1: lualatex: not found", "lualatex"),
            ("/bin/sh: 1: makeindex: not found", "makeindex"),
            (
                "'pdflatex' is not recognized as an internal or external command,",
                "pdflatex",
            ),
        ] {
            assert_eq!(
                missing_program(&format!("Run\n{line}\n")),
                Some((prog, line))
            );
        }
        assert!(
            latexmk_failure(
                "/p/main.tex".into(),
                Some(12),
                "sh: line 1: biber: command not found\n"
            )
            .message
            .starts_with("biber was not found:")
        );
        assert_eq!(
            latexmk_failure("/p/main.tex".into(), Some(12), "Latexmk: Errors\n").message,
            "latexmk failed with exit code 12"
        );
        assert_eq!(
            latexmk_failure("/p/main.tex".into(), None, "").message,
            "latexmk was killed by a signal"
        );
    }

    #[cfg(unix)]
    #[test]
    fn clean_and_sigkill_escalation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let (src, dst) = (
                dir.path().join(format!("{name}.src")),
                dir.path().join(name),
            );
            fs::write(&src, body).unwrap();
            assert!(
                Command::new("cp")
                    .args([&src, &dst])
                    .status()
                    .is_ok_and(|s| s.success())
            );
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
            dst
        };
        let mut req = test_req(
            dir.path().join("main.tex"),
            Engine::LuaLatex,
            Compiler::Latexmk,
        );
        req.latexmk = script(
            "fake-latexmk",
            "#!/bin/sh\npwd -P > args.txt\necho \"$*\" >> args.txt\n[ -f fail ] && exit 3\n[ -f slow ] && sleep 30\nexit 0\n",
        );
        Build::clean(&req, |_| {}).unwrap();
        let got: Vec<_> = fs::read_to_string(dir.path().join("args.txt"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            got,
            [
                fs::canonicalize(dir.path()).unwrap().to_str().unwrap(),
                "-lualatex -bibtex-cond1 -c -outdir=.build ./main.tex"
            ]
        );
        fs::write(dir.path().join("fail"), "").unwrap();
        assert_eq!(
            Build::clean(&req, |_| {}).unwrap_err().to_string(),
            "latexmk -c failed with exit code 3"
        );
        fs::remove_file(dir.path().join("fail")).unwrap();
        fs::write(dir.path().join("slow"), "").unwrap();
        assert_eq!(
            Build::clean(&req, |c| c.cancel()).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        let ready = dir.path().join("ready");
        let stubborn = script(
            "stubborn",
            &format!(
                "#!/bin/sh\ntrap '' TERM\necho ok > '{}'\nwhile true; do sleep 1; done\n",
                ready.display()
            ),
        );
        let build = Build::start(&BuildRequest {
            latexmk: stubborn,
            engine: Engine::PdfLatex,
            ..req
        })
        .unwrap();
        let (canceller, waiter) = (build.canceller(), thread::spawn(move || build.wait()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.is_file() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ready.is_file());
        let t0 = Instant::now();
        canceller.cancel();
        assert_eq!(waiter.join().unwrap().status, BuildStatus::Cancelled);
        assert!(
            t0.elapsed() >= KILL_GRACE.saturating_sub(Duration::from_millis(50))
                && t0.elapsed() < Duration::from_secs(3)
        );
    }
}
