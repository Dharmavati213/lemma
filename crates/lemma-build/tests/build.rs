//! End-to-end builds with the real latexmk, each in its own temporary directory. Every test
//! prints `SKIP` and passes when latexmk is not installed.
#![cfg_attr(not(unix), allow(unused_imports, dead_code))]

use lemma_build::{Build, BuildOutcome, BuildRequest, BuildStatus, Compiler, Engine, PdfStamp};
use lemma_core::Severity;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn have_latexmk() -> bool {
    let found = Command::new("latexmk")
        .arg("-v")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !found {
        eprintln!("SKIP: latexmk not found");
    }
    found
}

fn request(root: PathBuf, timeout: Duration) -> BuildRequest {
    BuildRequest {
        root,
        engine: Engine::PdfLatex,
        outdir: ".build".into(),
        mirror_dirs: Vec::new(),
        timeout,
        compiler: Compiler::Latexmk,
        rstex: PathBuf::from("rstex"),
        latexmk: PathBuf::from("latexmk"),
    }
}

fn find_rstex() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RSTEX") {
        let p = PathBuf::from(p);
        if let Some(found) = lemma_build::resolve_rstex(&p) {
            return Some(found);
        }
    }
    let found = lemma_build::resolve_rstex(Path::new("rstex"));
    if found.is_none() {
        eprintln!("SKIP: rstex not found");
    }
    found
}

fn rstex_request(root: PathBuf, rstex: PathBuf, timeout: Duration) -> BuildRequest {
    BuildRequest {
        root,
        engine: Engine::PdfLatex,
        outdir: ".build".into(),
        mirror_dirs: Vec::new(),
        timeout,
        compiler: Compiler::Rstex,
        rstex,
        latexmk: PathBuf::from("latexmk"),
    }
}

/// Writes `files` (relative path, contents) into a new temporary directory.
fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, text) in files {
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(path, text).expect("write source");
    }
    dir
}

fn build(req: &BuildRequest) -> BuildOutcome {
    Build::start(req).expect("start latexmk").wait()
}

fn errors(outcome: &BuildOutcome) -> Vec<String> {
    outcome
        .report
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| format!("{}:{:?} {}", d.path.display(), d.line, d.message))
        .collect()
}

/// The command names of the processes in group `pgid`, from /proc.
#[cfg(unix)]
fn group_members(pgid: i32) -> Vec<String> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut members = Vec::new();
    for entry in entries.flatten() {
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // "pid (comm) state ppid pgrp …"; comm may contain spaces and parentheses.
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let pgrp = stat[close + 1..].split_whitespace().nth(2);
        if pgrp.and_then(|g| g.parse::<i32>().ok()) == Some(pgid) {
            members.push(stat[open + 1..close].to_owned());
        }
    }
    members
}

/// Whether the process group no longer exists: kill(-pgid, 0) fails with ESRCH.
#[cfg(unix)]
fn group_gone(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    let result = unsafe { libc::kill(-pgid, 0) };
    result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(unix)]
fn wait_for(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    done()
}

#[cfg(unix)]
const INFINITE_LOOP: &str =
    "\\documentclass{article}\n\\begin{document}\nx\\loop\\iftrue\\repeat\n\\end{document}\n";

/// Waits until pdflatex runs inside the build's group, so cancelling really has an orphan to
/// leave behind if only latexmk were signalled.
#[cfg(unix)]
fn wait_for_tex(pgid: i32) {
    let running = wait_for(Duration::from_secs(60), || {
        group_members(pgid)
            .iter()
            .any(|c| c == "pdflatex" || c == "pdftex")
    });
    assert!(
        running,
        "pdflatex never started in group {pgid}: {:?}",
        group_members(pgid)
    );
}

#[test]
fn proj_builds_with_pdf_and_synctex() {
    if !have_latexmk() {
        return;
    }
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/proj");
    let files: Vec<(&str, String)> = ["main.tex", "refs.bib", "chapters/yoneda.tex"]
        .iter()
        .map(|f| (*f, fs::read_to_string(fixture.join(f)).expect("fixture")))
        .collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(f, t)| (*f, t.as_str())).collect();
    let dir = project(&files);
    let root = lemma_core::canonicalize(dir.path())
        .expect("canonical")
        .join("main.tex");
    let outcome = build(&request(root.clone(), Duration::from_secs(180)));

    assert_eq!(outcome.status, BuildStatus::Success, "{:?}", outcome.report);
    assert_eq!(outcome.exit_code, Some(0));
    let out = root.with_file_name(".build");
    assert_eq!(outcome.pdf.as_deref(), Some(out.join("main.pdf").as_path()));
    assert_eq!(
        outcome.synctex.as_deref(),
        Some(out.join("main.synctex.gz").as_path())
    );
    assert_eq!(outcome.report.output, Some((out.join("main.pdf"), 5)));
    assert!(errors(&outcome).is_empty(), "{:?}", errors(&outcome));
    // The real file-system check attributes the class warning to the root file.
    assert!(
        outcome
            .report
            .diagnostics
            .iter()
            .any(|d| d.path == root && d.line == Some(32))
    );
    assert!(out.join("main.latexmk.log").is_file());
    assert!(!outcome.report.fatal);
}

#[test]
fn an_up_to_date_build_reports_the_stamp_of_the_pdf_before() {
    if !have_latexmk() {
        return;
    }
    let text = |body: &str| {
        format!("\\documentclass{{article}}\n\\begin{{document}}\n{body}\n\\end{{document}}\n")
    };
    let dir = project(&[("main.tex", &text("Hello."))]);
    let req = request(dir.path().join("main.tex"), Duration::from_secs(120));
    let first = build(&req);
    assert_eq!(first.status, BuildStatus::Success, "{:?}", errors(&first));
    let stamp = first.pdf_stamp.expect("a stamp of the PDF");
    assert_eq!(first.pdf.as_deref().and_then(PdfStamp::of), Some(stamp));

    // Nothing changed: latexmk runs no TeX, and the log it leaves still says "Output written".
    let second = build(&req);
    assert_eq!(second.status, BuildStatus::Success);
    assert_eq!(second.pdf, first.pdf);
    assert_eq!(second.pdf_stamp, Some(stamp));

    // A changed source writes a new PDF.
    fs::write(dir.path().join("main.tex"), text("Hello again.")).unwrap();
    let third = build(&req);
    assert_eq!(third.status, BuildStatus::Success);
    assert!(third.pdf_stamp.is_some_and(|s| s != stamp), "{third:?}");
}

#[test]
fn include_needs_and_gets_mirror_dirs() {
    if !have_latexmk() {
        return;
    }
    let files = [
        (
            "main.tex",
            "\\documentclass{article}\n\\begin{document}\n\\include{chapters/intro}\n\\end{document}\n",
        ),
        ("chapters/intro.tex", "Hello from an included chapter.\n"),
    ];
    let dir = project(&files);
    let mut req = request(dir.path().join("main.tex"), Duration::from_secs(120));
    req.mirror_dirs = vec![PathBuf::from("chapters")];
    let outcome = build(&req);
    assert_eq!(
        outcome.status,
        BuildStatus::Success,
        "{:?}",
        errors(&outcome)
    );
    assert!(dir.path().join(".build/chapters/intro.aux").is_file());
    assert!(outcome.pdf.is_some());

    // Without the mirror directory TeX cannot write chapters/intro.aux into .build (§6).
    let bare = project(&files);
    let outcome = build(&request(
        bare.path().join("main.tex"),
        Duration::from_secs(120),
    ));
    assert_eq!(outcome.status, BuildStatus::Errors);
    let errors = errors(&outcome);
    assert!(
        errors.iter().any(|e| e.contains("can't write on file")),
        "{errors:?}"
    );
}

/// Clean Build Files and Rebuild: `latexmk -c` removes what the build generated and keeps the
/// PDF, the SyncTeX file and the sources, also when the output directory holds the sources.
#[test]
fn clean_removes_generated_files_and_keeps_the_pdf_and_sources() {
    if !have_latexmk() {
        return;
    }
    let main = "\\documentclass{article}\n\\begin{document}\n\\tableofcontents\n\
                \\section{A}\\label{a}\nSee \\ref{a}.\n\\end{document}\n";
    for outdir in [".build", "."] {
        let dir = project(&[("main.tex", main), ("notes.txt", "keep me\n")]);
        let mut req = request(dir.path().join("main.tex"), Duration::from_secs(120));
        req.outdir = outdir.into();
        let outcome = build(&req);
        assert_eq!(outcome.status, BuildStatus::Success, "{outdir}");
        let out = dir.path().join(outdir);
        let generated = ["aux", "toc", "fls", "log", "fdb_latexmk"];
        for ext in generated {
            assert!(out.join(format!("main.{ext}")).is_file(), "{outdir}: {ext}");
        }

        Build::clean(&req, |_| {}).expect("latexmk -c");
        for ext in generated {
            assert!(!out.join(format!("main.{ext}")).exists(), "{outdir}: {ext}");
        }
        for kept in ["main.pdf", "main.synctex.gz"] {
            assert!(out.join(kept).is_file(), "{outdir}: {kept}");
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("main.tex")).unwrap(),
            main
        );
        assert!(dir.path().join("notes.txt").is_file());

        // The next build starts from the sources.
        let outcome = build(&req);
        assert_eq!(outcome.status, BuildStatus::Success, "{outdir}");
        assert!(out.join("main.aux").is_file());
    }
}

/// A stale `.bbl` (here biblatex's, after a switch to BibTeX) fails every build until it is
/// deleted, and the clean-up deletes it from `.build`. A `.bbl` that is a source (arXiv: next to
/// `main.tex`, without the `.bib`) stays, also when the output directory is the root's.
#[test]
fn clean_removes_a_stale_bbl_but_not_a_source_one() {
    if !have_latexmk() {
        return;
    }
    let main = "\\documentclass{article}\n\\begin{document}\nSee \\cite{k}.\n\
                \\bibliographystyle{plain}\n\\bibliography{refs}\n\\end{document}\n";
    let bib = "@article{k, author = {A. B}, title = {T}, journal = {J}, year = {2020}}\n";
    let dir = project(&[("main.tex", main), ("refs.bib", bib)]);
    let req = request(dir.path().join("main.tex"), Duration::from_secs(120));
    assert_eq!(build(&req).status, BuildStatus::Success);
    let bbl = dir.path().join(".build/main.bbl");
    assert!(bbl.is_file());
    fs::write(
        &bbl,
        "\\refsection{0}\n\\datalist[entry]{nty/global//global/global}\n\\endrefsection\n",
    )
    .unwrap();
    assert_eq!(build(&req).status, BuildStatus::Errors);
    Build::clean(&req, |_| {}).expect("latexmk -c");
    assert!(!bbl.exists());
    let outcome = build(&req);
    assert_eq!(
        outcome.status,
        BuildStatus::Success,
        "{:?}",
        errors(&outcome)
    );

    let source_bbl = "\\begin{thebibliography}{1}\n\\bibitem{k} A. B. T. 2020.\n\
                      \\end{thebibliography}\n";
    for outdir in [".build", "."] {
        let dir = project(&[("main.tex", main), ("main.bbl", source_bbl)]);
        let mut req = request(dir.path().join("main.tex"), Duration::from_secs(120));
        req.outdir = outdir.into();
        let kept = || fs::read_to_string(dir.path().join("main.bbl")).ok();
        Build::clean(&req, |_| {}).expect("latexmk -c before any build");
        assert_eq!(kept().as_deref(), Some(source_bbl), "{outdir}: never built");
        let outcome = build(&req);
        assert_eq!(outcome.status, BuildStatus::Success, "{outdir}");
        Build::clean(&req, |_| {}).expect("latexmk -c");
        assert_eq!(kept().as_deref(), Some(source_bbl), "{outdir}: built");
    }
}

#[test]
fn errors_are_parsed_and_the_pdf_is_still_reported() {
    if !have_latexmk() {
        return;
    }
    let dir = project(&[(
        "main.tex",
        "\\documentclass{article}\n\\begin{document}\nThis is \\undefinedmacro here.\n\\end{document}\n",
    )]);
    let root = dir.path().join("main.tex");
    let outcome = build(&request(root, Duration::from_secs(120)));
    assert_eq!(outcome.status, BuildStatus::Errors);
    assert_eq!(outcome.exit_code, Some(12));
    let error = outcome
        .report
        .diagnostics
        .iter()
        .find(|d| d.severity == Severity::Error)
        .expect("an error");
    assert!(error.path.ends_with("main.tex"), "{}", error.path.display());
    assert_eq!(
        (error.line, error.message.as_str()),
        (Some(3), "Undefined control sequence.")
    );
    assert_eq!(
        error.context.as_deref(),
        Some("This is \\undefinedmacro <HERE> here.")
    );
    // nonstopmode still writes the PDF, and the app reloads it.
    assert!(outcome.pdf.is_some());
}

/// A program latexmk cannot run (here a biber that is not installed, named by the project's
/// latexmkrc) is the build's error, by name: latexmk fails with no TeX error, and its own output
/// ends with advice that says nothing about what failed.
#[test]
fn a_program_latexmk_cannot_run_is_named() {
    if !have_latexmk() {
        return;
    }
    let biblatex = Command::new("kpsewhich")
        .arg("biblatex.sty")
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());
    if !biblatex {
        eprintln!("SKIP: biblatex not found");
        return;
    }
    let dir = project(&[
        (
            "main.tex",
            "\\documentclass{article}\n\\usepackage{biblatex}\n\\addbibresource{refs.bib}\n\
             \\begin{document}\nSee \\cite{a}.\n\\printbibliography\n\\end{document}\n",
        ),
        ("refs.bib", "@book{a, title={T}, author={A}, year={2000}}\n"),
        ("latexmkrc", "$biber = 'lemma-no-such-biber %O %S';\n"),
    ]);
    let outcome = build(&request(
        dir.path().join("main.tex"),
        Duration::from_secs(120),
    ));
    assert_eq!(outcome.status, BuildStatus::Errors);
    let errors = errors(&outcome);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert!(
        errors[0].ends_with(
            " lemma-no-such-biber was not found: install it with your TeX distribution \
             (latexmk could not run it)"
        ),
        "{errors:#?}"
    );
    let context = outcome
        .report
        .diagnostics
        .iter()
        .find(|d| d.severity == Severity::Error)
        .and_then(|d| d.context.clone())
        .unwrap_or_default();
    assert!(context.contains("lemma-no-such-biber"), "{context}");
}

#[test]
fn runaway_argument_is_located_in_an_input_file() {
    if !have_latexmk() {
        return;
    }
    let dir = project(&[
        (
            "main.tex",
            "\\documentclass{article}\n\\begin{document}\nIntro.\n\\input{sec}\n\\end{document}\n",
        ),
        (
            "sec.tex",
            "Some text.\nMore \\emph{unclosed text that runs on\nuntil the file ends.\n",
        ),
    ]);
    let outcome = build(&request(
        dir.path().join("main.tex"),
        Duration::from_secs(120),
    ));
    assert_eq!(outcome.status, BuildStatus::Errors);
    let runaway = outcome
        .report
        .diagnostics
        .iter()
        .find(|d| {
            d.context
                .as_deref()
                .is_some_and(|c| c.starts_with("Runaway argument?"))
        })
        .unwrap_or_else(|| panic!("no runaway error: {:?}", outcome.report.diagnostics));
    assert!(
        runaway.path.ends_with("sec.tex"),
        "{}",
        runaway.path.display()
    );
    assert_eq!(runaway.line, Some(2));
}

#[test]
#[cfg(unix)]
fn cancel_kills_the_whole_process_group() {
    if !have_latexmk() {
        return;
    }
    let dir = project(&[("main.tex", INFINITE_LOOP)]);
    let build = Build::start(&request(
        dir.path().join("main.tex"),
        Duration::from_secs(120),
    ))
    .expect("start latexmk");
    let canceller = build.canceller();
    let pgid = canceller.pgid();
    let waiter = thread::spawn(move || build.wait());
    wait_for_tex(pgid);

    let cancelled_at = Instant::now();
    canceller.cancel();
    canceller.cancel(); // idempotent
    let outcome = waiter.join().expect("wait thread");
    assert_eq!(outcome.status, BuildStatus::Cancelled);
    let gone = wait_for(
        Duration::from_secs(1).saturating_sub(cancelled_at.elapsed()),
        || group_gone(pgid),
    );
    assert!(gone, "group {pgid} still alive: {:?}", group_members(pgid));
    assert!(cancelled_at.elapsed() < Duration::from_secs(1));
    assert!(
        group_members(pgid).is_empty(),
        "orphans: {:?}",
        group_members(pgid)
    );
    // Cancelling a finished build does nothing.
    canceller.cancel();
}

#[test]
#[cfg(unix)]
fn timeout_stops_the_build() {
    if !have_latexmk() {
        return;
    }
    let dir = project(&[("main.tex", INFINITE_LOOP)]);
    let build = Build::start(&request(
        dir.path().join("main.tex"),
        Duration::from_secs(2),
    ))
    .expect("start latexmk");
    let pgid = build.canceller().pgid();
    let outcome = build.wait();
    assert_eq!(outcome.status, BuildStatus::TimedOut);
    assert!(
        outcome.elapsed >= Duration::from_secs(2) && outcome.elapsed < Duration::from_secs(4),
        "{:?}",
        outcome.elapsed
    );
    assert!(wait_for(Duration::from_secs(1), || group_gone(pgid)));
}

#[test]
#[cfg(unix)]
fn dropping_a_build_stops_it() {
    if !have_latexmk() {
        return;
    }
    let dir = project(&[("main.tex", INFINITE_LOOP)]);
    let build = Build::start(&request(
        dir.path().join("main.tex"),
        Duration::from_secs(120),
    ))
    .expect("start latexmk");
    let pgid = build.canceller().pgid();
    wait_for_tex(pgid);
    drop(build);
    assert!(
        wait_for(Duration::from_secs(2), || group_gone(pgid)),
        "{:?}",
        group_members(pgid)
    );
}

fn have_mylatexformat() -> bool {
    let found = Command::new("kpsewhich")
        .arg("mylatexformat.ltx")
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());
    if !found {
        eprintln!("SKIP: mylatexformat.ltx not found");
    }
    found
}

/// The precompiled preamble: none at first (the build runs without it), then dumped, then used
/// by the next build of an edited body, with the same pages and the preamble's warnings; stale
/// again after a preamble edit; refused for a preamble that opens files; and given up when
/// pdflatex cannot load it.
#[cfg(unix)]
#[test]
fn a_precompiled_preamble_is_dumped_used_and_renewed() {
    use lemma_build::preamble::{Preamble, dump_preamble, format_failed, give_up, preamble_for};
    if !have_latexmk() || !have_mylatexformat() {
        return;
    }
    let text = |preamble: &str, body: &str| {
        format!(
            "\\documentclass{{article}}\n\\usepackage{{amsmath}}\n{preamble}\n\
             \\begin{{document}}\n{body}\n\\end{{document}}\n"
        )
    };
    let warning = "\\PackageWarningNoLine{mine}{from the preamble}";
    let dir = project(&[("main.tex", &text(warning, "Hello $a^2$."))]);
    let root = dir.path().join("main.tex");
    let req = request(root.clone(), Duration::from_secs(120));
    assert!(matches!(preamble_for(&req), Preamble::Stale));
    let first = build(&req);
    assert_eq!(first.status, BuildStatus::Success, "{:?}", errors(&first));
    assert!(dump_preamble(&req).expect("dump"), "a usable format");
    let Preamble::Current(format) = preamble_for(&req) else {
        panic!("the format is current after the dump");
    };
    // Nothing to do while it is current.
    assert!(!dump_preamble(&req).expect("no dump"));

    // An edit of the body is built with the format.
    fs::write(&root, text(warning, "Hello again, $\\sum_i a_i$.")).unwrap();
    let second = Build::start_with(&req, &format).expect("start").wait();
    assert_eq!(second.status, BuildStatus::Success, "{:?}", errors(&second));
    assert!(!format_failed(&req));
    let log = fs::read_to_string(dir.path().join(".build/main.log")).unwrap();
    assert!(
        log.lines()
            .next()
            .is_some_and(|l| l.contains("format=main ")),
        "{}",
        log.lines().next().unwrap_or_default()
    );
    assert_eq!(second.report.output.as_ref().map(|o| o.1), Some(1));
    assert!(
        second
            .report
            .diagnostics
            .iter()
            .any(|d| d.message.contains("from the preamble")),
        "the preamble's warning is kept: {:#?}",
        second.report.diagnostics
    );
    let warnings = |o: &BuildOutcome| {
        o.report
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .count()
    };
    assert_eq!(
        warnings(&second),
        warnings(&first),
        "{:#?}",
        second.report.diagnostics
    );

    // A preamble edit makes it stale.
    fs::write(&root, text("\\newcommand\\x{y}", "Hello.")).unwrap();
    assert!(matches!(preamble_for(&req), Preamble::Stale));
    assert!(dump_preamble(&req).expect("dump"));
    let Preamble::Current(format) = preamble_for(&req) else {
        panic!("current again");
    };

    // A format pdflatex cannot load: the build says so, and the format is given up.
    fs::write(format.log().with_extension("fmt"), "not a format").unwrap();
    fs::write(&root, text("\\newcommand\\x{y}", "Hello there.")).unwrap();
    let broken = Build::start_with(&req, &format).expect("start").wait();
    assert_ne!(broken.status, BuildStatus::Success);
    assert!(format_failed(&req));
    give_up(&req);
    assert!(matches!(preamble_for(&req), Preamble::Unsupported));
    let plain = Build::start_forced(&req).expect("start").wait();
    assert_eq!(plain.status, BuildStatus::Success, "{:?}", errors(&plain));
    assert!(!format_failed(&req));

    // Clean Build Files and Rebuild removes it.
    lemma_build::preamble::clear_preamble(&req);
    assert!(!dir.path().join(".build/.lemma-preamble/main").exists());

    // A preamble that opens a file cannot be dumped.
    fs::write(&root, text("\\makeindex", "Hello.")).unwrap();
    assert!(matches!(preamble_for(&req), Preamble::Unsupported));
    assert!(!dump_preamble(&req).expect("no dump"));
}

/// A preamble that writes a file and then loads it (with expl3 here: the dump defers `\openout`,
/// and `filecontents` fails in it, but not `\iow_open:Nn`): the dump finds the file in its own
/// output directory, so it is recorded as failed, once. It is not dumped again after every
/// build, although the dump itself wrote that file while it ran.
#[cfg(unix)]
#[test]
fn a_preamble_that_loads_a_file_it_wrote_is_not_dumped_again() {
    use lemma_build::preamble::{Preamble, dump_preamble, preamble_for};
    if !have_latexmk() || !have_mylatexformat() {
        return;
    }
    let text = "\\documentclass{article}\n\\ExplSyntaxOn\n\\iow_new:N \\g_my_iow\n\
                \\iow_open:Nn \\g_my_iow {mystyle.sty}\n\
                \\iow_now:Nn \\g_my_iow {\\newcommand\\mine{Mine}}\n\
                \\iow_close:N \\g_my_iow\n\\ExplSyntaxOff\n\\usepackage{mystyle}\n\
                \\begin{document}\n\\mine\n\\end{document}\n";
    let dir = project(&[("main.tex", text)]);
    let req = request(dir.path().join("main.tex"), Duration::from_secs(120));
    let first = build(&req);
    assert_eq!(first.status, BuildStatus::Success, "{:?}", errors(&first));
    assert!(matches!(preamble_for(&req), Preamble::Stale));
    assert!(!dump_preamble(&req).expect("dump"), "no usable format");
    assert!(
        dir.path()
            .join(".build/.lemma-preamble/main/mystyle.sty")
            .is_file(),
        "the dump wrote the file it loads"
    );
    assert!(
        matches!(preamble_for(&req), Preamble::Unsupported),
        "the failed dump is recorded"
    );
}

// ============================================================================= M1 regressions

const SIMPLE_DOC: &str = "\\documentclass{article}\n\\begin{document}\nHello.\n\\end{document}\n";

fn default_request(root: PathBuf) -> BuildRequest {
    request(root, Duration::from_secs(120))
}

// ----- B1: the root's file name reaches latexmk as an option -----

/// `command_line` passes the root's bare file name last. latexmk parses every argument that
/// starts with `-` as an option, so a root named `-notes.tex` is never compiled, and a name such
/// as `-pdflatex=<cmd>.tex` sets the command latexmk runs.
#[test]
fn regress_root_file_name_is_never_a_latexmk_option() {
    for name in ["-notes.tex", "-pdflatex=touch INJECTED;true.tex"] {
        let (args, _) = lemma_build::command_line(&default_request(PathBuf::from("/p").join(name)));
        let last = args.last().expect("an argument").to_string_lossy();
        assert!(
            !last.starts_with('-'),
            "the root {name:?} is passed as {last:?}, which latexmk parses as an option: {args:?}"
        );
    }
}

/// End to end: a project whose main document is `-notes.tex` builds.
#[test]
fn regress_root_with_leading_dash_builds() {
    if !have_latexmk() {
        return;
    }
    let dir = project(&[("-notes.tex", SIMPLE_DOC)]);
    let outcome = build(&default_request(dir.path().join("-notes.tex")));
    let tail = fs::read_to_string(dir.path().join(".build/-notes.latexmk.log")).unwrap_or_default();
    assert_eq!(
        outcome.status,
        BuildStatus::Success,
        "latexmk output:\n{tail}"
    );
    assert!(outcome.pdf.is_some(), "no PDF; latexmk output:\n{tail}");
}

/// End to end: a root file name in the form of a value-taking latexmk option runs a command.
#[test]
fn regress_root_file_name_cannot_inject_a_command() {
    if !have_latexmk() {
        return;
    }
    let name = "-pdflatex=touch INJECTED;true.tex";
    let dir = project(&[(name, SIMPLE_DOC)]);
    let _ = build(&default_request(dir.path().join(name)));
    assert!(
        !dir.path().join("INJECTED").exists(),
        "latexmk ran `touch INJECTED` taken from the root's file name"
    );
}

// ----- B5: outdir = "." makes every source count as generated -----

/// With `outdir = "."` the output directory is the root's directory, so `project_sources` drops
/// every source but the root, and a runaway argument in an `\input` file is no longer located.
#[test]
fn regress_outdir_dot_still_locates_runaways_in_input_files() {
    if !have_latexmk() {
        return;
    }
    let dir = project(&[
        (
            "main.tex",
            "\\documentclass{article}\n\\begin{document}\nIntro.\n\\input{sec}\n\\end{document}\n",
        ),
        (
            "sec.tex",
            "Some text.\nMore \\emph{unclosed text that runs on\nuntil the file ends.\n",
        ),
    ]);
    let mut req = default_request(dir.path().join("main.tex"));
    req.outdir = ".".into();
    let outcome = build(&req);
    assert_eq!(outcome.status, BuildStatus::Errors);
    let runaway = outcome
        .report
        .diagnostics
        .iter()
        .find(|d| {
            d.context
                .as_deref()
                .is_some_and(|c| c.starts_with("Runaway argument?"))
        })
        .unwrap_or_else(|| panic!("no runaway error: {:?}", outcome.report.diagnostics));
    assert!(
        runaway.path.ends_with("sec.tex") && runaway.line == Some(2),
        "the runaway in sec.tex:2 was reported at {}:{:?}",
        runaway.path.display(),
        runaway.line
    );
}

// ----- B8: a stale .blg is parsed after every later build -----

#[test]
fn regress_stale_blg_is_not_reported_after_the_bibliography_is_removed() {
    if !have_latexmk() {
        return;
    }
    let with_bib = "\\documentclass{article}\n\\begin{document}\nSee \\cite{missing}.\n\
                    \\bibliographystyle{plain}\n\\bibliography{refs}\n\\end{document}\n";
    let dir = project(&[
        ("main.tex", with_bib),
        (
            "refs.bib",
            "@book{other, author = {A. Author}, title = {T}, publisher = {P}, year = {2000}}\n",
        ),
    ]);
    let root = dir.path().join("main.tex");
    let first = build(&default_request(root.clone()));
    let bibtex = |o: &BuildOutcome| -> Vec<String> {
        o.report
            .diagnostics
            .iter()
            .filter(|d| d.source == lemma_core::DiagSource::Bibtex)
            .map(|d| format!("{:?} {}", d.severity, d.message))
            .collect()
    };
    assert!(
        !bibtex(&first).is_empty(),
        "precondition: the first build has BibTeX warnings: {:?}",
        first.report.diagnostics
    );

    // The citation and the bibliography are gone: BibTeX no longer runs.
    fs::write(&root, SIMPLE_DOC).expect("rewrite main.tex");
    let second = build(&default_request(root));
    assert_eq!(second.status, BuildStatus::Success, "{:?}", second.report);
    assert!(
        bibtex(&second).is_empty(),
        "the second build (no bibliography) still reports the old .blg: {:?}",
        bibtex(&second)
    );
}

// ----- B15: unbounded reads during root detection -----

/// Runs `f` on a thread; `None` if it has not returned after `limit`.
#[cfg(unix)]
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit).ok()
}

/// Opens `fifo` for writing without blocking and closes it, so a reader blocked in `open`
/// sees end of file.
#[cfg(unix)]
fn release_fifo(fifo: &Path) {
    use std::os::unix::fs::OpenOptionsExt;
    let _ = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo);
}

#[cfg(unix)]
fn mkfifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("no NUL");
    // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
    let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo {}", path.display());
}

/// The `.fls` rule reads every `*.fls` in the file's directory and three ancestors with an
/// unbounded `read_to_string` and no regular-file check. A FIFO named `*.fls` blocks root
/// detection forever (a symlink to /dev/zero exhausts memory instead, see the next test).
#[test]
#[cfg(unix)]
fn regress_fifo_fls_does_not_block_root_detection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = lemma_core::canonicalize(dir.path()).expect("canonical");
    let file = d.join("chapter.tex");
    fs::write(&file, "\\section{A}\n").expect("write");
    let fifo = d.join("old.fls");
    mkfifo(&fifo);
    let target = file.clone();
    let result = within(Duration::from_secs(10), move || {
        lemma_build::detect_root(
            &target,
            "\\section{A}\n",
            &lemma_syntax::ProjectIndex::default(),
            None,
        )
    });
    // Unblock the detection thread whatever happened.
    release_fifo(&fifo);
    let guess = result.expect("detect_root blocked for 10 s reading the FIFO old.fls");
    assert_eq!(guess.source, lemma_build::RootSource::Unknown);
}

/// A symlink named `*.fls` pointing at /dev/zero: `read_to_string` reads NUL bytes (valid UTF-8)
/// without any bound. The detection runs in a child process whose address space is capped at
/// 2 GiB (so the test cannot exhaust the machine's memory); std then reports the failed
/// allocation as an error, which `fls_root` skips, so the child survives. Its peak RSS shows
/// how much was read: a bounded read stays far below 256 MiB.
#[test]
#[cfg(unix)]
fn regress_dev_zero_fls_does_not_exhaust_memory() {
    if let Some(dir) = std::env::var_os("LEMMA_REGRESS_DEV_ZERO_CHILD") {
        let file = PathBuf::from(dir).join("chapter.tex");
        let guess = lemma_build::detect_root(
            &file,
            "\\section{A}\n",
            &lemma_syntax::ProjectIndex::default(),
            None,
        );
        assert_eq!(guess.source, lemma_build::RootSource::Unknown);
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let d = lemma_core::canonicalize(dir.path()).expect("canonical");
    fs::write(d.join("chapter.tex"), "\\section{A}\n").expect("write");
    std::os::unix::fs::symlink("/dev/zero", d.join("zero.fls")).expect("symlink");
    let exe = std::env::current_exe().expect("test binary");
    let child = {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new(exe);
        cmd.args([
            "--exact",
            "regress_dev_zero_fls_does_not_exhaust_memory",
            "--test-threads=1",
        ])
        .env("LEMMA_REGRESS_DEV_ZERO_CHILD", &d)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        // SAFETY: setrlimit is async-signal-safe and touches no memory of the parent.
        unsafe {
            cmd.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: 2 << 30,
                    rlim_max: 2 << 30,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().expect("spawn the child test")
    };
    let pid = libc::pid_t::try_from(child.id()).expect("pid");
    let start = Instant::now();
    // SAFETY: plain C structs, zero-initialised, filled in by wait4.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let mut status = 0;
    loop {
        // SAFETY: `status` and `usage` are valid for writes; `pid` is our child.
        let reaped = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut usage) };
        if reaped == pid {
            break;
        }
        if start.elapsed() > Duration::from_secs(60) {
            // SAFETY: signalling our own child.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            panic!("root detection ran for 60 s reading /dev/zero");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let peak_mib = usage.ru_maxrss / 1024;
    assert!(
        peak_mib < 256,
        "root detection with zero.fls -> /dev/zero peaked at {peak_mib} MiB RSS (address space \
         capped at 2 GiB; exit status {status:#x})"
    );
}

// ----- B18: a .bib file never finds the document that uses it -----

#[test]
fn regress_bib_file_finds_the_document_that_uses_it() {
    use lemma_syntax::{ProjectIndex, index_file};
    use std::sync::Arc;

    let mut idx = ProjectIndex::default();
    let bibtex_doc = "\\documentclass{article}\n\\begin{document}\nSee \\cite{knuth}.\n\
                      \\bibliographystyle{plain}\n\\bibliography{refs}\n\\end{document}\n";
    let biblatex_doc = "\\documentclass{article}\n\\usepackage{biblatex}\n\
                        \\addbibresource{lit.bib}\n\\begin{document}\nSee \\cite{knuth}.\n\
                        \\printbibliography\n\\end{document}\n";
    idx.update_file(
        PathBuf::from("/p/main.tex"),
        Arc::new(index_file(bibtex_doc)),
    );
    idx.update_file(
        PathBuf::from("/q/thesis.tex"),
        Arc::new(index_file(biblatex_doc)),
    );
    let bib = "@book{knuth, author = {D. Knuth}, title = {TAOCP}, year = {1968}}\n";
    for (file, root) in [
        ("/p/refs.bib", "/p/main.tex"),
        ("/q/lit.bib", "/q/thesis.tex"),
    ] {
        let guess = lemma_build::detect_root(Path::new(file), bib, &idx, None);
        assert_eq!(
            guess.root.as_deref(),
            Some(Path::new(root)),
            "{file} is the bibliography of {root}: {guess:?}"
        );
    }
}

// ============================================================================= rsT (rstex)

#[test]
fn rstex_proj_builds_with_biber_tikzcd_and_synctex() {
    let Some(rstex) = find_rstex() else {
        return;
    };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/proj");
    let files: Vec<(&str, String)> = ["main.tex", "refs.bib", "chapters/yoneda.tex"]
        .iter()
        .map(|f| (*f, fs::read_to_string(fixture.join(f)).expect("fixture")))
        .collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(f, t)| (*f, t.as_str())).collect();
    let dir = project(&files);
    let root = lemma_core::canonicalize(dir.path())
        .expect("canonical")
        .join("main.tex");
    let mut req = rstex_request(root.clone(), rstex, Duration::from_secs(180));
    req.mirror_dirs = vec![PathBuf::from("chapters")];
    let outcome = build(&req);

    assert_eq!(outcome.status, BuildStatus::Success, "{:?}", outcome.report);
    assert_eq!(outcome.exit_code, Some(0));
    assert!(outcome.has_output());
    let out = root.with_file_name(".build");
    assert_eq!(outcome.pdf.as_deref(), Some(out.join("main.pdf").as_path()));
    assert_eq!(
        outcome.synctex.as_deref(),
        Some(out.join("main.synctex.gz").as_path())
    );
    assert_eq!(outcome.report.output, Some((out.join("main.pdf"), 5)));
    assert!(errors(&outcome).is_empty(), "{:?}", errors(&outcome));
    assert!(out.join("main.rstex.log").is_file());
    assert!(!out.join("main.rstex.stderr").exists());
}

#[test]
fn rstex_runs_bibtex_and_makeindex_and_handles_clean() {
    let Some(rstex) = find_rstex() else {
        return;
    };
    let main = "\\documentclass{article}\n\\usepackage{makeidx}\n\\makeindex\n\\begin{document}\n\
                See \\cite{k}\\index{alpha}.\n\\bibliographystyle{plain}\n\\bibliography{refs}\n\
                \\printindex\n\\end{document}\n";
    let bib = "@article{k, author = {A. B}, title = {T}, journal = {J}, year = {2020}}\n";
    let dir = project(&[("main.tex", main), ("refs.bib", bib)]);
    let req = rstex_request(dir.path().join("main.tex"), rstex, Duration::from_secs(120));

    let first = build(&req);
    assert_eq!(first.status, BuildStatus::Success, "{:?}", errors(&first));
    assert!(dir.path().join(".build/main.bbl").is_file());
    assert!(dir.path().join(".build/main.ind").is_file());
    assert!(dir.path().join(".build/main.pdf").is_file());
    assert!(dir.path().join(".build/main.synctex.gz").is_file());

    // Clean removes generated auxiliary and rstex state files, keeping PDF, SyncTeX, and sources.
    Build::clean(&req, |_| {}).expect("clean");
    for gone in [
        "main.aux",
        "main.bbl",
        "main.ind",
        "main.rstex-state",
        "main.rstex-tools",
    ] {
        assert!(
            !dir.path().join(".build").join(gone).exists(),
            "still exists: {gone}"
        );
    }
    for kept in ["main.pdf", "main.synctex.gz"] {
        assert!(
            dir.path().join(".build").join(kept).is_file(),
            "missing: {kept}"
        );
    }
    assert!(dir.path().join("main.tex").is_file());
    assert!(dir.path().join("refs.bib").is_file());

    // Subsequent build succeeds from scratch.
    let second = build(&req);
    assert_eq!(second.status, BuildStatus::Success, "{:?}", errors(&second));
}

#[test]
fn rstex_clean_preserves_source_bbl_in_root_dir() {
    let Some(rstex) = find_rstex() else {
        return;
    };
    let main = "\\documentclass{article}\n\\begin{document}\nSee \\cite{k}.\n\
                \\bibliographystyle{plain}\n\\bibliography{refs}\n\\end{document}\n";
    let source_bbl = "\\begin{thebibliography}{1}\n\\bibitem{k} A. B. T. 2020.\n\
                      \\end{thebibliography}\n";
    let dir = project(&[("main.tex", main), ("main.bbl", source_bbl)]);
    let mut req = rstex_request(dir.path().join("main.tex"), rstex, Duration::from_secs(120));
    req.outdir = ".".into();
    assert_eq!(build(&req).status, BuildStatus::Success);
    Build::clean(&req, |_| {}).expect("clean");
    assert_eq!(
        fs::read_to_string(dir.path().join("main.bbl"))
            .as_deref()
            .ok(),
        Some(source_bbl)
    );
    assert!(dir.path().join("main.pdf").is_file());
    assert!(!dir.path().join("main.aux").exists());
}

#[test]
fn rstex_errors_are_parsed_and_pdf_has_output() {
    let Some(rstex) = find_rstex() else {
        return;
    };
    let dir = project(&[(
        "main.tex",
        "\\documentclass{article}\n\\begin{document}\nThis is \\undefinedmacro here.\n\\end{document}\n",
    )]);
    let outcome = build(&rstex_request(
        dir.path().join("main.tex"),
        rstex,
        Duration::from_secs(120),
    ));
    assert_eq!(outcome.status, BuildStatus::Errors);
    assert_eq!(outcome.exit_code, Some(1));
    assert!(outcome.pdf.is_some());
    assert!(
        outcome.has_output(),
        "non-fatal rstex error still ships PDF"
    );
    let error = outcome
        .report
        .diagnostics
        .iter()
        .find(|d| d.severity == Severity::Error)
        .expect("an error");
    assert!(error.path.ends_with("main.tex"), "{}", error.path.display());
    assert_eq!(
        (error.line, error.message.as_str()),
        (Some(3), "Undefined control sequence.")
    );
}

#[test]
fn rstex_rebuilds_on_edit_and_supports_start_forced() {
    let Some(rstex) = find_rstex() else {
        return;
    };
    let doc = |body: &str| {
        format!("\\documentclass{{article}}\n\\begin{{document}}\n{body}\n\\end{{document}}\n")
    };
    let dir = project(&[("main.tex", &doc("First version."))]);
    let req = rstex_request(dir.path().join("main.tex"), rstex, Duration::from_secs(120));
    let first = build(&req);
    assert_eq!(first.status, BuildStatus::Success, "{:?}", errors(&first));
    let stamp = first.pdf_stamp.expect("stamp");

    // Editing the source produces a new PDF with a new stamp.
    fs::write(
        dir.path().join("main.tex"),
        doc("Second version with more text."),
    )
    .unwrap();
    let second = build(&req);
    assert_eq!(second.status, BuildStatus::Success, "{:?}", errors(&second));
    let second_stamp = second.pdf_stamp.expect("stamp");
    assert_ne!(second_stamp, stamp);

    // `start_forced` sets `RSTEX_NO_SHORTCUT=1` and succeeds.
    let forced = Build::start_forced(&req).expect("start forced").wait();
    assert_eq!(forced.status, BuildStatus::Success, "{:?}", errors(&forced));
    assert!(forced.pdf.is_some());

    // `Compiler::Auto` routes LuaLaTeX and Latexmkrc away from rsT.
    let mut lua_req = req.clone();
    lua_req.compiler = Compiler::Auto;
    lua_req.engine = Engine::LuaLatex;
    assert!(!lua_req.uses_rstex());
    let mut rc_req = req.clone();
    rc_req.compiler = Compiler::Auto;
    rc_req.engine = Engine::Latexmkrc;
    assert!(!rc_req.uses_rstex());
    let mut auto_pdf = req;
    auto_pdf.compiler = Compiler::Auto;
    assert!(auto_pdf.uses_rstex());
}

#[test]
#[cfg(unix)]
fn rstex_cancel_and_timeout_stop_cleanly() {
    let Some(rstex) = find_rstex() else {
        return;
    };
    let dir = project(&[("main.tex", INFINITE_LOOP)]);
    let req = rstex_request(
        dir.path().join("main.tex"),
        rstex.clone(),
        Duration::from_secs(2),
    );
    let build = Build::start(&req).expect("start rstex");
    let pgid = build.canceller().pgid();
    let outcome = build.wait();
    assert_eq!(outcome.status, BuildStatus::TimedOut);
    assert!(outcome.elapsed >= Duration::from_secs(2) && outcome.elapsed < Duration::from_secs(5));
    assert!(wait_for(Duration::from_secs(1), || group_gone(pgid)));

    // Cancellation stops promptly too.
    let req_long = rstex_request(dir.path().join("main.tex"), rstex, Duration::from_secs(60));
    let build = Build::start(&req_long).expect("start rstex");
    let canceller = build.canceller();
    let pgid = canceller.pgid();
    let waiter = thread::spawn(move || build.wait());
    thread::sleep(Duration::from_millis(150));
    let cancelled_at = Instant::now();
    canceller.cancel();
    let outcome = waiter.join().expect("wait");
    assert_eq!(outcome.status, BuildStatus::Cancelled);
    assert!(cancelled_at.elapsed() < Duration::from_secs(2));
    assert!(wait_for(Duration::from_secs(1), || group_gone(pgid)));
}
