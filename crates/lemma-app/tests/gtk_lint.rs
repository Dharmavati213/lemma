//! WP3.7: chktex in the Problems page (lint on open and save, line following, the soft
//! underline and its hover, silencing by comment and by configuration, the defaults, a missing
//! chktex), plain-English explanations and quick fixes of build errors (each fix's hunk, and
//! Reject restoring the text), next and previous problem (F4 / Shift+F4), the build's rows
//! listed when the page shows them and capped, and the word count (equal to a direct texcount
//! run; selection; after a build; a missing texcount).
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_lint`. The ignored
//! `perf_problems_long_list` times replacing 3000 problems, `perf_problems_from_many_files`
//! turning 24 000 diagnostics into problems (release: `cargo test --release -p lemma-app --test
//! gtk_lint -- --ignored perf`).
//! `LEMMA_TEST_SNAPSHOTS=dir` saves `o-problems-lint-light.png` / `-dark.png` there.
//! chktex and texcount tests print `SKIP` and pass when the program is missing.

mod common;

use adw::prelude::*;
use lemma_app::build_ui::Reason;
use lemma_app::diagnostics_panel::{Finding, Problem, ProblemFilter};
use lemma_app::editor::hover;
use lemma_app::editor::{Editor, Trigger};
use lemma_app::review_ui::{self, Decision};
use lemma_app::settings::SettingsFiles;
use lemma_app::testmode;
use lemma_app::window::WindowState;
use lemma_app::workspace::{Workspace, normalize};
use lemma_app::{lint, wordcount};
use lemma_build::chktex;
use lemma_config::Config;
use lemma_core::{DiagSource, ProjectRoot, Severity};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::rc::Rc;
use std::time::Duration;

fn main() -> ExitCode {
    spell_tests::setup_test_dictionary();
    let ignored = std::env::args().any(|a| a == "--ignored" || a == "--include-ignored");
    let mut tests: Vec<common::Test> = vec![
        ("lint_on_open_and_save_follows_edits", lint_open_and_save),
        (
            "lint_underline_is_soft_and_hovers",
            lint_underline_and_hover,
        ),
        ("lint_disable_on_line_with_a_comment", silence_by_comment),
        ("lint_disable_everywhere_in_config", silence_by_config),
        ("lint_defaults_enabled_and_off", lint_defaults_and_off),
        ("lint_missing_chktex_is_quiet", lint_missing_program),
        ("lint_filter_menu_and_navigation", lint_filter_and_menu),
        ("explanations_on_build_rows", explanations),
        (
            "next_and_previous_problem_follow_the_list",
            next_and_previous_problem,
        ),
        (
            "problem_rows_are_built_when_shown_and_capped",
            rows_lazy_and_capped,
        ),
        (
            "problem_headers_follow_other_files",
            headers_follow_other_files,
        ),
        ("quick_fix_wraps_math", fix_missing_dollar),
        ("quick_fix_loads_the_package", fix_package),
        ("quick_fix_closest_macro", fix_closest_macro),
        ("quick_fix_environments", fix_environments),
        ("quick_fix_mismatched_end", fix_mismatched_end),
        ("quick_fix_file_name", fix_file_name),
        ("quick_fix_begin_document", fix_begin_document),
        ("quick_fix_none_for_defined_macros", fix_none),
        ("word_count_equals_texcount", word_count),
        ("word_count_selection", word_count_selection),
        ("word_count_after_a_build", word_count_after_build),
        ("word_count_missing_texcount_and_config", word_count_hidden),
        (
            "word_count_of_a_large_project_waits_for_a_click",
            word_count_large_project,
        ),
        (
            "word_count_that_fails_says_so_in_the_popover",
            word_count_fails_in_the_popover,
        ),
        (
            "word_count_stops_texcount_with_the_window",
            word_count_stops_with_the_window,
        ),
    ];
    tests.extend_from_slice(regress_b::TESTS);
    tests.extend_from_slice(regress_b_unit::TESTS);
    spell_tests::append_tests(&mut tests);
    if ignored {
        tests.push(("perf_problems_long_list", perf_long_list));
        tests.push((
            "perf_problems_from_many_files",
            perf_problems_from_many_files,
        ));
    }
    common::run(&tests)
}

const TIMEOUT: Duration = Duration::from_secs(20);

fn block_on<F: Future>(f: F) -> F::Output {
    glib::MainContext::default().block_on(f)
}

fn have(program: &str, arg: &str) -> bool {
    let found = Command::new(program)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    if !found {
        println!("SKIP: {program} not found");
    }
    found
}

struct Fixture {
    state: Rc<WindowState>,
    dir: PathBuf,
}

fn fixture(name: &str, files: &[(&str, &str)]) -> Fixture {
    fixture_with(name, files, |_| {})
}

fn fixture_with(
    name: &str,
    files: &[(&str, &str)],
    configure: impl FnOnce(&mut Config),
) -> Fixture {
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_cursor_blink(false);
        settings.set_gtk_enable_animations(false);
    }
    let dir = common::temp_dir(name);
    for (file, text) in files {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let mut config = Config::default();
    config.build.on_save = false;
    config.editor.vim = false;
    config.spell.enabled = false;
    configure(&mut config);
    let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
    let state = WindowState::new(&common::application(), Rc::new(config), None, ws, true);
    state.window.set_default_size(1000, 700);
    lint::set_debounce(&state, Duration::from_millis(30));
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    Fixture { state, dir }
}

impl Fixture {
    fn open(&self, file: &str) -> Rc<Editor> {
        let editor = block_on(self.state.open_file(&self.dir.join(file))).expect("open");
        let view = editor.view().clone();
        common::pump_until(TIMEOUT, || view.is_mapped() && view.height() > 0);
        assert!(block_on(testmode::wait_for_frames(&self.state.window, 1)));
        editor
    }

    fn path(&self, file: &str) -> PathBuf {
        normalize(&self.dir.join(file))
    }

    fn panel(&self) -> &lemma_app::diagnostics_panel::DiagnosticsPanel {
        self.state.build.get().unwrap().diagnostics()
    }

    fn lint(&self) -> Vec<Finding> {
        self.panel().findings(DiagSource::Lint)
    }

    /// Waits until `runs` lint runs finished and nothing else is pending.
    fn wait_lint(&self, runs: u64) {
        common::pump_until(TIMEOUT, || {
            lint::runs(&self.state) >= runs && lint::is_idle(&self.state)
        });
    }

    fn wait_count(&self, runs: u64) {
        common::pump_until(TIMEOUT, || {
            wordcount::runs(&self.state) >= runs && wordcount::is_idle(&self.state)
        });
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.window.destroy();
        common::pump_for(Duration::from_millis(20));
    }
}

/// chktex run directly on `text` (as the app runs it): (line, column, number) of the warnings
/// Lemma shows by default.
fn direct_chktex(text: &str, dir: &Path) -> Vec<(u32, u32, u32)> {
    let mut v: Vec<(u32, u32, u32)> = chktex::run(Path::new("chktex"), text, dir, "main.tex")
        .expect("chktex runs")
        .into_iter()
        .filter(|w| chktex::is_shown(w.number, &[], &[]))
        .map(|w| (w.line, w.column, w.number))
        .collect();
    v.sort_unstable();
    v
}

fn shown(findings: &[Finding]) -> Vec<(u32, u32, u32)> {
    let mut v: Vec<(u32, u32, u32)> = findings
        .iter()
        .map(|f| {
            (
                f.problem.line.unwrap(),
                f.columns.as_ref().map_or(1, |c| c.start + 1),
                f.code.unwrap(),
            )
        })
        .collect();
    v.sort_unstable();
    v
}

const LINT_TEX: &str = "\\documentclass{article}\n\
\\begin{document}\n\
See \\cite{x} for the proof.\n\
So on and on...\n\
A \"quote\" here.\n\
\\end{document}\n";

fn lint_open_and_save() {
    if !have("chktex", "--version") {
        return;
    }
    let f = fixture("lint-open", &[("main.tex", LINT_TEX)]);
    let editor = f.open("main.tex");
    f.wait_lint(1);
    let findings = f.lint();
    assert_eq!(shown(&findings), direct_chktex(LINT_TEX, &f.dir));
    let numbers: Vec<u32> = findings.iter().map(|f| f.code.unwrap()).collect();
    assert!(numbers.contains(&2) && numbers.contains(&11), "{numbers:?}");
    assert!(!numbers.contains(&18), "18 is silenced by default");
    let w2 = findings.iter().find(|f| f.code == Some(2)).unwrap();
    assert_eq!(w2.problem.line, Some(3));
    assert_eq!(w2.problem.source, DiagSource::Lint);
    assert_eq!(w2.problem.path, f.path("main.tex"));
    // WP3.10: the rows (several widgets per finding) are listed when the page shows them; until
    // then the findings cost no widgets (lint runs on open: about 1.5 MB at idle for the
    // warnings of a 1k-line document).
    f.state.sidebar.split.set_show_sidebar(false);
    common::pump_for(Duration::from_millis(50));
    assert_eq!(rows(&f), 0, "rows were listed for a hidden page");
    assert_eq!(row_widgets(&f), 0, "rows were built for a hidden page");
    f.state.sidebar.split.set_show_sidebar(true);
    f.state.sidebar.show_page(lemma_app::window::PAGE_PROBLEMS);
    common::pump_until(TIMEOUT, || {
        rows(&f) == findings.len() && row_widgets(&f) == findings.len()
    });
    // The build's problems are not touched: lint is a section of its own.
    assert!(f.panel().problems().is_empty());
    assert!(f.panel().shows_filter_bar());
    assert!(
        f.panel().summary_text().contains("lint warning"),
        "{}",
        f.panel().summary_text()
    );

    // Lines follow edits made without saving.
    editor
        .buffer()
        .insert(&mut editor.buffer().start_iter(), "% one\n% two\n");
    let moved = f.lint();
    let w2 = moved.iter().find(|f| f.code == Some(2)).unwrap();
    assert_eq!(w2.problem.line, Some(5));
    // A save lints again: the same warnings at their new lines.
    let runs = lint::runs(&f.state);
    block_on(editor.document().save()).unwrap();
    f.wait_lint(runs + 1);
    let text = editor.document().text();
    assert_eq!(shown(&f.lint()), direct_chktex(&text, &f.dir));
    assert_eq!(
        f.lint()
            .iter()
            .find(|f| f.code == Some(2))
            .unwrap()
            .problem
            .line,
        Some(5)
    );
}

fn lint_underline_and_hover() {
    if !have("chktex", "--version") {
        return;
    }
    let f = fixture("lint-hover", &[("main.tex", LINT_TEX)]);
    let editor = f.open("main.tex");
    f.wait_lint(1);
    let buffer = editor.buffer();
    let tag = buffer
        .tag_table()
        .lookup(lint::STYLE.tag)
        .expect("the lint tag");
    // Softer than TeX errors: a blue wavy underline under exactly the characters chktex marks.
    assert_eq!(tag.underline(), pango::Underline::Error);
    let rgba = tag.underline_rgba().unwrap();
    assert!(rgba.blue() > rgba.red(), "blue, not red or amber");
    let doc = editor.document();
    let ellipsis = doc.text().find("...").unwrap();
    let iter = |offset| doc.iter_at_byte(offset).unwrap();
    assert!(iter(ellipsis).has_tag(&tag) && iter(ellipsis + 2).has_tag(&tag));
    assert!(
        !iter(ellipsis - 2).has_tag(&tag),
        "only the offending characters"
    );
    let line_three = doc.line_index().line_start(2);
    assert!(!iter(line_three).has_tag(&tag));

    // The hover names the warning.
    let (finding, range) = f
        .panel()
        .finding_at(&editor, ellipsis + 1)
        .expect("a finding");
    assert_eq!(finding.code, Some(11));
    assert_eq!(range, ellipsis..ellipsis + 3);
    assert!(hover::show_at(&editor, ellipsis + 1, Trigger::Keyboard));
    common::pump_until(TIMEOUT, || hover::is_shown(editor.view()));
    assert_eq!(
        hover::shown_range(editor.view()).map(|(r, _)| r),
        Some(ellipsis..ellipsis + 3)
    );
    let label = hover::shown_widget(editor.view())
        .and_then(|w| {
            let mut stack = vec![w];
            while let Some(w) = stack.pop() {
                if let Ok(l) = w.clone().downcast::<gtk::Label>() {
                    return Some(l.text().to_string());
                }
                let mut c = w.first_child();
                while let Some(x) = c {
                    c = x.next_sibling();
                    stack.push(x);
                }
            }
            None
        })
        .unwrap_or_default();
    assert!(label.contains("chktex warning 11"), "{label:?}");
    // Elsewhere, no lint hover.
    assert!(f.panel().finding_at(&editor, 3).is_none());
    snapshots(&f, &editor, ellipsis + 1);
    hover::hide(editor.view());
}

/// `LEMMA_TEST_SNAPSHOTS=dir`: the lint hover over its underline, and the Problems page with
/// lint findings, light and dark.
fn snapshots(f: &Fixture, editor: &Editor, at: usize) {
    let Some(dir) = std::env::var_os("LEMMA_TEST_SNAPSHOTS") else {
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let style = adw::StyleManager::default();
    for (scheme, name) in [
        (adw::ColorScheme::ForceLight, "light"),
        (adw::ColorScheme::ForceDark, "dark"),
    ] {
        style.set_color_scheme(scheme);
        f.state.sidebar.split.set_show_sidebar(false);
        common::pump_for(Duration::from_millis(100));
        assert!(hover::show_at(editor, at, Trigger::Keyboard));
        common::pump_until(TIMEOUT, || hover::is_shown(editor.view()));
        let path = dir.join(format!("o-lint-hover-{name}.png"));
        block_on(testmode::snapshot_next_frame(&f.state.window, &path)).unwrap();
        hover::hide(editor.view());
        f.state.sidebar.show_page(lemma_app::window::PAGE_PROBLEMS);
        common::pump_for(Duration::from_millis(100));
        let path = dir.join(format!("o-problems-lint-{name}.png"));
        block_on(testmode::snapshot_next_frame(&f.state.window, &path)).unwrap();
    }
    style.set_color_scheme(adw::ColorScheme::Default);
}

fn silence_by_comment() {
    if !have("chktex", "--version") {
        return;
    }
    let f = fixture("lint-comment", &[("main.tex", LINT_TEX)]);
    let editor = f.open("main.tex");
    f.wait_lint(1);
    let index = f
        .lint()
        .iter()
        .position(|x| x.code == Some(2))
        .expect("warning 2");
    let actions = f.panel().finding_actions(DiagSource::Lint, index);
    assert_eq!(
        actions.iter().map(|a| a.label.as_str()).collect::<Vec<_>>(),
        ["Disable on This Line", "Disable Everywhere"]
    );
    let runs = lint::runs(&f.state);
    f.panel().run_finding_action(DiagSource::Lint, index, 0);
    let doc = editor.document();
    common::pump_until(TIMEOUT, || doc.text().contains("% chktex 2"));
    assert_eq!(
        doc.line_text(2).as_deref(),
        Some("See \\cite{x} for the proof. % chktex 2")
    );
    // The document was clean: it is saved (and linted again), so the warning is gone.
    common::pump_until(TIMEOUT, || !doc.is_dirty());
    assert_eq!(
        std::fs::read_to_string(f.path("main.tex")).unwrap(),
        doc.text()
    );
    f.wait_lint(runs + 1);
    assert!(f.lint().iter().all(|x| x.code != Some(2)), "{:?}", f.lint());
    assert!(f.lint().iter().any(|x| x.code == Some(11)));
    // One undo step takes it back.
    editor.buffer().undo();
    assert_eq!(
        doc.line_text(2).as_deref(),
        Some("See \\cite{x} for the proof.")
    );
}

fn silence_by_config() {
    if !have("chktex", "--version") {
        return;
    }
    let f = fixture("lint-config", &[("main.tex", LINT_TEX)]);
    let config = f.dir.join("config/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let original = "# my settings\n[lint]\nchktex = true # keep it on\n";
    std::fs::write(&config, original).unwrap();
    f.state
        .set_settings_files(Some(SettingsFiles::next_to(config.clone())));
    f.open("main.tex");
    f.wait_lint(1);
    let index = f
        .lint()
        .iter()
        .position(|x| x.code == Some(11))
        .expect("warning 11");
    let runs = lint::runs(&f.state);
    f.panel().run_finding_action(DiagSource::Lint, index, 1);
    let written = std::fs::read_to_string(&config).unwrap();
    assert!(written.starts_with(original), "comments kept: {written}");
    assert!(written.contains("disabled = [11]"), "{written}");
    assert_eq!(f.state.config.lint.disabled, [11]);
    // Applied at once: every file is linted again without it.
    f.wait_lint(runs + 1);
    assert!(
        f.lint().iter().all(|x| x.code != Some(11)),
        "{:?}",
        f.lint()
    );
    assert!(f.lint().iter().any(|x| x.code == Some(2)));
    // A second one joins the list.
    let index = f.lint().iter().position(|x| x.code == Some(2)).unwrap();
    f.panel().run_finding_action(DiagSource::Lint, index, 1);
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains("disabled = [2, 11]")
    );
}

fn lint_defaults_and_off() {
    if !have("chktex", "--version") {
        return;
    }
    let f = fixture("lint-defaults", &[("main.tex", LINT_TEX)]);
    f.open("main.tex");
    f.wait_lint(1);
    assert!(f.lint().iter().all(|x| x.code != Some(18)));
    // `[lint] enabled` shows a warning Lemma silences by default.
    let runs = lint::runs(&f.state);
    let mut config = (*f.state.config.get()).clone();
    config.lint.enabled = vec![18];
    f.state.set_config(Rc::new(config.clone()));
    f.wait_lint(runs + 1);
    assert_eq!(
        f.lint().iter().filter(|x| x.code == Some(18)).count(),
        2,
        "both quotes"
    );
    // Off: everything goes, and the page is as before.
    config.lint.chktex = false;
    f.state.set_config(Rc::new(config.clone()));
    assert!(f.lint().is_empty());
    assert!(!f.panel().shows_filter_bar());
    // On again: linted again.
    let runs = lint::runs(&f.state);
    config.lint.chktex = true;
    f.state.set_config(Rc::new(config));
    f.wait_lint(runs + 1);
    assert!(!f.lint().is_empty());
}

fn lint_missing_program() {
    let f = fixture("lint-missing", &[("main.tex", LINT_TEX)]);
    lint::set_program(&f.state, Path::new("/nonexistent/lemma-test-chktex"));
    let before = common::logged_problems();
    f.open("main.tex");
    f.wait_lint(1);
    assert!(!lint::is_available(&f.state));
    assert!(f.lint().is_empty());
    assert!(!f.panel().shows_filter_bar());
    // Nothing more runs: saves do not try again.
    let runs = lint::runs(&f.state);
    let editor = f.state.active_editor().unwrap();
    block_on(editor.document().save()).unwrap();
    common::pump_for(Duration::from_millis(150));
    assert_eq!(lint::runs(&f.state), runs);
    common::assert_no_new_problems(before);
}

fn lint_filter_and_menu() {
    if !have("chktex", "--version") {
        return;
    }
    let f = fixture("lint-filter", &[("main.tex", LINT_TEX)]);
    f.open("main.tex");
    f.wait_lint(1);
    let root = f.path("main.tex");
    f.panel().set(
        vec![Problem {
            path: root.clone(),
            line: Some(4),
            severity: Severity::Error,
            message: "Undefined control sequence.".into(),
            context: Some("So on \\x <HERE> and".into()),
            source: DiagSource::Tex,
        }],
        &root,
    );
    let panel = f.panel();
    assert_eq!(panel.filter(), ProblemFilter::All);
    let summary = panel.summary_text();
    assert!(
        summary.starts_with("1 error · ") && summary.contains("lint warning"),
        "{summary}"
    );
    panel.set_filter(ProblemFilter::Build);
    assert_eq!(panel.summary_text(), "1 error");
    panel.set_filter(ProblemFilter::Source(DiagSource::Lint));
    assert!(
        panel.summary_text().ends_with("lint warnings"),
        "{}",
        panel.summary_text()
    );
    panel.set_filter(ProblemFilter::All);

    // The context menu of a lint row: its actions, then the agent.
    let menu = panel.finding_context_menu(DiagSource::Lint, 0).unwrap();
    let labels: Vec<String> = (0..menu.n_items())
        .filter_map(|i| {
            menu.item_attribute_value(i, gio::MENU_ATTRIBUTE_LABEL, None)
                .and_then(|v| v.get::<String>())
        })
        .collect();
    assert_eq!(
        labels,
        [
            "Disable on This Line",
            "Disable Everywhere",
            "Ask Agent to _Fix"
        ]
    );
    assert!(panel.finding_context_menu(DiagSource::Lint, 999).is_none());

    // A click on a lint row goes to its line and column.
    let ellipsis = f.lint().iter().position(|x| x.code == Some(11)).unwrap();
    panel.activate_finding(DiagSource::Lint, ellipsis);
    let editor = f.state.active_editor().unwrap();
    let doc = editor.document();
    let want = doc.text().find("...").unwrap();
    common::pump_until(TIMEOUT, || editor.cursor_offset() == want);

    // Next problem goes to the build's problems only: with lint warnings and none, it says so.
    f.panel().set(Vec::new(), &root);
    WidgetExt::activate_action(&f.state.window, "win.problem-next", None).unwrap();
    common::pump_until(TIMEOUT, || {
        all_labels(&f.state.toasts)
            .iter()
            .any(|l| l == "No build problems")
    });
    assert_eq!(editor.cursor_offset(), want);
}

/// A window with `files`, the root `main.tex` open and indexed, and the Problems page shown
/// (the build's rows, and with them their details and fixes, exist once it shows them).
fn project(name: &str, files: &[(&str, &str)]) -> Fixture {
    let f = fixture_with(name, files, |c| c.lint.chktex = false);
    f.open("main.tex");
    let root = f.path("main.tex");
    common::pump_until(TIMEOUT, || {
        f.state.workspace.index.borrow().files.contains_key(&root)
    });
    lemma_app::diagnostics_panel::reveal(&f.state);
    f
}

fn error(f: &Fixture, file: &str, line: u32, message: &str, context: Option<&str>) -> Problem {
    Problem {
        path: f.path(file),
        line: Some(line),
        severity: Severity::Error,
        message: message.into(),
        context: context.map(str::to_owned),
        source: DiagSource::Tex,
    }
}

fn explanations() {
    let f = project(
        "explain-rows",
        &[(
            "main.tex",
            "\\documentclass{article}\n\\begin{document}\nHello \\lamda.\n\\end{document}\n",
        )],
    );
    let root = f.path("main.tex");
    let mut warning = error(
        &f,
        "main.tex",
        3,
        "Reference `x' on page 1 undefined on input line 3.",
        None,
    );
    warning.severity = Severity::Warning;
    f.panel().set(
        vec![
            error(
                &f,
                "main.tex",
                3,
                "Undefined control sequence.",
                Some("Hello \\lamda <HERE> ."),
            ),
            warning,
            error(&f, "main.tex", 3, "Something nobody explains.", None),
        ],
        &root,
    );
    let panel = f.panel();
    let text = panel.explanation(0).expect("explained");
    assert!(
        text.contains("\\lamda") && text.contains("package"),
        "{text}"
    );
    assert!(panel.is_expanded(0), "errors show their explanation");
    assert!(panel.explanation(1).unwrap().contains("\\label{x}"));
    assert!(!panel.is_expanded(1), "warnings start collapsed");
    assert_eq!(panel.explanation(2), None);
    panel.set_expanded(1, true);
    assert!(panel.is_expanded(1));
    // The fix appears once computed, in the row and in its context menu (after the agent).
    common::pump_until(TIMEOUT, || panel.fix_label(0).is_some());
    assert_eq!(panel.fix_label(0).as_deref(), Some("Use \\lambda"));
    let menu = panel.context_menu(0).unwrap();
    let action = |i| {
        menu.item_attribute_value(i, gio::MENU_ATTRIBUTE_ACTION, None)
            .and_then(|v| v.get::<String>())
    };
    assert_eq!(action(0).as_deref(), Some("problems.ask-agent-fix"));
    assert_eq!(action(1).as_deref(), Some("problems.apply-fix"));
    assert_eq!(panel.context_menu(1).unwrap().n_items(), 1);
    // Gutter tooltips carry the explanation too (checked through the explanation table).
    assert!(panel.fix_label(2).is_none());
    // A new build with more problems than fit, while the page shows the top: its file's header
    // stays on screen (GTK puts the new first row at the top, its header above it, unless the
    // list holds the top).
    let many: Vec<Problem> = (1..=40)
        .map(|line| error(&f, "main.tex", line, "Something nobody explains.", None))
        .collect();
    panel.set(many, &root);
    assert!(block_on(testmode::wait_for_frames(&f.state.window, 2)));
    let list = panel.list_view();
    let top = widgets(list.upcast_ref())
        .iter()
        .filter(|w| w.has_css_class("lemma-problems-header") && w.is_mapped())
        .filter_map(|w| w.compute_point(&list, &gtk::graphene::Point::new(0.0, 0.0)))
        .map(|p| p.y())
        .fold(f32::MAX, f32::min);
    assert!((0.0..50.0).contains(&top), "the first header is at {top}");
}

/// Applies the fix of `problem` (the only problem of a build of main.tex): its label is
/// `label`, `file` then reads `fixed`, under review; Reject restores `original` in the buffer
/// and on disk.
fn check_fix(f: &Fixture, problem: Problem, label: &str, file: &str, fixed: &str) {
    let root = f.path("main.tex");
    let path = f.path(file);
    let original = std::fs::read_to_string(&path).unwrap();
    f.panel().set(vec![problem], &root);
    common::pump_until(TIMEOUT, || f.panel().fix_label(0).is_some());
    assert_eq!(f.panel().fix_label(0).as_deref(), Some(label));
    f.panel().apply_fix(0);
    let doc = || f.state.workspace.get(&path).expect("loaded");
    common::pump_until(TIMEOUT, || {
        f.state
            .workspace
            .get(&path)
            .is_some_and(|d| d.text() == fixed)
    });
    let doc = doc();
    review_ui::recompute_if_stale(&doc);
    assert!(review_ui::hunk_count(&doc) >= 1, "reviewable");
    common::pump_until(TIMEOUT, || f.state.banner.is_revealed());
    let banner = f.state.banner.title().to_string();
    assert!(banner.starts_with("Fix: "), "{banner}");
    // The file was clean: saved like an agent edit.
    common::pump_until(TIMEOUT, || !doc.is_dirty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), fixed);
    review_ui::decide_document(&f.state, &doc, Decision::Reject);
    assert_eq!(doc.text(), original);
    common::pump_until(TIMEOUT, || {
        std::fs::read_to_string(&path).unwrap() == original
    });
    // And until the reject's save is over here too: the file has its text a moment before the
    // document is marked saved, and a fix applied in between finds unsaved changes and so is
    // not saved (a second `check_fix` then waited for that save in vain, on a slow machine).
    common::pump_until(TIMEOUT, || !doc.is_dirty());
    assert_eq!(review_ui::hunk_count(&doc), 0);
}

fn fix_missing_dollar() {
    let tex = "\\documentclass{article}\n\\begin{document}\nThe value x_1 is positive and \\alpha_n too.\n\\end{document}\n";
    let f = project("fix-dollar", &[("main.tex", tex)]);
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            3,
            "Missing $ inserted.",
            Some("The value x_ <HERE> 1 is positive and \\alpha_n too."),
        ),
        "Put x_1 in $…$",
        "main.tex",
        &tex.replace("x_1", "$x_1$"),
    );
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            3,
            "Missing $ inserted.",
            Some("The value x_1 is positive and \\alpha <HERE> _n too."),
        ),
        "Put \\alpha_n in $…$",
        "main.tex",
        &tex.replace("\\alpha_n", "$\\alpha_n$"),
    );
}

fn fix_package() {
    let tex = "\\documentclass{article}\n\\usepackage{amsmath}\n\\begin{document}\nThe ring $\\mathbb{Z}$ and \\SI{3}{m}.\n\\end{document}\n";
    let f = project("fix-package", &[("main.tex", tex)]);
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            4,
            "Undefined control sequence.",
            Some("The ring $\\mathbb <HERE> {Z}$ and \\SI{3}{m}."),
        ),
        "Add \\usepackage{amssymb}",
        "main.tex",
        &tex.replace(
            "\\usepackage{amsmath}\n",
            "\\usepackage{amsmath}\n\\usepackage{amssymb}\n",
        ),
    );
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            4,
            "Undefined control sequence.",
            Some("The ring $\\mathbb{Z}$ and \\SI <HERE> {3}{m}."),
        ),
        "Add \\usepackage{siunitx}",
        "main.tex",
        &tex.replace(
            "\\usepackage{amsmath}\n",
            "\\usepackage{amsmath}\n\\usepackage{siunitx}\n",
        ),
    );
}

fn fix_closest_macro() {
    let tex = "\\documentclass{article}\n\\newcommand{\\cF}{\\mathcal{F}}\n\\begin{document}\nTake $\\lamda$ and $\\cG$ and \\cF.\n\\end{document}\n";
    let f = project("fix-macro", &[("main.tex", tex)]);
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            4,
            "Undefined control sequence.",
            Some("Take $\\lamda <HERE> $ and"),
        ),
        "Use \\lambda",
        "main.tex",
        &tex.replace("\\lamda", "\\lambda"),
    );
    // The project's own macros are candidates too.
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            4,
            "Undefined control sequence.",
            Some("Take $\\lamda$ and $\\cG <HERE> $ and"),
        ),
        "Use \\cF",
        "main.tex",
        &tex.replace("$\\cG$", "$\\cF$"),
    );
}

fn fix_environments() {
    let tex = "\\documentclass{article}\n\\newtheorem{theorem}{Theorem}[section]\n\\begin{document}\n\\begin{lemma}\nTrue.\n\\end{lemma}\n\\begin{equaiton}\nx\n\\end{equaiton}\n\\begin{tikzcd}\nA\n\\end{tikzcd}\n\\end{document}\n";
    let f = project("fix-env", &[("main.tex", tex)]);
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            4,
            "Environment lemma undefined.",
            Some("\\begin{lemma} <HERE>"),
        ),
        "Declare \\newtheorem{lemma}",
        "main.tex",
        &tex.replace(
            "[section]\n",
            "[section]\n\\newtheorem{lemma}[theorem]{Lemma}\n",
        ),
    );
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            7,
            "Environment equaiton undefined.",
            Some("\\begin{equaiton} <HERE>"),
        ),
        "Use “equation”",
        "main.tex",
        &tex.replace("equaiton", "equation"),
    );
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            10,
            "Environment tikzcd undefined.",
            Some("\\begin{tikzcd} <HERE>"),
        ),
        "Add \\usepackage{tikz-cd}",
        "main.tex",
        &tex.replace(
            "\\documentclass{article}\n",
            "\\documentclass{article}\n\\usepackage{tikz-cd}\n",
        ),
    );
}

fn fix_mismatched_end() {
    let tex = "\\documentclass{article}\n\\begin{document}\n\\begin{itemize}\n\\item a\n\\end{enumerate}\n\\end{document}\n";
    let f = project("fix-end", &[("main.tex", tex)]);
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            5,
            "\\begin{itemize} on input line 3 ended by \\end{enumerate}.",
            Some("\\end{enumerate} <HERE>"),
        ),
        "Change to \\end{itemize}",
        "main.tex",
        &tex.replace("\\end{enumerate}", "\\end{itemize}"),
    );
}

fn fix_file_name() {
    let tex = "\\documentclass{article}\n\\usepackage{graphicx}\n\\begin{document}\n\\input{chapters/intor}\n\\includegraphics{figs/plott}\n\\end{document}\n";
    let f = project(
        "fix-file",
        &[
            ("main.tex", tex),
            ("chapters/intro.tex", "Intro.\n"),
            ("chapters/other.tex", "Other.\n"),
            ("figs/plot.png", "png"),
            ("figs/plot.txt", "not an image"),
        ],
    );
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            4,
            "File `chapters/intor.tex' not found.",
            Some("\\input{chapters/intor} <HERE>"),
        ),
        "Use chapters/intro",
        "main.tex",
        &tex.replace("chapters/intor", "chapters/intro"),
    );
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            5,
            "File `figs/plott' not found.",
            Some("\\includegraphics{figs/plott} <HERE>"),
        ),
        "Use figs/plot",
        "main.tex",
        &tex.replace("figs/plott", "figs/plot"),
    );
}

fn fix_begin_document() {
    let tex = "\\documentclass{article}\n\\usepackage{amsmath}\nSome text in the preamble.\n\\end{document}\n";
    let f = project("fix-begin", &[("main.tex", tex)]);
    check_fix(
        &f,
        error(
            &f,
            "main.tex",
            3,
            "Missing \\begin{document}.",
            Some("S <HERE> ome text"),
        ),
        "Insert \\begin{document}",
        "main.tex",
        &tex.replace("Some text", "\\begin{document}\nSome text"),
    );
}

fn fix_none() {
    // An undefined command inside a macro's definition: TeX's context names the macro the
    // user typed, which is defined; no fix, but the explanation and the agent stay.
    let tex = "\\documentclass{article}\n\\newcommand{\\foo}{\\undefinedthing}\n\\begin{document}\nUse \\foo here and $x\\le y$.\n\\end{document}\n";
    let f = project("fix-none", &[("main.tex", tex)]);
    let root = f.path("main.tex");
    f.panel().set(
        vec![
            error(
                &f,
                "main.tex",
                4,
                "Undefined control sequence.",
                Some("Use \\foo <HERE> here"),
            ),
            error(
                &f,
                "main.tex",
                5,
                "Missing $ inserted.",
                Some("\\end{document} <HERE>"),
            ),
            error(
                &f,
                "main.tex",
                4,
                "Extra alignment tab has been changed to \\cr.",
                Some("Use <HERE> \\foo"),
            ),
        ],
        &root,
    );
    common::pump_for(Duration::from_millis(300));
    for i in 0..3 {
        assert!(f.panel().explanation(i).is_some(), "row {i} explained");
        assert_eq!(f.panel().fix_label(i), None, "row {i} has no fix");
    }
    // Applying anyway changes nothing and says so.
    let before = common::logged_problems();
    f.panel().apply_fix(0);
    common::pump_for(Duration::from_millis(200));
    assert_eq!(f.state.workspace.get(&root).unwrap().text(), tex);
    common::assert_no_new_problems(before);
}

// ----- next and previous problem, long lists of build problems -----

/// The active editor's file (relative to the project, with `/`) and 1-based cursor line.
fn cursor_at(f: &Fixture) -> Option<(String, u32)> {
    let editor = f.state.active_editor()?;
    let path = normalize(editor.document().path());
    let name = path.strip_prefix(normalize(&f.dir)).ok()?.to_string_lossy();
    Some((name.replace('\\', "/"), editor.cursor_position().0))
}

/// Runs `action` (`win.problem-next` or `win.problem-prev`) and waits until the cursor is on
/// line `line` of `file`.
fn step_to(f: &Fixture, action: &str, (file, line): (&str, u32)) {
    WidgetExt::activate_action(&f.state.window, action, None).unwrap();
    let want = Some((file.to_owned(), line));
    let deadline = std::time::Instant::now() + TIMEOUT;
    while cursor_at(f) != want {
        assert!(
            std::time::Instant::now() < deadline,
            "{action}: the cursor is at {:?}, not {want:?}",
            cursor_at(f)
        );
        glib::MainContext::default().iteration(false);
    }
}

/// Puts `editor`'s tab in front with the cursor at the start of the 1-based `line`.
fn put_cursor(f: &Fixture, editor: &Editor, line: i32) {
    f.state.select_editor(editor);
    let buffer = editor.buffer();
    buffer.place_cursor(&buffer.iter_at_line(line - 1).unwrap());
}

/// F4 / Shift+F4 (`win.problem-next` / `win.problem-prev`): from the cursor to the next or
/// previous problem in the list's order, across files and around the end, past problems
/// without a line, to lines moved by edits since the build; "No problems" without any.
fn next_and_previous_problem() {
    let lines = |n: u32| (1..=n).map(|i| format!("line {i}\n")).collect::<String>();
    let f = project(
        "problem-steps",
        &[
            ("main.tex", &lines(12)),
            ("chapters/a.tex", &lines(8)),
            ("b.tex", &lines(4)),
        ],
    );
    let app = &f.state.app;
    assert_eq!(app.accels_for_action("win.problem-next"), ["F4"]);
    assert_eq!(app.accels_for_action("win.problem-prev"), ["<Shift>F4"]);
    let root = f.path("main.tex");
    let main = f.state.active_editor().unwrap();
    let problem = |file: &str, line: Option<u32>, severity: Severity, message: &str| Problem {
        path: f.path(file),
        line,
        severity,
        message: message.into(),
        context: None,
        source: DiagSource::Tex,
    };
    let undefined = "There were undefined references.";
    // In the list's order: each file's errors, warnings, then bad boxes.
    f.panel().set(
        vec![
            problem(
                "main.tex",
                Some(8),
                Severity::Error,
                "Undefined control sequence.",
            ),
            problem("main.tex", None, Severity::Warning, undefined),
            problem(
                "main.tex",
                Some(3),
                Severity::Warning,
                "Reference `x' undefined.",
            ),
            problem(
                "chapters/a.tex",
                Some(5),
                Severity::Error,
                "Missing $ inserted.",
            ),
            problem(
                "chapters/a.tex",
                Some(2),
                Severity::BadBox,
                "Overfull \\hbox (1.0pt too wide) in paragraph at lines 2--2",
            ),
        ],
        &root,
    );
    put_cursor(&f, &main, 1);
    let (next, prev) = ("win.problem-next", "win.problem-prev");
    // The list's order, opening the chapter, around the end and back.
    step_to(&f, next, ("main.tex", 8));
    step_to(&f, next, ("main.tex", 3));
    step_to(&f, next, ("chapters/a.tex", 5));
    step_to(&f, next, ("chapters/a.tex", 2));
    step_to(&f, next, ("main.tex", 8));
    step_to(&f, prev, ("chapters/a.tex", 2));
    step_to(&f, prev, ("chapters/a.tex", 5));
    step_to(&f, prev, ("main.tex", 3));
    step_to(&f, prev, ("main.tex", 8));
    // From a cursor elsewhere: the file's next (previous) problem after (before) it, else the
    // files after (before) it.
    put_cursor(&f, &main, 5);
    step_to(&f, next, ("main.tex", 8));
    put_cursor(&f, &main, 5);
    step_to(&f, prev, ("main.tex", 3));
    put_cursor(&f, &main, 10);
    step_to(&f, next, ("chapters/a.tex", 5));
    put_cursor(&f, &main, 1);
    step_to(&f, prev, ("chapters/a.tex", 2));
    // Lines moved since the build: two new lines at the top of main.tex.
    let buffer = main.buffer();
    buffer.insert(&mut buffer.start_iter(), "new 1\nnew 2\n");
    put_cursor(&f, &main, 1);
    step_to(&f, next, ("main.tex", 10));
    step_to(&f, next, ("main.tex", 5));
    // From a file without problems: the first and the last problem.
    let b = f.open("b.tex");
    put_cursor(&f, &b, 2);
    step_to(&f, next, ("main.tex", 10));
    put_cursor(&f, &b, 2);
    step_to(&f, prev, ("chapters/a.tex", 2));
    // A bad box past the end of b.tex (4 lines and the empty last one): the cursor goes to the
    // last line, and the next step goes on from there.
    let overfull = |line: u32| {
        problem(
            "b.tex",
            Some(line),
            Severity::BadBox,
            &format!("Overfull \\hbox (1.0pt too wide) in paragraph at lines {line}--{line}"),
        )
    };
    f.panel().set(vec![overfull(2), overfull(9)], &root);
    put_cursor(&f, &b, 3);
    step_to(&f, next, ("b.tex", 5));
    step_to(&f, next, ("b.tex", 2));
    step_to(&f, prev, ("b.tex", 5));
    // Nothing to go to.
    let toasted = |text: &str| all_labels(&f.state.toasts).iter().any(|l| l == text);
    f.panel().set(
        vec![problem("main.tex", None, Severity::Warning, undefined)],
        &root,
    );
    WidgetExt::activate_action(&f.state.window, next, None).unwrap();
    common::pump_until(TIMEOUT, || toasted("No problem has a line to go to"));
    // Closed, so that the next toast shows at once.
    for widget in widgets(f.state.toasts.upcast_ref()) {
        if let Ok(button) = widget.downcast::<gtk::Button>()
            && button.icon_name().as_deref() == Some("window-close-symbolic")
        {
            button.emit_clicked();
        }
    }
    f.panel().set(Vec::new(), &root);
    WidgetExt::activate_action(&f.state.window, prev, None).unwrap();
    common::pump_until(TIMEOUT, || toasted("No problems"));
    assert_eq!(cursor_at(&f), Some(("b.tex".to_owned(), 5)));
}

/// The build's rows are listed when the Problems page shows them, at most `MAX_SECTION_ROWS` of
/// them, the most severe ones, and a line counting the others, under a header per file; the
/// list view makes widgets only for the rows near the ones on screen. The problems left out
/// still have their gutter marks, open from `activate` and are reached by next and previous
/// problem.
fn rows_lazy_and_capped() {
    use lemma_app::diagnostics_panel::{MAX_SECTION_ROWS, WARNING_CATEGORY};
    use sourceview5::prelude::BufferExt;
    let body = "A line of the thesis.\n".repeat(700);
    let files: Vec<(&str, &str)> = THESIS.iter().map(|n| (*n, body.as_str())).collect();
    let f = fixture_with("problem-rows", &files, |c| c.lint.chktex = false);
    let root = f.path("main.tex");
    let problems = thesis_problems(&f, 1800);
    // Hidden: no rows.
    f.state.sidebar.show_page(lemma_app::window::PAGE_OUTLINE);
    f.panel().set(problems.clone(), &root);
    assert_eq!(rows(&f), 0, "a hidden page lists no rows");
    assert_eq!(f.panel().summary_text(), "600 warnings · 1200 bad boxes");
    // Shown: the most severe ones and the line about the others, which opens nothing. Each
    // file's 120 warnings come before its 240 bad boxes, so the first 500 problems of the list
    // would leave out the warnings of the last three files.
    lemma_app::diagnostics_panel::reveal(&f.state);
    common::pump_until(TIMEOUT, || rows(&f) > 0);
    assert_eq!(rows(&f), MAX_SECTION_ROWS + 1);
    let listed = f.panel().listed();
    assert_eq!(listed.len(), MAX_SECTION_ROWS);
    assert!(
        listed
            .iter()
            .all(|&i| problems[i].severity == Severity::Warning),
        "warnings before bad boxes"
    );
    // The list view makes widgets only for the rows around the ones on screen.
    common::pump_until(TIMEOUT, || row_widgets(&f) > 0);
    assert!(row_widgets(&f) < MAX_SECTION_ROWS, "{}", row_widgets(&f));
    // Each file's rows under a header with its name and count, the first one's on screen.
    common::pump_until(TIMEOUT, || {
        headers(&f)
            .iter()
            .any(|h| h.iter().any(|l| l == "main.tex") && h.iter().any(|l| l == "360"))
    });
    let list = f.panel().list_view();
    let sections = list
        .model()
        .and_then(|m| m.dynamic_cast::<gtk::SectionModel>().ok())
        .expect("the rows are grouped by file");
    assert_eq!(sections.section(0), (0, 120));
    // The line after the listed problems is the last file's, without a header of its own.
    let more = MAX_SECTION_ROWS as u32;
    assert!(sections.section(more).0 < more);
    list.scroll_to(more, gtk::ListScrollFlags::NONE, None);
    let text = format!("{} more not listed", 1800 - MAX_SECTION_ROWS);
    common::pump_until(TIMEOUT, || {
        widgets(list.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Label>().ok())
            .any(|l| l.is_mapped() && l.text() == text)
    });
    WidgetExt::activate_action(&list, "list.activate-item", Some(&more.to_variant())).unwrap();
    common::pump_for(Duration::from_millis(50));
    assert!(f.state.active_editor().is_none(), "the line opens nothing");
    assert!(f.panel().context_menu(1799).is_some());
    assert!(f.panel().context_menu(1800).is_none());
    // The last file: its first 20 warnings are listed, the others and its bad boxes are not;
    // they are marked, reached and opened all the same.
    let last = THESIS[4];
    let past: Vec<usize> = (0..problems.len())
        .filter(|&i| problems[i].path == f.path(last))
        .collect();
    let warnings: Vec<usize> = past
        .iter()
        .copied()
        .filter(|&i| problems[i].severity == Severity::Warning)
        .collect();
    assert_eq!(warnings.len(), 120, "precondition");
    let editor = f.open(last);
    let buffer = editor.buffer();
    let marked = (0..buffer.line_count())
        .filter(|&l| {
            !buffer
                .source_marks_at_line(l, Some(WARNING_CATEGORY))
                .is_empty()
        })
        .count();
    assert_eq!(marked, warnings.len());
    let line_of = |i: usize| problems[i].line.unwrap();
    put_cursor(&f, &editor, line_of(warnings[19]) as i32);
    step_to(&f, "win.problem-next", (last, line_of(warnings[20])));
    step_to(&f, "win.problem-next", (last, line_of(warnings[21])));
    let index = *past.last().unwrap();
    f.panel().activate(index);
    common::pump_until(TIMEOUT, || {
        cursor_at(&f) == Some((last.to_owned(), line_of(index)))
    });
    // A short list while shown, then a long one while hidden again.
    lemma_app::diagnostics_panel::reveal(&f.state);
    f.panel().set(problems[..3].to_vec(), &root);
    assert_eq!(rows(&f), 3);
    f.state.sidebar.show_page(lemma_app::window::PAGE_OUTLINE);
    f.panel().set(problems, &root);
    assert_eq!(rows(&f), 0);
    assert_eq!(row_widgets(&f), 0);
    lemma_app::diagnostics_panel::reveal(&f.state);
    common::pump_until(TIMEOUT, || rows(&f) == MAX_SECTION_ROWS + 1);
}

/// Only the rows of a file whose findings changed are replaced, but the headers of the others
/// follow: the section's count above its first file, the section's title when the first file
/// goes or another comes before it, and each file's own name and count where its rows moved.
fn headers_follow_other_files() {
    let files: Vec<(&str, &str)> = ["main.tex", "a.tex", "b.tex", "c.tex"]
        .iter()
        .map(|n| (*n, "Text.\n"))
        .collect();
    let f = fixture_with("problem-headers", &files, |c| c.lint.chktex = false);
    let set = |file: &str, n: u32| {
        let findings = (1..=n)
            .map(|line| Finding {
                problem: Problem {
                    path: f.path(file),
                    line: Some(line),
                    severity: Severity::Warning,
                    message: format!("Undefined reference ‘x{line}’"),
                    context: None,
                    source: DiagSource::Labels,
                },
                columns: None,
                code: None,
            })
            .collect();
        f.panel()
            .set_findings(DiagSource::Labels, &f.path(file), findings, None);
    };
    // Each header on screen, top to bottom: "References 6 / a.tex 2", "b.tex 1".
    let headers = || -> Vec<String> {
        let list = f.panel().list_view();
        let texts = |w: &gtk::Widget| -> String {
            let mut texts = Vec::new();
            let mut child = w.first_child();
            while let Some(c) = child {
                child = c.next_sibling();
                if let Ok(label) = c.downcast::<gtk::Label>() {
                    texts.push(label.text().to_string());
                }
            }
            texts.join(" ")
        };
        let mut found: Vec<(f32, String)> = widgets(list.upcast_ref())
            .into_iter()
            .filter(|w| w.has_css_class("lemma-problems-header") && w.is_mapped())
            .filter_map(|file| {
                let at = file.compute_point(&list, &gtk::graphene::Point::new(0.0, 0.0))?;
                let text = match file.prev_sibling().filter(|s| s.is_visible()) {
                    Some(section) => format!("{} / {}", texts(&section), texts(&file)),
                    None => texts(&file),
                };
                Some((at.y(), text))
            })
            .collect();
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        found.into_iter().map(|(_, text)| text).collect()
    };
    // The headers once a frame shows them (or what they are after a while).
    let expect = |expected: &[&str]| {
        let deadline = std::time::Instant::now() + TIMEOUT;
        while headers() != expected && std::time::Instant::now() < deadline {
            common::pump_for(Duration::from_millis(20));
        }
        assert_eq!(headers(), expected);
    };
    f.open("main.tex");
    lemma_app::diagnostics_panel::reveal(&f.state);
    set("a.tex", 2);
    set("b.tex", 1);
    set("c.tex", 3);
    expect(&["References 6 / a.tex 2", "b.tex 1", "c.tex 3"]);
    // b.tex's rows change: a.tex's header counts the section again.
    set("b.tex", 4);
    expect(&["References 9 / a.tex 2", "b.tex 4", "c.tex 3"]);
    // a.tex's go: the title moves to b.tex.
    set("a.tex", 0);
    expect(&["References 7 / b.tex 4", "c.tex 3"]);
    // They come back above the others, which move down a row without being replaced.
    set("a.tex", 1);
    expect(&["References 8 / a.tex 1", "b.tex 4", "c.tex 3"]);
}

/// `widget` and everything under it, breadth first.
fn widgets(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut out = vec![widget.clone()];
    let mut i = 0;
    while i < out.len() {
        let mut child = out[i].first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            out.push(c);
        }
        i += 1;
    }
    out
}

/// The rows the Problems page lists (the items of its list view).
fn rows(f: &Fixture) -> usize {
    f.panel()
        .list_view()
        .model()
        .map_or(0, |m| m.n_items() as usize)
}

/// The rows the Problems page has widgets for.
fn row_widgets(f: &Fixture) -> usize {
    widgets(f.panel().list_view().upcast_ref())
        .iter()
        .filter(|w| w.has_css_class("lemma-problem-row"))
        .count()
}

/// The texts of the file headers the Problems page shows (name, count).
fn headers(f: &Fixture) -> Vec<Vec<String>> {
    widgets(f.panel().list_view().upcast_ref())
        .iter()
        .filter(|w| w.has_css_class("lemma-problems-header") && w.is_mapped())
        .map(all_labels)
        .collect()
}

/// The files of a long thesis: the root and four chapters of 700 lines each.
const THESIS: [&str; 5] = [
    "main.tex",
    "chapters/c1.tex",
    "chapters/c2.tex",
    "chapters/c3.tex",
    "chapters/c4.tex",
];

/// `n` warnings and bad boxes spread over [`THESIS`], one in three a warning, sorted as a build
/// sorts them.
fn thesis_problems(f: &Fixture, n: u32) -> Vec<Problem> {
    let diagnostics: Vec<lemma_core::Diagnostic> = (0..n)
        .map(|i| {
            let line = i / 5 % 700 + 1;
            let (severity, message) = if i % 3 == 0 {
                (
                    Severity::Warning,
                    format!("Reference `r{i}' on page 2 undefined on input line {line}."),
                )
            } else {
                (
                    Severity::BadBox,
                    format!(
                        "Overfull \\hbox (3.2pt too wide) in paragraph at lines {line}--{line}"
                    ),
                )
            };
            lemma_core::Diagnostic {
                path: f.path(THESIS[(i % 5) as usize]),
                line: Some(line),
                severity,
                message,
                context: None,
                source: DiagSource::Tex,
            }
        })
        .collect();
    lemma_app::diagnostics_panel::problems_from(&diagnostics, &f.path("main.tex"), ".build")
}

/// A long thesis's build: 3000 warnings and bad boxes in five files. Prints what replacing the
/// problems costs on the main thread, with the Problems page hidden and shown: the `set` call,
/// then the main loop's longest step and its work in all until the next frame was drawn (the
/// frame's layout, snapshot and render included, and the open editor's marks and underlines;
/// under Broadway frames come about once a second, so the wait for one is not counted), and the
/// rows the list then holds (medians of 5). Release builds check that a hidden page lists no
/// rows and a shown one `MAX_SECTION_ROWS` and the line saying how many more there are, that
/// the call and the work after it take at most 150 ms with the page hidden (the editor's), that
/// showing the page adds at most 175 ms to them, and that no step takes over 120 ms with it
/// shown. Measured at a load of 6-9: 5 + 89 ms hidden, 44 + 167 ms shown (117 ms the page's),
/// with a longest step of 57 ms; at 10-15: 10 + 143 ms and 93 + 285 ms (225 ms), 118 ms. With
/// a list box row per problem: 242 ms the page's and a 126 ms step at 6-9; 460 ms and 251 ms
/// at 10-15 (before the rows were built lazily and capped, 0.35 s and 0.7 s).
fn perf_long_list() {
    let body = "A line of the thesis.\n".repeat(700);
    let files: Vec<(&str, &str)> = THESIS.iter().map(|n| (*n, body.as_str())).collect();
    let f = fixture_with("perf-problems", &files, |c| c.lint.chktex = false);
    f.open("main.tex");
    let root = f.path("main.tex");
    let problems = thesis_problems(&f, 3000);
    assert_eq!(problems.len(), 3000);
    let clock = f.state.window.frame_clock().unwrap();
    let painted = Rc::new(std::cell::Cell::new(0u64));
    let count = painted.clone();
    let handler = clock.connect_after_paint(move |_| count.set(count.get() + 1));
    let measure = |shown: bool| -> (Duration, Duration, Duration, usize) {
        if shown {
            lemma_app::diagnostics_panel::reveal(&f.state);
        } else {
            f.state.sidebar.show_page(lemma_app::window::PAGE_OUTLINE);
        }
        assert!(block_on(testmode::wait_for_frames(&f.state.window, 1)));
        #[cfg(not(debug_assertions))]
        const RUNS: usize = 5;
        #[cfg(debug_assertions)]
        const RUNS: usize = 1;
        let (mut set, mut longest, mut work) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..RUNS {
            common::pump_for(Duration::from_millis(100));
            let replacement = problems.clone();
            let frames = painted.get();
            let started = std::time::Instant::now();
            f.panel().set(replacement, &root);
            set.push(started.elapsed());
            f.state.window.queue_draw();
            let (mut step, mut total) = (Duration::ZERO, Duration::ZERO);
            let deadline = std::time::Instant::now() + TIMEOUT;
            while painted.get() == frames {
                assert!(std::time::Instant::now() < deadline, "no frame");
                let t = common::timed_iteration();
                step = step.max(t);
                total += t;
                std::thread::sleep(Duration::from_micros(200));
            }
            longest.push(step);
            work.push(total);
        }
        set.sort();
        longest.sort();
        work.sort();
        let mid = RUNS / 2;
        (set[mid], longest[mid], work[mid], rows(&f))
    };
    let (hidden_set, hidden_step, hidden_work, hidden_rows) = measure(false);
    let (shown_set, shown_step, shown_work, shown_rows) = measure(true);
    clock.disconnect(handler);
    println!(
        "perf_problems_long_list: 3000 problems, medians of 5: hidden page: set {hidden_set:.2?}, \
         then longest step {hidden_step:.2?}, work {hidden_work:.2?}, {hidden_rows} rows; shown \
         page: set {shown_set:.2?}, then longest step {shown_step:.2?}, work {shown_work:.2?}, \
         {shown_rows} rows"
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: budgets not checked)");
        return;
    }
    let max_rows = lemma_app::diagnostics_panel::MAX_SECTION_ROWS + 1;
    assert_eq!(hidden_rows, 0, "a hidden page lists no rows");
    assert_eq!(
        shown_rows, max_rows,
        "MAX_SECTION_ROWS rows and the line after them"
    );
    let hidden = hidden_set + hidden_work;
    let shown = shown_set + shown_work;
    assert!(hidden <= Duration::from_millis(150), "hidden: {hidden:?}");
    // The page's own part: what showing it adds.
    let page = shown.saturating_sub(hidden);
    assert!(
        page <= Duration::from_millis(175),
        "the shown page's part: {page:?} ({shown:?} against {hidden:?} hidden)"
    );
    assert!(
        shown_step <= Duration::from_millis(120),
        "shown, the longest step: {shown_step:?}"
    );
}

/// A long book's log: 24 000 diagnostics in 300 files (as `problems_from` gets them after a
/// build, off the main thread, while the PDF waits). Prints the median and maximum of 5 calls;
/// release builds check that the median is at most 60 ms (measured 39 ms at a load of 10-15;
/// 693 ms when each diagnostic's path was canonicalized, and the problems sorted by comparing
/// paths).
fn perf_problems_from_many_files() {
    let dir = common::temp_dir("perf-problems-from");
    let root = dir.join("main.tex");
    std::fs::write(&root, "x\n").unwrap();
    let files: Vec<PathBuf> = (0..300)
        .map(|i| {
            let path = dir.join(format!("chapters/c{i}.tex"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x\n").unwrap();
            path
        })
        .collect();
    let diagnostics: Vec<lemma_core::Diagnostic> = (0..24_000u32)
        .map(|i| lemma_core::Diagnostic {
            path: files[(i % 300) as usize].clone(),
            line: Some(i / 300 + 1),
            severity: if i % 4 == 0 {
                Severity::Warning
            } else {
                Severity::BadBox
            },
            message: format!("Overfull \\hbox (1.0pt too wide) in paragraph at lines {i}--{i}"),
            context: None,
            source: DiagSource::Tex,
        })
        .collect();
    #[cfg(not(debug_assertions))]
    const RUNS: usize = 5;
    #[cfg(debug_assertions)]
    const RUNS: usize = 1;
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            let started = std::time::Instant::now();
            let problems =
                lemma_app::diagnostics_panel::problems_from(&diagnostics, &root, ".build");
            let elapsed = started.elapsed();
            assert_eq!(problems.len(), diagnostics.len());
            elapsed
        })
        .collect();
    times.sort();
    let mid = RUNS / 2;
    println!(
        "perf_problems_from_many_files: 24000 diagnostics in 300 files: median {:.2?}, max \
         {:.2?}",
        times[mid],
        times[RUNS - 1]
    );
    if !cfg!(debug_assertions) {
        assert!(times[mid] <= Duration::from_millis(60), "{times:?}");
    }
}

/// A copy of the `proj` fixture.
fn proj(name: &str) -> Fixture {
    let src = common::fixtures().join("proj");
    let main = std::fs::read_to_string(src.join("main.tex")).unwrap();
    let chapter = std::fs::read_to_string(src.join("chapters/yoneda.tex")).unwrap();
    let bib = std::fs::read_to_string(src.join("refs.bib")).unwrap();
    fixture_with(
        name,
        &[
            ("main.tex", &main),
            ("chapters/yoneda.tex", &chapter),
            ("refs.bib", &bib),
        ],
        |c| c.lint.chktex = false,
    )
}

/// `texcount ARGS` in `dir` with `stdin`: its first number.
fn direct_texcount(dir: &Path, args: &[&str], stdin: Option<&str>) -> u64 {
    let mut child = Command::new("texcount")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    if let Some(text) = stdin {
        input.write_all(text.as_bytes()).unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    wordcount::parse_single(&String::from_utf8_lossy(&out.stdout)).unwrap()
}

fn word_count() {
    if !have("texcount", "-v") {
        return;
    }
    let f = proj("wordcount");
    let root = f.path("main.tex");
    assert!(
        !f.state.status.word_count.is_visible(),
        "hidden before a count"
    );
    wordcount::count_now(&f.state, &root);
    f.wait_count(1);
    let direct = direct_texcount(&f.dir, &["-1", "-sum", "-merge", "main.tex"], None);
    let (counted_root, count) = wordcount::last_count(&f.state).unwrap();
    assert_eq!(counted_root, root);
    assert_eq!(count.total, direct);
    assert!(!count.errors);
    assert_eq!(
        wordcount::status_text(&f.state),
        Some(wordcount::words_label(direct))
    );
    assert!(f.state.status.word_count.is_visible());
    // The breakdown: one row per section, with clean titles, adding up to the total.
    let titles: Vec<&str> = count.sections.iter().map(|s| s.title.as_str()).collect();
    assert!(titles.contains(&"Introduction"), "{titles:?}");
    assert!(titles.contains(&"The Yoneda lemma"), "{titles:?}");
    assert_eq!(count.sections.iter().map(|s| s.words).sum::<u64>(), direct);
    let popover = wordcount::popover(&f.state).unwrap();
    popover.popup();
    common::pump_until(TIMEOUT, || popover.is_visible());
    let labels: Vec<String> = all_labels(&popover);
    assert!(labels.iter().any(|l| l == "Introduction"), "{labels:?}");
    assert!(
        labels.iter().any(|l| *l == wordcount::words_label(direct)),
        "{labels:?}"
    );
    popover.popdown();
}

fn all_labels(widget: &impl IsA<gtk::Widget>) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![widget.clone().upcast::<gtk::Widget>()];
    while let Some(w) = stack.pop() {
        if let Ok(l) = w.clone().downcast::<gtk::Label>() {
            out.push(l.text().to_string());
        }
        let mut c = w.first_child();
        while let Some(x) = c {
            c = x.next_sibling();
            stack.push(x);
        }
    }
    out
}

fn word_count_selection() {
    if !have("texcount", "-v") {
        return;
    }
    let f = proj("wordcount-selection");
    let editor = f.open("main.tex");
    // The shown root is counted before any build.
    f.wait_count(1);
    assert!(wordcount::last_count(&f.state).is_some());
    let buffer = editor.buffer();
    let start = buffer.iter_at_line(38).unwrap();
    let end = buffer.iter_at_line(47).unwrap();
    buffer.select_range(&start, &end);
    let selected = buffer.text(&start, &end, false).to_string();
    wordcount::show(&f.state);
    common::pump_until(TIMEOUT, || wordcount::selection_count(&f.state).is_some());
    let direct = direct_texcount(&f.dir, &["-1", "-sum", "-utf8", "-"], Some(&selected));
    assert_eq!(wordcount::selection_count(&f.state), Some(Ok(direct)));
    assert!(direct > 10, "{direct}");
    let popover = wordcount::popover(&f.state).unwrap();
    assert!(popover.is_visible());
    common::pump_until(TIMEOUT, || {
        all_labels(&popover)
            .iter()
            .any(|l| *l == format!("Selection: {}", wordcount::words_label(direct)))
    });
    popover.popdown();
}

fn word_count_after_build() {
    if !have("texcount", "-v") || !have("latexmk", "-v") {
        return;
    }
    let f = proj("wordcount-build");
    // Not a root: nothing is counted when it is shown.
    let editor = f.open("chapters/yoneda.tex");
    common::pump_for(Duration::from_millis(200));
    assert_eq!(wordcount::runs(&f.state), 0);
    let _ = editor;
    let build = f.state.build.get().unwrap();
    let finished = Rc::new(std::cell::Cell::new(false));
    let done = finished.clone();
    build.connect_finished(move |_| done.set(true));
    f.state.request_build(Reason::Manual);
    common::pump_until(Duration::from_secs(120), || finished.get());
    f.wait_count(1);
    let direct = direct_texcount(&f.dir, &["-1", "-sum", "-merge", "main.tex"], None);
    assert_eq!(wordcount::last_count(&f.state).unwrap().1.total, direct);
    assert_eq!(
        wordcount::status_text(&f.state),
        Some(wordcount::words_label(direct))
    );
}

/// A texcount stand-in in `dir` that appends its arguments to `log` and prints a count of 42
/// words; with `hold`, it writes its process id to `log` and sleeps for a minute instead.
fn fake_texcount(dir: &Path, log: &Path, hold: bool) -> PathBuf {
    let script = dir.join("texcount");
    let body = if hold {
        format!("echo $$ > '{}'\nexec sleep 60\n", log.display())
    } else {
        format!(
            "echo \"$@\" >> '{}'\necho 'Sum count: 42'\necho 'Words in text: 42'\n",
            log.display()
        )
    };
    std::fs::write(&script, format!("#!/bin/sh\n{body}")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

/// A project over `AUTO_MAX_BYTES` whose root is small: when the root is first shown, the
/// project index knows only the root, but the size counts the chapters it includes (read from
/// disk), so texcount does not run until the item is clicked.
fn word_count_large_project() {
    if !cfg!(unix) {
        return;
    }
    let chapter = "Some words of a long chapter.\n".repeat(20_000);
    let f = fixture_with(
        "wordcount-large",
        &[
            (
                "main.tex",
                "\\documentclass{book}\n\\begin{document}\n\\include{ch1}\n\\include{ch2}\n\
                 \\end{document}\n",
            ),
            ("ch1.tex", &chapter),
            ("ch2.tex", &chapter),
        ],
        |c| c.lint.chktex = false,
    );
    let log = f.dir.join("texcount.log");
    wordcount::set_program(&f.state, &fake_texcount(&f.dir, &log, false));
    f.open("main.tex");
    f.wait_count(1);
    assert_eq!(
        wordcount::status_text(&f.state).as_deref(),
        Some("Count Words")
    );
    assert!(
        !log.exists(),
        "texcount ran automatically on a large project"
    );
    // A click counts.
    let popover = wordcount::popover(&f.state).unwrap();
    popover.popup();
    f.wait_count(2);
    assert!(log.exists(), "the click ran texcount");
    assert_eq!(
        wordcount::status_text(&f.state),
        Some(wordcount::words_label(42))
    );
    popover.popdown();
}

/// The popover of a large project counts on a click; when texcount prints no count (a broken
/// installation), the popover says so instead of "Counting words…" for as long as it is open.
fn word_count_fails_in_the_popover() {
    if !cfg!(unix) {
        return;
    }
    let chapter = "Some words of a long chapter.\n".repeat(20_000);
    let f = fixture_with(
        "wordcount-fails",
        &[
            (
                "main.tex",
                "\\documentclass{book}\n\\begin{document}\n\\include{ch1}\n\\include{ch2}\n\
                 \\end{document}\n",
            ),
            ("ch1.tex", &chapter),
            ("ch2.tex", &chapter),
        ],
        |c| c.lint.chktex = false,
    );
    let script = f.dir.join("texcount");
    std::fs::write(
        &script,
        "#!/bin/sh\necho 'Can'\\''t locate Text/Wrap.pm'\nexit 2\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    wordcount::set_program(&f.state, &script);
    f.open("main.tex");
    f.wait_count(1);
    assert_eq!(
        wordcount::status_text(&f.state).as_deref(),
        Some("Count Words")
    );
    let popover = wordcount::popover(&f.state).unwrap();
    popover.popup();
    common::pump_until(TIMEOUT, || popover.is_visible());
    f.wait_count(2);
    let labels = all_labels(&popover);
    assert!(!labels.iter().any(|l| l == "Counting words…"), "{labels:?}");
    assert!(
        labels
            .iter()
            .any(|l| l.starts_with("Could not count the words: texcount failed")),
        "{labels:?}"
    );
    // The item still offers to count.
    assert_eq!(
        wordcount::status_text(&f.state).as_deref(),
        Some("Count Words")
    );
    popover.popdown();
}

/// Closing the window kills a texcount that is still counting.
fn word_count_stops_with_the_window() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let f = proj("wordcount-stop");
    let log = f.dir.join("texcount.pid");
    wordcount::set_program(&f.state, &fake_texcount(&f.dir, &log, true));
    wordcount::count_now(&f.state, &f.path("main.tex"));
    common::pump_until(TIMEOUT, || {
        std::fs::read_to_string(&log).is_ok_and(|s| s.ends_with('\n'))
    });
    let pid = std::fs::read_to_string(&log).unwrap().trim().to_owned();
    let proc = PathBuf::from(format!("/proc/{pid}"));
    assert!(proc.exists(), "texcount runs");
    // The window goes (its `destroy` comes with the last reference).
    drop(f);
    common::pump_until(Duration::from_secs(5), || !proc.exists());
}

fn word_count_hidden() {
    let f = proj("wordcount-hidden");
    let root = f.path("main.tex");
    wordcount::set_program(&f.state, Path::new("/nonexistent/lemma-test-texcount"));
    wordcount::count_now(&f.state, &root);
    f.wait_count(1);
    assert!(!f.state.status.word_count.is_visible());
    assert_eq!(wordcount::status_text(&f.state), None);
    if !have("texcount", "-v") {
        return;
    }
    // `[status] word_count = false` hides a count that exists.
    wordcount::set_program(&f.state, Path::new("texcount"));
    wordcount::count_now(&f.state, &root);
    f.wait_count(2);
    assert!(f.state.status.word_count.is_visible());
    let mut config = (*f.state.config.get()).clone();
    config.status.word_count = false;
    f.state.set_config(Rc::new(config.clone()));
    assert!(!f.state.status.word_count.is_visible());
    config.status.word_count = true;
    f.state.set_config(Rc::new(config));
    assert!(f.state.status.word_count.is_visible());
}

mod regress_b {
    //! Regression tests for verified M1 defects in builds and diagnostics (review area B). Each test
    //! fails until its defect is fixed.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_regress_b`. Tests that
    //! build need latexmk and print `SKIP` without it.

    use super::common;

    use super::common::Canonical as _;

    use adw::prelude::*;
    use lemma_app::build_ui::Reason;
    use lemma_app::diagnostics_panel::ERROR_CATEGORY;
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_build::{BuildOutcome, BuildStatus};
    use lemma_config::Config;
    use lemma_core::{ProjectRoot, Severity};
    use sourceview5::prelude::*;
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    pub(super) const TESTS: &[common::Test] = &[
        (
            "regress_invalid_key_override_keeps_default_accels",
            regress_invalid_key_override_keeps_default_accels,
        ),
        (
            "regress_diag_marks_follow_edits_made_during_the_build",
            regress_diag_marks_follow_edits_made_during_the_build,
        ),
        (
            "regress_problem_click_goes_to_the_marked_line",
            regress_problem_click_goes_to_the_marked_line,
        ),
        (
            "regress_include_with_dot_slash_builds",
            regress_include_with_dot_slash_builds,
        ),
        (
            "regress_latin1_root_builds_when_not_open",
            regress_latin1_root_builds_when_not_open,
        ),
        (
            "regress_remembered_root_stays_in_its_project",
            regress_remembered_root_stays_in_its_project,
        ),
        (
            "regress_stop_cancels_a_request_being_prepared",
            regress_stop_cancels_a_request_being_prepared,
        ),
        (
            "regress_fifo_input_does_not_wedge_root_detection",
            regress_fifo_input_does_not_wedge_root_detection,
        ),
        (
            "regress_saving_the_bib_builds_its_document",
            regress_saving_the_bib_builds_its_document,
        ),
        (
            "regress_status_bar_names_the_earlier_pdf",
            regress_status_bar_names_the_earlier_pdf,
        ),
        (
            "regress_marks_follow_edits_in_a_reopened_file",
            regress_marks_follow_edits_in_a_reopened_file,
        ),
    ];

    const TIMEOUT: Duration = Duration::from_secs(20);
    const BUILD_TIMEOUT: Duration = Duration::from_secs(180);

    fn have_latexmk() -> bool {
        let found = Command::new("latexmk")
            .arg("-v")
            .output()
            .is_ok_and(|o| o.status.success());
        if !found {
            println!("  SKIP: latexmk is not installed");
        }
        found
    }

    /// A copy of the sources of `tests/fixtures/proj`.
    fn copy_proj(name: &str) -> PathBuf {
        let dir = common::temp_dir(name);
        let src = common::fixtures().join("proj");
        std::fs::create_dir_all(dir.join("chapters")).unwrap();
        for file in ["main.tex", "refs.bib", "chapters/yoneda.tex"] {
            std::fs::copy(src.join(file), dir.join(file)).unwrap();
        }
        dir.canonical().unwrap()
    }

    /// Writes `files` (relative path, bytes) into a fresh test directory.
    fn write_project(name: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let dir = common::temp_dir(name);
        for (file, bytes) in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        dir.canonical().unwrap()
    }

    fn config(on_save: bool) -> Config {
        let mut config = Config::default();
        config.build.on_save = on_save;
        config
    }

    /// A scripted window (never blocks on a dialog) whose project root is `dir`.
    fn window(dir: &Path, config: Config) -> Rc<WindowState> {
        let workspace = Workspace::new(ProjectRoot::new(dir).unwrap());
        let state = WindowState::new(
            &common::application(),
            Rc::new(config),
            None,
            workspace,
            true,
        );
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        state
    }

    fn open(state: &Rc<WindowState>, path: &Path) -> Rc<lemma_app::editor::Editor> {
        glib::MainContext::default()
            .block_on(state.open_file(path))
            .expect("open the document")
    }

    /// Records every finished build of `state`.
    fn outcomes(state: &WindowState) -> Rc<RefCell<Vec<BuildOutcome>>> {
        let outcomes = Rc::new(RefCell::new(Vec::new()));
        let seen = outcomes.clone();
        state
            .build
            .get()
            .unwrap()
            .connect_finished(move |o| seen.borrow_mut().push(o.clone()));
        outcomes
    }

    /// Pumps the main loop until `done` or `limit`; whether `done` became true.
    fn pump_while_not(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + limit;
        while !done() {
            if Instant::now() >= deadline {
                return false;
            }
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    /// 0-based lines of `buffer` that carry an error mark.
    fn error_mark_lines(buffer: &sourceview5::Buffer) -> Vec<i32> {
        (0..buffer.line_count())
            .filter(|&l| {
                !buffer
                    .source_marks_at_line(l, Some(ERROR_CATEGORY))
                    .is_empty()
            })
            .collect()
    }

    /// 0-based line of the first occurrence of `needle`.
    fn line_of(buffer: &sourceview5::Buffer, needle: &str) -> Option<i32> {
        let text = buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), true)
            .to_string();
        text.lines()
            .position(|l| l.contains(needle))
            .map(|l| l as i32)
    }

    const UNDEFINED: &str = "\\undefinedcommand ";

    /// B14: an unparsable `[keys]` override of `win.stop-build` (likewise `win.sync-forward`,
    /// `win.pdf-invert`) leaves the action with no accelerator at all; app and review actions keep
    /// their default in the same case.
    fn regress_invalid_key_override_keeps_default_accels() {
        let app = common::application();
        let mut config = config(false);
        for action in ["win.stop-build", "win.sync-forward", "win.pdf-invert"] {
            app.set_accels_for_action(action, &[]);
            config
                .keys
                .bindings
                .insert(action.into(), "Ctrl+Alt+J".into());
        }
        assert!(
            gtk::accelerator_parse("Ctrl+Alt+J").is_none(),
            "precondition: the override is invalid"
        );
        lemma_app::app::set_accels(&app, &config.keys);
        let dir = common::temp_dir("accels");
        let state = window(&dir, config);
        // Compared as parsed chords: GTK reports `<Control><Shift>i` as `<Shift><Control>i`.
        let parse = |accel: &str| gtk::accelerator_parse(accel).expect("a valid accelerator");
        let got: Vec<(&str, Vec<_>)> = ["win.stop-build", "win.sync-forward", "win.pdf-invert"]
            .into_iter()
            .map(|a| {
                (
                    a,
                    app.accels_for_action(a).iter().map(|s| parse(s)).collect(),
                )
            })
            .collect();
        state.window.destroy();
        lemma_app::app::set_accels(&app, &lemma_config::KeysCfg::default());
        assert_eq!(
            got,
            vec![
                ("win.stop-build", vec![parse("<Shift>F5")]),
                ("win.sync-forward", vec![parse("<Control><Alt>j")]),
                ("win.pdf-invert", vec![parse("<Control><Shift>i")]),
            ],
            "an invalid override must be ignored, keeping the default"
        );
    }

    /// B2/B4: lines added above an error while latexmk runs are not accounted for: the error's
    /// gutter mark (and underline) lands on the line number the saved snapshot had.
    fn regress_diag_marks_follow_edits_made_during_the_build() {
        if !have_latexmk() {
            return;
        }
        let dir = copy_proj("drift-during");
        let state = window(&dir, config(true));
        let editor = open(&state, &dir.join("main.tex"));
        let build = state.build.get().unwrap();
        let outcomes = outcomes(&state);
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.iter_at_line(65).unwrap(), UNDEFINED);
        state.save_document(editor.document());
        common::pump_until(TIMEOUT, || build.is_running());
        // The user keeps typing while the build runs: three new lines at the top.
        buffer.insert(&mut buffer.start_iter(), "%\n%\n%\n");
        common::pump_until(BUILD_TIMEOUT, || !outcomes.borrow().is_empty());
        let problems = build.diagnostics().problems();
        assert!(
            problems
                .iter()
                .any(|p| p.line == Some(66) && p.severity == Severity::Error),
            "precondition: the build reports the error at the saved line 66: {problems:#?}"
        );
        let text_line = line_of(buffer, UNDEFINED.trim()).unwrap();
        let marks = error_mark_lines(buffer);
        state.window.destroy();
        assert_eq!(
            text_line, 68,
            "precondition: the error text moved down 3 lines"
        );
        assert_eq!(
            marks,
            vec![text_line],
            "the error mark must sit on the line holding the error text (0-based {text_line})"
        );
    }

    /// B2/B16: after an edit above an error the gutter mark follows the text, but activating the
    /// problem in the Problems list jumps to the build's stale line number.
    fn regress_problem_click_goes_to_the_marked_line() {
        if !have_latexmk() {
            return;
        }
        let dir = copy_proj("drift-after");
        let state = window(&dir, config(true));
        let editor = open(&state, &dir.join("main.tex"));
        let build = state.build.get().unwrap();
        let outcomes = outcomes(&state);
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.iter_at_line(65).unwrap(), UNDEFINED);
        state.save_document(editor.document());
        common::pump_until(BUILD_TIMEOUT, || !outcomes.borrow().is_empty());
        let problems = build.diagnostics().problems();
        let index = problems
            .iter()
            .position(|p| p.line == Some(66) && p.severity == Severity::Error)
            .unwrap_or_else(|| panic!("precondition: an error at line 66: {problems:#?}"));
        // One new line at the top, after the build.
        buffer.insert(&mut buffer.start_iter(), "%\n");
        let marks = error_mark_lines(buffer);
        assert_eq!(marks, vec![66], "precondition: the mark followed the text");
        buffer.place_cursor(&buffer.start_iter());
        build.diagnostics().activate(index);
        let moved = pump_while_not(TIMEOUT, || {
            buffer.iter_at_mark(&buffer.get_insert()).line() != 0
        });
        let cursor = buffer.iter_at_mark(&buffer.get_insert()).line();
        state.window.destroy();
        assert!(moved, "activating the problem did not move the cursor");
        assert_eq!(
            cursor, 66,
            "activating the problem must go to the marked line (0-based 66), not the build's line"
        );
    }

    /// B3: `\include{./chapters/intro}` (a leading `./`) yields no mirror directory, so TeX cannot
    /// write `.build/chapters/intro.aux` and the build fails.
    fn regress_include_with_dot_slash_builds() {
        if !have_latexmk() {
            return;
        }
        let dir = write_project(
            "include-dot",
            &[
                (
                    "main.tex",
                    b"\\documentclass{article}\n\\begin{document}\n\\include{./chapters/intro}\n\\end{document}\n",
                ),
                ("chapters/intro.tex", b"Hello from an included chapter.\n"),
            ],
        );
        let state = window(&dir, config(false));
        open(&state, &dir.join("main.tex"));
        let outcomes = outcomes(&state);
        state.build.get().unwrap().request(Reason::Manual);
        common::pump_until(BUILD_TIMEOUT, || !outcomes.borrow().is_empty());
        let outcome = outcomes.borrow()[0].clone();
        let problems = state.build.get().unwrap().diagnostics().problems();
        state.window.destroy();
        assert_eq!(
            outcome.status,
            BuildStatus::Success,
            "problems: {:?}",
            problems.iter().map(|p| &p.message).collect::<Vec<_>>()
        );
    }

    /// B6: a Latin-1 main document that is not open is read as strict UTF-8, so detection says it
    /// "does not exist" and nothing is built.
    fn regress_latin1_root_builds_when_not_open() {
        if !have_latexmk() {
            return;
        }
        let dir = write_project(
            "latin1",
            &[
                (
                    "main.tex",
                    b"\\documentclass{article}\n\\usepackage[latin1]{inputenc}\n\\begin{document}\nCaf\xe9.\n\\input{chapters/a}\n\\end{document}\n",
                ),
                (
                    "chapters/a.tex",
                    b"% !TEX root = ../main.tex\nSome text.\n",
                ),
            ],
        );
        let state = window(&dir, config(false));
        open(&state, &dir.join("chapters/a.tex"));
        let build = state.build.get().unwrap();
        let outcomes = outcomes(&state);
        build.request(Reason::Manual);
        common::pump_until(BUILD_TIMEOUT, || !build.is_busy());
        let status = state.status.build.text().to_string();
        let built = outcomes.borrow().len();
        state.window.destroy();
        assert_eq!(built, 1, "no build ran; status bar: {status:?}");
    }

    /// B7: the window's remembered root applies to any file without a detectable root, even in an
    /// unrelated directory: saving `B/notes.tex` builds project A.
    fn regress_remembered_root_stays_in_its_project() {
        if !have_latexmk() {
            return;
        }
        let dir = write_project(
            "remembered",
            &[
                (
                    "A/main.tex",
                    b"\\documentclass{article}\n\\begin{document}\nProject A.\n\\end{document}\n",
                ),
                ("B/notes.tex", b"Some unrelated notes.\n"),
            ],
        );
        let state = window(&dir.join("A"), config(false));
        open(&state, &dir.join("A/main.tex"));
        let build = state.build.get().unwrap();
        let outcomes = outcomes(&state);
        build.request(Reason::Manual);
        common::pump_until(BUILD_TIMEOUT, || !outcomes.borrow().is_empty());
        assert_eq!(build.root(), Some(dir.join("A/main.tex")));

        open(&state, &dir.join("B/notes.tex"));
        build.request(Reason::Save);
        common::pump_until(BUILD_TIMEOUT, || !build.is_busy());
        let status = state.status.build.text().to_string();
        let builds = outcomes.borrow().len();
        state.window.destroy();
        assert_eq!(
            builds,
            1,
            "saving B/notes.tex built {:?}; status bar: {status:?}",
            dir.join("A/main.tex")
        );
    }

    /// B13: Stop while a request is still saving or detecting does not cancel it; its build starts
    /// afterwards.
    fn regress_stop_cancels_a_request_being_prepared() {
        if !have_latexmk() {
            return;
        }
        let dir = write_project(
            "stop-preparing",
            &[(
                "main.tex",
                b"\\documentclass{article}\n\\begin{document}\nHello.\n\\end{document}\n",
            )],
        );
        let state = window(&dir, config(false));
        open(&state, &dir.join("main.tex"));
        let build = state.build.get().unwrap();
        let outcomes = outcomes(&state);
        build.request(Reason::Manual);
        assert!(
            build.is_busy() && !build.is_running(),
            "precondition: preparing"
        );
        WidgetExt::activate_action(&state.window, "win.stop-build", None).unwrap();
        let mut started = false;
        common::pump_until(BUILD_TIMEOUT, || {
            started |= build.is_running();
            !build.is_busy()
        });
        let builds = outcomes.borrow().len();
        state.window.destroy();
        assert!(
            !started && builds == 0,
            "Stop was ignored: a build started (finished builds: {builds})"
        );
    }

    /// B15: root detection reads `\input` targets with an unbounded `read_to_string` and no
    /// regular-file check (`metadata().len()` is 0 for a FIFO, /dev/zero, …). A FIFO blocks the
    /// jobs thread forever: the request stays "preparing" and no build ever starts.
    fn regress_fifo_input_does_not_wedge_root_detection() {
        if !have_latexmk() {
            return;
        }
        let dir = write_project(
            "fifo",
            &[(
                "main.tex",
                b"\\documentclass{article}\n\\begin{document}\n\\input{ch}\n\\end{document}\n",
            )],
        );
        let fifo = dir.join("ch.tex");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success(), "mkfifo");
        let state = window(&dir, config(false));
        open(&state, &dir.join("main.tex"));
        let build = state.build.get().unwrap();
        build.request(Reason::Manual);
        // Detection is done once a build runs (TeX may then block on the FIFO; that is latexmk's
        // timeout's business) or the request ended.
        let detected = pump_while_not(Duration::from_secs(15), || {
            build.is_running() || !build.is_busy()
        });
        // Clean up either way: release a reader blocked in open(), replace the FIFO by a file and
        // stop any build.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo);
        }
        std::fs::remove_file(&fifo).unwrap();
        std::fs::write(&fifo, "Chapter.\n").unwrap();
        let _ = pump_while_not(Duration::from_secs(5), || build.is_running());
        build.stop();
        let _ = pump_while_not(Duration::from_secs(30), || !build.is_busy());
        state.window.destroy();
        assert!(
            detected,
            "root detection was still blocked on the FIFO ch.tex after 15 s"
        );
    }

    /// B18: with refs.bib as the active file, root detection ignores `\bibliography{refs}`, so a
    /// save of the .bib file builds nothing.
    fn regress_saving_the_bib_builds_its_document() {
        if !have_latexmk() {
            return;
        }
        let dir = write_project(
            "bib",
            &[
                (
                    "main.tex",
                    b"\\documentclass{article}\n\\begin{document}\nSee \\cite{knuth}.\n\\bibliographystyle{plain}\n\\bibliography{refs}\n\\end{document}\n",
                ),
                (
                    "refs.bib",
                    b"@book{knuth, author = {D. Knuth}, title = {TAOCP}, publisher = {AW}, year = {1968}}\n",
                ),
            ],
        );
        let state = window(&dir, config(true));
        open(&state, &dir.join("refs.bib"));
        let build = state.build.get().unwrap();
        let outcomes = outcomes(&state);
        build.request(Reason::Save);
        common::pump_until(BUILD_TIMEOUT, || !build.is_busy());
        let status = state.status.build.text().to_string();
        let builds = outcomes.borrow().len();
        let root = build.root();
        state.window.destroy();
        assert_eq!(
            builds, 1,
            "saving refs.bib built nothing; status bar: {status:?}"
        );
        assert_eq!(root, Some(dir.join("main.tex")));
    }

    /// Known item: while the preview shows the PDF an earlier session built and this session has not
    /// built yet, the status bar said "Not built".
    fn regress_status_bar_names_the_earlier_pdf() {
        let dir = write_project(
            "earlier-pdf",
            &[(
                "main.tex",
                b"\\documentclass{article}\n\\begin{document}\nHello.\n\\end{document}\n",
            )],
        );
        let pdf = dir.join(".build/main.pdf");
        std::fs::create_dir_all(dir.join(".build")).unwrap();
        std::fs::copy(common::fixtures().join("proj/main.pdf"), &pdf).unwrap();
        let state = window(&dir, config(false));
        open(&state, &dir.join("main.tex"));
        let controller = state.pdf.get().unwrap();
        let shown = pump_while_not(TIMEOUT, || {
            controller.pdf().is_some() && state.status.build.text() != "Not built"
        });
        let status = state.status.build.text().to_string();
        let requested = controller.requested_pdf();
        state.window.destroy();
        assert_eq!(
            requested,
            Some(pdf),
            "precondition: the earlier PDF is shown"
        );
        assert!(
            shown && status.starts_with("PDF from "),
            "status bar: {status:?}"
        );
    }

    /// B2: a file edited (and saved) after the build, closed and opened again gets its marks on the
    /// moved lines: the reopened document is followed from where the old one left off.
    fn regress_marks_follow_edits_in_a_reopened_file() {
        if !have_latexmk() {
            return;
        }
        let dir = copy_proj("drift-reopen");
        let state = window(&dir, config(false));
        let main = dir.join("main.tex");
        let editor = open(&state, &main);
        let build = state.build.get().unwrap();
        let outcomes = outcomes(&state);
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.iter_at_line(65).unwrap(), UNDEFINED);
        build.request(Reason::Manual);
        common::pump_until(BUILD_TIMEOUT, || !outcomes.borrow().is_empty());
        assert!(
            build
                .diagnostics()
                .problems()
                .iter()
                .any(|p| p.line == Some(66) && p.severity == Severity::Error),
            "precondition: an error at line 66"
        );
        // Two lines more at the top, saved (no build), then the tab is closed and reopened.
        buffer.insert(&mut buffer.start_iter(), "%\n%\n");
        let doc = editor.document().clone();
        glib::MainContext::default()
            .block_on(doc.save())
            .expect("save main.tex");
        state.close_editor(&editor, false);
        drop((editor, doc));
        common::pump_until(TIMEOUT, || state.editors().is_empty());
        let reopened = open(&state, &main);
        let buffer = reopened.buffer();
        let text_line = line_of(buffer, UNDEFINED.trim()).unwrap();
        let marks = error_mark_lines(buffer);
        state.window.destroy();
        assert_eq!(
            text_line, 67,
            "precondition: the error text moved down 2 lines"
        );
        assert_eq!(
            marks,
            vec![text_line],
            "the error mark must follow the saved edit"
        );
    }
}

mod regress_b_unit {
    //! Regression tests for verified M1 defects in the Problems list's data (review area B) that
    //! need no display. Each test fails until its defect is fixed. GTK behaviour is covered by
    //! `gtk_regress_b.rs`.

    use super::common;

    pub(super) const TESTS: &[common::Test] = &[
        (
            "regress_outdir_dot_keeps_lines_of_source_diagnostics",
            regress_outdir_dot_keeps_lines_of_source_diagnostics,
        ),
        (
            "regress_errors_are_listed_before_other_files_warnings",
            regress_errors_are_listed_before_other_files_warnings,
        ),
    ];

    use lemma_app::diagnostics_panel::problems_from;
    use lemma_core::{DiagSource, Diagnostic, Severity};
    use std::path::{Path, PathBuf};

    fn diag(path: &Path, line: Option<u32>, severity: Severity, message: &str) -> Diagnostic {
        Diagnostic {
            path: path.to_path_buf(),
            line,
            severity,
            message: message.into(),
            context: None,
            source: DiagSource::Tex,
        }
    }

    /// A project directory with `main.tex` and `chapters/a.tex` (canonical paths).
    fn project(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("lemma-regress-b-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chapters")).expect("mkdir");
        std::fs::write(dir.join("main.tex"), "x\n").expect("write");
        std::fs::write(dir.join("chapters/a.tex"), "x\n").expect("write");
        dir.canonicalize().expect("canonical")
    }

    /// B5: with `[build] outdir = "."` (output next to the sources) every source file lies "under
    /// the output directory", so every diagnostic is treated as generated: it loses its line and is
    /// moved to the root (no gutter mark, no underline, no line in the list).
    fn regress_outdir_dot_keeps_lines_of_source_diagnostics() {
        let dir = project("outdir-dot");
        let root = dir.join("main.tex");
        let chapter = dir.join("chapters/a.tex");
        let diagnostics = vec![
            diag(
                &root,
                Some(66),
                Severity::Error,
                "Undefined control sequence.",
            ),
            diag(&chapter, Some(3), Severity::Warning, "Reference undefined"),
        ];
        for outdir in [".", "./"] {
            let problems = problems_from(&diagnostics, &root, outdir);
            let got: Vec<(PathBuf, Option<u32>)> =
                problems.iter().map(|p| (p.path.clone(), p.line)).collect();
            assert_eq!(
                got,
                vec![(root.clone(), Some(66)), (chapter.clone(), Some(3))],
                "outdir {outdir:?}: {problems:#?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B17: the build-stopping error in an `\input` chapter is listed after all of the root's
    /// warnings, so "Show" in the "Build failed: 1 error" toast opens a page whose visible top holds
    /// only warnings.
    fn regress_errors_are_listed_before_other_files_warnings() {
        let dir = project("error-order");
        let root = dir.join("main.tex");
        let chapter = dir.join("chapters/a.tex");
        let mut diagnostics: Vec<Diagnostic> = (1..=26)
            .map(|i| {
                diag(
                    &root,
                    Some(i * 2),
                    Severity::Warning,
                    &format!("Citation 'k{i}' undefined"),
                )
            })
            .collect();
        diagnostics.push(diag(
            &chapter,
            Some(5),
            Severity::Error,
            "Undefined control sequence.",
        ));
        let problems = problems_from(&diagnostics, &root, ".build");
        let first_error = problems
            .iter()
            .position(|p| p.severity == Severity::Error)
            .expect("the error is listed");
        assert_eq!(
            first_error, 0,
            "the only error is row {first_error}, after {first_error} warnings"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

mod spell_tests {
    //! Spell checking (WP2.9b acceptance; ARCHITECTURE §5 "Spell check").
    //!
    //! libspelling checks the buffer in the background, so every test waits until the underlined
    //! words are the expected ones (and checks again a little later that nothing else appears).
    //! The cursor stays on the empty last line: libspelling never underlines the word at the
    //! cursor (the word being typed).
    //!
    //! The words a word list adds stay accepted for the rest of the process (enchant's session list
    //! of the language), so each test uses words of its own.
    //!
    //! Enchant gets a configuration directory of the tests' own (`test_dictionary`): the user's
    //! personal word lists are not read, and a tiny dictionary of a made-up language lets the tests
    //! that need a dictionary but no English words run on machines without an English one.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_spell`.

    use super::common;

    use adw::prelude::*;
    use gtk::gdk;
    use lemma_app::editor::{Editor, highlight, spell};
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::Config;
    use lemma_core::ProjectRoot;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    pub(super) fn setup_test_dictionary() {
        test_dictionary();
    }

    pub(super) fn append_tests(out: &mut Vec<common::Test>) {
        let mut tests: Vec<common::Test> = vec![
            (
                "misspellings_in_text_are_flagged_and_latex_is_not",
                text_and_latex,
            ),
            ("words_of_the_users_lists_are_not_flagged", word_lists),
            ("context_menu_suggestions_and_actions", context_menu),
            ("the_toggle_and_config_reloads", toggle_and_reload),
            ("a_missing_dictionary_falls_back", missing_language),
            ("loaded_after_the_first_frame_only", lazy),
            ("bib_files_are_not_checked", bib),
            (
                "latex_on_lines_never_on_screen_is_not_flagged",
                offscreen_latex,
            ),
            ("detach_removes_everything", detach),
            (
                "switching_off_and_on_leaves_no_tags",
                switching_leaves_no_tags,
            ),
            (
                "an_adapter_held_elsewhere_keeps_its_tag",
                a_held_adapter_keeps_its_tag,
            ),
            (
                "math_environments_of_a_config_reload_are_followed_off_screen",
                math_envs_reload,
            ),
            (
                "checking_stopped_at_work_or_while_starting_is_quiet",
                stopped_at_work_or_starting,
            ),
            (
                "edge_words_are_underlined_when_the_answers_come_late",
                late_answers,
            ),
        ];
        // The words flagged are English ones: without an English dictionary nothing is checked.
        // (libspelling needs GTK; without a display `common::run` skips everything.)
        if gtk::init().is_ok() && !common::english_dictionary() {
            println!("SKIP: no en_US spelling dictionary installed; only the tests that need none");
            tests.retain(|(name, _)| {
                [
                    "bib_files_are_not_checked",
                    "switching_off_and_on_leaves_no_tags",
                    "an_adapter_held_elsewhere_keeps_its_tag",
                    "math_environments_of_a_config_reload_are_followed_off_screen",
                    "checking_stopped_at_work_or_while_starting_is_quiet",
                ]
                .contains(name)
            });
        }
        out.extend(tests);
    }

    /// The language of the tests' own dictionary, [`TEST_WORDS`]: tests that need a dictionary but
    /// not English words use it, so they run on every machine with enchant's hunspell module.
    const TEST_LANGUAGE: &str = "zz";
    const TEST_WORDS: &[&str] = &["fine", "here", "text", "words"];

    /// Gives enchant a configuration directory of the tests' own (before anything loads it), with
    /// the [`TEST_LANGUAGE`] dictionary and the hunspell dictionaries of the user's own enchant
    /// directory (not their personal word lists).
    fn test_dictionary() {
        let dir = common::target_tmpdir().join(format!("lemma-app-{}-enchant", std::process::id()));
        let hunspell = dir.join("hunspell");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&hunspell).expect("create the dictionary directory");
        // (`scripts/broadway.sh` names another directory on a machine without an English one.)
        let user = std::env::var_os("ENCHANT_CONFIG_DIR").map_or_else(
            || glib::user_config_dir().join("enchant/hunspell"),
            |dir| PathBuf::from(dir).join("hunspell"),
        );
        for entry in std::fs::read_dir(user).into_iter().flatten().flatten() {
            let _ = std::fs::copy(entry.path(), hunspell.join(entry.file_name()));
        }
        std::fs::write(
            hunspell.join(format!("{TEST_LANGUAGE}.aff")),
            "SET UTF-8\nWORDCHARS ’0123456789\n",
        )
        .unwrap();
        std::fs::write(
            hunspell.join(format!("{TEST_LANGUAGE}.dic")),
            format!("{}\n{}\n", TEST_WORDS.len(), TEST_WORDS.join("\n")),
        )
        .unwrap();
        // SAFETY: no other thread exists yet.
        unsafe { std::env::set_var("ENCHANT_CONFIG_DIR", &dir) };
    }

    /// Whether enchant has the tests' own dictionary (see [`test_dictionary`]).
    fn has_test_dictionary() -> bool {
        let ok = libspelling::Provider::default().supports_language(TEST_LANGUAGE);
        if !ok {
            println!("    SKIP: enchant cannot load the test dictionary (no hunspell module)");
        }
        ok
    }

    const TIMEOUT: Duration = Duration::from_secs(15);

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    // ───────────── Fixture ─────────────

    struct Fixture {
        state: Rc<WindowState>,
        editor: Rc<Editor>,
        dir: PathBuf,
    }

    fn config(lists: Vec<PathBuf>) -> Config {
        let mut config = Config::default();
        config.build.on_save = false;
        config.build.on_agent_turn_end = false;
        config.editor.vim = false;
        config.spell.enabled = true;
        config.spell.language = "en_US".into();
        config.spell.word_lists = lists;
        config.agent.node = "/nonexistent/lemma-test/node".into();
        config.agent.claude = "/nonexistent/lemma-test/claude".into();
        config
    }

    /// A window on `file` (written with `text`) in a fresh project, after its first frame.
    fn fixture(name: &str, file: &str, text: &str, mut config: Config) -> Fixture {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_cursor_blink(false);
            settings.set_gtk_enable_animations(false);
        }
        let dir = common::temp_dir(name);
        std::fs::write(dir.join(file), text).unwrap();
        config.agent.adapter_dir = dir.join(".no-adapter");
        let app = common::application();
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let state = WindowState::new(&app, Rc::new(config), None, ws, true);
        state.window.set_default_size(900, 700);
        state.pdf_pane.set_visible(false);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        let editor = block_on(state.open_file(&dir.join(file))).expect("open");
        common::pump_until(TIMEOUT, || editor.view().has_focus());
        let buffer = editor.buffer();
        buffer.place_cursor(&buffer.end_iter());
        Fixture { state, editor, dir }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.state.window.destroy();
            common::pump_for(Duration::from_millis(20));
        }
    }

    impl Fixture {
        /// Waits until the underlined words, sorted, are `expected`, and still are a little later.
        fn expect_flagged(&self, expected: &[&str], what: &str) {
            let mut expected: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
            expected.sort();
            let flagged = || {
                let mut words = spell::misspelled(&self.editor);
                words.sort();
                words
            };
            let deadline = Instant::now() + TIMEOUT;
            while !(spell::is_checking(&self.editor) && flagged() == expected) {
                assert!(
                    Instant::now() < deadline,
                    "{what}: flagged {:?}, expected {expected:?}",
                    flagged()
                );
                common::pump_for(Duration::from_millis(20));
            }
            common::pump_for(Duration::from_millis(80));
            assert_eq!(flagged(), expected, "{what}: after a while");
        }

        fn config(&self, edit: impl FnOnce(&mut Config)) {
            let mut config = (*self.state.config.get()).clone();
            edit(&mut config);
            self.state.set_config(Rc::new(config));
            common::pump_for(Duration::from_millis(20));
        }

        fn text(&self) -> String {
            self.editor.document().text()
        }

        fn iter_in(&self, word: &str) -> gtk::TextIter {
            let at = self.text().find(word).expect("the word");
            let chars = self.text()[..at].chars().count() + 1;
            self.editor
                .buffer()
                .iter_at_offset(i32::try_from(chars).unwrap())
        }

        /// The labels of the spelling section's suggestions.
        fn suggestions(&self) -> Vec<String> {
            let menu = self.editor.extra_menu();
            let Some(section) = menu.item_link(0, "section") else {
                return Vec::new();
            };
            let mut labels = Vec::new();
            collect_labels(&section, "spelling.correct", &mut labels);
            labels
        }
    }

    /// The labels of the items of `model` (and its sections) whose action is `action`.
    fn collect_labels(model: &gio::MenuModel, action: &str, out: &mut Vec<String>) {
        for i in 0..model.n_items() {
            let item_action = model
                .item_attribute_value(i, "action", None)
                .and_then(|v| v.get::<String>());
            if item_action.as_deref() == Some(action)
                && let Some(label) = model
                    .item_attribute_value(i, "label", None)
                    .and_then(|v| v.get::<String>())
            {
                out.push(label);
            }
            for link in ["section", "submenu"] {
                if let Some(sub) = model.item_link(i, link) {
                    collect_labels(&sub, action, out);
                }
            }
        }
    }

    fn write_list(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    // ───────────── Tests ─────────────

    const DOC: &str = "\\documentclass{article}
    \\usepackage{amsmath}
    \\begin{document}
    \\section{Introdcution}
    Thsi is a sentense with $\\qqmathword + \\alpha_{qqsub}$ and \\qqcommand{} here.
    See \\ref{qqref}, \\cite{qqcite} and \\label{qqlabel} with \\emph{emphasisd} text.
    \\begin{qqenvname}
    % a commment with mistaks
    \\end{qqenvname}
    \\[ qqdisplay \\]
    \\textbf{boldd} \\footnote{footnoet} \\verb!qqverb!
    By Lemmma~\\ref{qqlem} and a wordd\\footnote{Fine.} or $x$ and smal$y$.
    \\end{document}
    ";

    /// Misspellings in text (and in text arguments such as `\emph`) are underlined; math,
    /// commands, labels, references, citations, environment names, comments and verbatim are not.
    /// Words right before LaTeX (`emphasisd}`, `Lemmma~`, `wordd\footnote`, `smal$`), which
    /// libspelling itself skips, are underlined too.
    fn text_and_latex() {
        let f = fixture("text", "main.tex", DOC, config(Vec::new()));
        f.expect_flagged(
            &[
                "Introdcution",
                "Thsi",
                "sentense",
                "emphasisd",
                "boldd",
                "footnoet",
                "Lemmma",
                "wordd",
                "smal",
            ],
            "the fixture",
        );
        // Typing a new misspelling in text, and one in math.
        let buffer = f.editor.buffer();
        let mut end = buffer.end_iter();
        buffer.insert(&mut end, "Anothr line $qqtyped$.\n");
        buffer.place_cursor(&buffer.end_iter());
        f.expect_flagged(
            &[
                "Introdcution",
                "Thsi",
                "sentense",
                "emphasisd",
                "boldd",
                "footnoet",
                "Lemmma",
                "wordd",
                "smal",
                "Anothr",
            ],
            "after typing",
        );
        // Correcting a word right before `}` removes its underline.
        let at = f.text().find("emphasisd").unwrap();
        let start = buffer.iter_at_offset(i32::try_from(f.text()[..at].chars().count()).unwrap());
        let mut end = start;
        end.forward_chars(9);
        let (mut start, mut end) = (start, end);
        buffer.delete(&mut start, &mut end);
        buffer.insert(&mut start, "emphasis");
        buffer.place_cursor(&buffer.end_iter());
        f.expect_flagged(
            &[
                "Introdcution",
                "Thsi",
                "sentense",
                "boldd",
                "footnoet",
                "Lemmma",
                "wordd",
                "smal",
                "Anothr",
            ],
            "after correcting",
        );
        // A word being typed right before `}` is underlined once the cursor leaves it.
        let at = f.text().find("Anothr").unwrap();
        let mut iter =
            buffer.iter_at_offset(i32::try_from(f.text()[..at].chars().count()).unwrap());
        buffer.insert(&mut iter, "\\emph{}");
        iter.backward_char();
        buffer.place_cursor(&iter);
        for c in ["q", "q", "t", "y", "p", "d"] {
            let mut cursor = buffer.iter_at_mark(&buffer.get_insert());
            buffer.insert(&mut cursor, c);
            common::pump_for(Duration::from_millis(20));
        }
        common::pump_for(Duration::from_millis(300));
        assert!(
            !spell::misspelled(&f.editor).contains(&"qqtypd".to_owned()),
            "not while it is typed"
        );
        buffer.place_cursor(&buffer.end_iter());
        f.expect_flagged(
            &[
                "Introdcution",
                "Thsi",
                "sentense",
                "boldd",
                "footnoet",
                "Lemmma",
                "wordd",
                "smal",
                "qqtypd",
                "Anothr",
            ],
            "after the cursor left",
        );
        // An edit right before a misspelled word keeps its underline (libspelling clears the word
        // after an edit and skips it when checking again).
        let at = f.text().find("sentense").unwrap();
        let mut iter =
            buffer.iter_at_offset(i32::try_from(f.text()[..at].chars().count()).unwrap());
        buffer.insert(&mut iter, "(q) ");
        buffer.place_cursor(&buffer.end_iter());
        common::pump_for(Duration::from_millis(300));
        f.expect_flagged(
            &[
                "Introdcution",
                "Thsi",
                "sentense",
                "boldd",
                "footnoet",
                "Lemmma",
                "wordd",
                "smal",
                "qqtypd",
                "Anothr",
            ],
            "after an edit before a misspelled word",
        );
    }

    /// Puts the usual wait for the dictionary's answers back when a test that changed it ends.
    struct UsualEdgeWait;

    impl Drop for UsualEdgeWait {
        fn drop(&mut self) {
            spell::set_edge_wait(None);
        }
    }

    /// The words libspelling skips are underlined as well when the dictionary's answers come after
    /// the pass that asked for them, as they do while libspelling's own check of a long text holds
    /// the dictionary: everything `text_and_latex` checks, with no wait for the answers at all.
    fn late_answers() {
        spell::set_edge_wait(Some(Duration::ZERO));
        let _usual = UsualEdgeWait;
        text_and_latex();
    }

    /// Words of `spell.word_lists` are accepted: split on blanks and hyphens, with `'s` (and `’s`)
    /// for capitalised names; a lower-case entry in any capitalisation, a capitalised one not in
    /// lower case. The lists load on a config reload too.
    fn word_lists() {
        let doc =
            "Qqgroth's work on qqcolimit and Qqcolimit, QQCOLIMIT, Qqbarr Qqbeck, Qqmac Qqlane,
    qqinfin, Qqgroth again, Qqgroth’s too, but qqgroth is wrong and Qqother too.
    ";
        let f = fixture("lists", "main.tex", doc, config(Vec::new()));
        // Without the list (and first in this process): all of them.
        let all = [
            "Qqgroth",
            "qqcolimit",
            "Qqcolimit",
            "QQCOLIMIT",
            "Qqbarr",
            "Qqbeck",
            "Qqmac",
            "Qqlane",
            "qqinfin",
            "Qqgroth",
            "Qqgroth’s",
            "qqgroth",
            "Qqother",
        ];
        // (libspelling reads `Qqgroth's` as `Qqgroth` and `s`, and `Qqgroth’s` as one word.)
        f.expect_flagged(&all, "without the list");
        // The list, as the user's Neovim dictionaries are written.
        let list = write_list(
            &f.dir,
            "math.txt",
            "Qqgroth\nqqcolimit\nQqbarr-Qqbeck\nQqmac Qqlane\nA-qqinfin\n",
        );
        f.config(|c| c.spell.word_lists = vec![list]);
        f.expect_flagged(&["qqgroth", "Qqother"], "with the list");
        // A list added later is read on the next reload.
        let more = write_list(&f.dir, "more.txt", "Qqother\n");
        let first = f.dir.join("math.txt");
        f.config(|c| c.spell.word_lists = vec![first, more]);
        f.expect_flagged(&["qqgroth"], "with a second list");
    }

    /// The spelling menu is the first section of the context menu; a right click (or the Menu key)
    /// fills in the suggestions for the word; its actions correct and ignore words.
    fn context_menu() {
        let f = fixture(
            "menu",
            "main.tex",
            "Thsi sentence has a qqzzword and wrongg spelling.\n",
            config(Vec::new()),
        );
        f.expect_flagged(&["Thsi", "qqzzword", "wrongg"], "the fixture");
        let adapter = spell::adapter(&f.editor).expect("an adapter");
        let menu = f.editor.extra_menu();
        assert_eq!(
            menu.item_link(0, "section"),
            Some(adapter.menu_model()),
            "spelling is the first section"
        );
        // A right click on `Thsi`: the cursor moves there and the suggestions appear.
        let at = f.iter_in("Thsi");
        spell::prepare_context_menu(&f.editor, Some(&at));
        common::pump_for(Duration::from_millis(50));
        let cursor = f
            .editor
            .buffer()
            .iter_at_mark(&f.editor.buffer().get_insert());
        assert_eq!(cursor.offset(), at.offset());
        let suggestions = f.suggestions();
        assert!(
            suggestions.iter().any(|s| s == "This"),
            "suggestions {suggestions:?}"
        );
        // Correct it through the view's `spelling` actions.
        f.editor
            .view()
            .activate_action("spelling.correct", Some(&"This".to_variant()))
            .expect("the spelling actions are on the view");
        common::pump_for(Duration::from_millis(50));
        assert!(f.text().starts_with("This sentence"), "{}", f.text());
        // The Menu key prepares the suggestions for the word at the cursor.
        let at = f.iter_in("wrongg");
        f.editor.buffer().place_cursor(&at);
        assert!(spell::menu_key_pressed(
            &f.editor,
            gdk::Key::Menu,
            gdk::ModifierType::empty()
        ));
        assert!(spell::menu_key_pressed(
            &f.editor,
            gdk::Key::F10,
            gdk::ModifierType::SHIFT_MASK
        ));
        assert!(!spell::menu_key_pressed(
            &f.editor,
            gdk::Key::F10,
            gdk::ModifierType::empty()
        ));
        let controller = (0..f.editor.view().observe_controllers().n_items())
            .filter_map(|i| f.editor.view().observe_controllers().item(i))
            .filter_map(|o| o.downcast::<gtk::EventControllerKey>().ok())
            .any(|c| c.name().as_deref() == Some("lemma-spell-menu-key"));
        assert!(controller, "the view watches the Menu key");
        common::pump_for(Duration::from_millis(50));
        let suggestions = f.suggestions();
        assert!(
            suggestions.iter().any(|s| s == "wrong"),
            "suggestions {suggestions:?}"
        );
        // Ignore `qqzzword` for the session.
        let at = f.iter_in("qqzzword");
        spell::prepare_context_menu(&f.editor, Some(&at));
        f.editor
            .view()
            .activate_action("spelling.ignore", None)
            .expect("ignore");
        f.editor
            .buffer()
            .place_cursor(&f.editor.buffer().end_iter());
        f.expect_flagged(&["wrongg"], "after Ignore");
    }

    /// `win.toggle-spell` switches checking for the window; `spell.enabled` and `spell.language`
    /// apply on a config reload.
    fn toggle_and_reload() {
        let f = fixture(
            "toggle",
            "main.tex",
            "A qqtoggled wordd.\n",
            config(Vec::new()),
        );
        f.expect_flagged(&["qqtoggled", "wordd"], "on");
        let action = f
            .state
            .window
            .lookup_action(spell::TOGGLE_ACTION)
            .expect("win.toggle-spell");
        assert_eq!(action.state().and_then(|s| s.get::<bool>()), Some(true));
        let in_menu = (0..f.state.header.menu_view.n_items()).any(|i| {
            f.state
                .header
                .menu_view
                .item_attribute_value(i, "action", None)
                .and_then(|v| v.get::<String>())
                .as_deref()
                == Some("win.toggle-spell")
        });
        assert!(in_menu, "Check Spelling is in the main menu");
        let sections = f.editor.extra_menu().n_items();
        let tag = spell::adapter(&f.editor)
            .and_then(|a| a.tag())
            .expect("the tag");

        // Off: no adapter, no underlines, no menu section, no actions.
        action.activate(None);
        common::pump_for(Duration::from_millis(20));
        assert_eq!(action.state().and_then(|s| s.get::<bool>()), Some(false));
        assert!(spell::adapter(&f.editor).is_none());
        let buffer = f.editor.buffer();
        let mut start = buffer.start_iter();
        assert!(
            !start.starts_tag(Some(&tag)) && !start.forward_to_tag_toggle(Some(&tag)),
            "no underline is left"
        );
        assert_eq!(f.editor.extra_menu().n_items(), sections - 1);
        assert!(
            f.editor
                .view()
                .activate_action("spelling.add", None)
                .is_err()
        );
        // On again.
        action.activate(None);
        f.expect_flagged(&["qqtoggled", "wordd"], "on again");
        assert_eq!(f.editor.extra_menu().n_items(), sections);

        // `spell.enabled = false` in the config switches it off, `true` on.
        f.config(|c| c.spell.enabled = false);
        assert!(spell::adapter(&f.editor).is_none());
        assert_eq!(action.state().and_then(|s| s.get::<bool>()), Some(false));
        f.config(|c| c.spell.enabled = true);
        f.expect_flagged(&["qqtoggled", "wordd"], "enabled by the config");

        // Another installed language, if there is one.
        let provider = libspelling::Provider::default();
        let languages = provider.list_languages();
        let other = (0..languages.n_items())
            .filter_map(|i| languages.item(i))
            .filter_map(|o| o.downcast::<libspelling::Language>().ok())
            .filter_map(|l| l.code())
            .map(|c| c.to_string())
            .find(|c| c != "en_US" && provider.supports_language(c));
        if let Some(other) = other {
            f.config(|c| c.spell.language = other.clone());
            common::pump_until(TIMEOUT, || {
                spell::language(&f.editor).as_deref() == Some(other.as_str())
            });
        } else {
            println!("only en_US is installed: language switch not checked");
        }
    }

    /// A language without a dictionary falls back to the default one.
    fn missing_language() {
        let mut config = config(Vec::new());
        config.spell.language = "xx_YY".into();
        let f = fixture("missing", "main.tex", "A wrongg word.\n", config);
        f.expect_flagged(&["wrongg"], "with the fallback");
        let fallback = libspelling::Provider::default()
            .default_code()
            .map(|c| c.to_string());
        assert_eq!(spell::language(&f.editor), fallback);
    }

    /// Nothing of spell checking exists before the editor's first frame.
    fn lazy() {
        let dir = common::temp_dir("lazy");
        std::fs::write(dir.join("main.tex"), "A wrongg word.\n").unwrap();
        let mut config = config(Vec::new());
        config.agent.adapter_dir = dir.join(".no-adapter");
        let app = common::application();
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let state = WindowState::new(&app, Rc::new(config), None, ws, true);
        // Not presented yet: no frame is drawn.
        let editor = block_on(state.open_file(&dir.join("main.tex"))).expect("open");
        common::pump_for(Duration::from_millis(50));
        assert!(
            spell::adapter(&editor).is_none(),
            "no adapter before a frame"
        );
        assert!(state.window.lookup_action(spell::TOGGLE_ACTION).is_none());
        state.window.set_default_size(900, 700);
        state.window.present();
        common::pump_until(TIMEOUT, || spell::is_checking(&editor));
        assert!(state.window.lookup_action(spell::TOGGLE_ACTION).is_some());
        state.window.destroy();
        common::pump_for(Duration::from_millis(20));
    }

    /// `.bib` files are not checked.
    /// libspelling checks the whole buffer, also lines the highlighter never tagged (they were
    /// never on screen): LaTeX there is not underlined either, prose there is, and a change that
    /// turns those lines into a comment (or back) without editing them is followed.
    fn offscreen_latex() {
        const PLAIN: &str = "Plain words only here.\n";
        let mut text = String::from(
            "\\documentclass{article}\n\\begin{document}\nOnscreen qqvisiblez text.\n",
        );
        text.push_str(&PLAIN.repeat(200));
        let first = text.matches('\n').count() as u32;
        text.push_str(
            "Prose qqoffscreenz with \\qqcmdword{} and $\\qqmathword + qqsubword$ here.\n\
    See \\ref{qqrefword}, \\cite{qqcitekey} and \\label{qqlabelword} there.\n\
    % qqcommentword here\n\
    \\begin{qqenvword}\n\
    \\end{qqenvword}\n\
    \\verb|qqverbword| and \\emph{qqemphz} end.\n\
    \\[ qqdisplayword \\] \\textbf{fine} \\hyperref[qqhyperword]{fine}.\n",
        );
        let last = text.matches('\n').count() as u32;
        text.push_str(&PLAIN.repeat(200));
        text.push_str("\\end{document}\n");
        let f = fixture("offscreen", "main.tex", &text, config(Vec::new()));
        let all = ["qqvisiblez", "qqoffscreenz", "qqemphz"];
        f.expect_flagged(&all, "the whole buffer");
        let h = highlight::highlighter(&f.editor).expect("highlighted");
        assert!(
            (first..last).all(|l| !h.is_tagged(l)),
            "the middle lines were never tagged: {:?}",
            h.tagged_lines()
        );
        // A comment environment opened near the top (on screen) runs to the end of the document.
        let buffer = f.editor.buffer();
        let mut at = buffer.iter_at_line(3).unwrap();
        buffer.insert(&mut at, "\\begin{comment}\n");
        buffer.place_cursor(&buffer.end_iter());
        f.expect_flagged(&["qqvisiblez"], "after opening a comment");
        assert!((first + 1..last + 1).all(|l| !h.is_tagged(l)));
        // And closed again.
        let mut start = buffer.iter_at_line(3).unwrap();
        let mut end = buffer.iter_at_line(4).unwrap();
        buffer.delete(&mut start, &mut end);
        buffer.place_cursor(&buffer.end_iter());
        f.expect_flagged(&all, "after removing it");
    }

    fn bib() {
        let f = fixture(
            "bib",
            "refs.bib",
            "@book{qqkey, author = {Qqauthor}, title = {Wrongg}}\n",
            config(Vec::new()),
        );
        common::pump_for(Duration::from_millis(300));
        assert!(spell::adapter(&f.editor).is_none());
    }

    /// `detach` (closing the tab) removes the adapter, its underlines, menu section and actions;
    /// attaching again works.
    fn detach() {
        let f = fixture("detach", "main.tex", "A wrongg word.\n", config(Vec::new()));
        f.expect_flagged(&["wrongg"], "attached");
        let tag = spell::adapter(&f.editor)
            .and_then(|a| a.tag())
            .expect("the tag");
        let sections = f.editor.extra_menu().n_items();
        let controllers = f.editor.view().observe_controllers().n_items();
        let layer = f.editor.view().key_layer().expect("a key layer");
        let handlers = layer.len();
        spell::detach(&f.state, &f.editor);
        assert!(spell::adapter(&f.editor).is_none());
        assert_eq!(f.editor.extra_menu().n_items(), sections - 1);
        assert_eq!(
            f.editor.view().observe_controllers().n_items(),
            controllers - 2,
            "the right-click gesture and the Menu-key controller"
        );
        assert_eq!(layer.len(), handlers, "nothing in the key layer");
        let buffer = f.editor.buffer();
        let mut start = buffer.start_iter();
        assert!(!start.starts_tag(Some(&tag)) && !start.forward_to_tag_toggle(Some(&tag)));
        assert!(
            f.editor
                .view()
                .activate_action("spelling.add", None)
                .is_err()
        );
        // Twice is harmless; attaching again checks again.
        spell::detach(&f.state, &f.editor);
        spell::attach_after_first_frame(&f.state, &f.editor);
        f.expect_flagged(&["wrongg"], "attached again");
        // Closing the tab detaches it.
        let editor = f.editor.clone();
        f.state.close_editor(&editor, true);
        common::pump_for(Duration::from_millis(50));
        assert!(spell::adapter(&editor).is_none());
    }

    /// Switching checking off and on, and closing the tab, take the adapter's underline tag out of
    /// the buffer's tag table: each switch used to leave one more tag there (libspelling does not
    /// remove it), and every tag in a buffer slows each of GTK's tag operations.
    fn switching_leaves_no_tags() {
        if !has_test_dictionary() {
            return;
        }
        let mut config = config(Vec::new());
        config.spell.language = TEST_LANGUAGE.into();
        let f = fixture("no-tags", "main.tex", "fine qqzzwrong text here\n", config);
        f.expect_flagged(&["qqzzwrong"], "on");
        let table = f.editor.buffer().tag_table();
        let tags = table.size();
        let action = f
            .state
            .window
            .lookup_action(spell::TOGGLE_ACTION)
            .expect("win.toggle-spell");
        for _ in 0..3 {
            action.activate(None);
            common::pump_for(Duration::from_millis(20));
            assert_eq!(table.size(), tags - 1, "off: the underline tag is gone");
            action.activate(None);
            f.expect_flagged(&["qqzzwrong"], "on again");
            assert_eq!(table.size(), tags, "on again: one underline tag");
        }
        spell::detach(&f.state, &f.editor);
        common::pump_for(Duration::from_millis(20));
        assert_eq!(table.size(), tags - 1, "detached");
    }

    /// The adapter keeps a plain pointer to its underline tag and uses it for as long as it lives,
    /// so the tag leaves the tag table only once the adapter is gone. Something else may hold the
    /// adapter after checking is switched off (here the test does): with the tag freed under it,
    /// the highlighter's next no-spell tag made GTK log criticals about a text tag that is none,
    /// or crashed (seen when a file opened from the PDF was highlighted).
    fn a_held_adapter_keeps_its_tag() {
        if !has_test_dictionary() {
            return;
        }
        let mut config = config(Vec::new());
        config.spell.language = TEST_LANGUAGE.into();
        let f = fixture("held", "main.tex", "fine qqzzwrong text here\n", config);
        f.expect_flagged(&["qqzzwrong"], "on");
        let buffer = f.editor.buffer();
        let table = buffer.tag_table();
        let tags = table.size();
        let held = spell::adapter(&f.editor).expect("the adapter");
        let action = f
            .state
            .window
            .lookup_action(spell::TOGGLE_ACTION)
            .expect("win.toggle-spell");
        action.activate(None);
        common::pump_for(Duration::from_millis(20));
        assert!(spell::adapter(&f.editor).is_none(), "switched off");
        // What the highlighter does to a line: the held adapter still listens to it.
        let no_spell = table
            .lookup(lemma_app::editor::highlight::NO_SPELL_TAG)
            .expect("the no-spell tag");
        let (start, end) = buffer.bounds();
        let problems = common::logged_problems();
        buffer.apply_tag(&no_spell, &start, &end);
        buffer.remove_tag(&no_spell, &start, &end);
        held.set_enabled(true);
        held.set_enabled(false);
        common::pump_for(Duration::from_millis(20));
        common::assert_no_new_problems(problems);
        assert_eq!(table.size(), tags, "the tag stays while its adapter lives");
        drop(held);
        common::pump_for(Duration::from_millis(20));
        assert_eq!(table.size(), tags - 1, "and leaves with it");
    }

    /// An adapter that checking has let go of (switched off, or its window closed) can live a
    /// little longer, and listens to the buffer meanwhile: when the highlighter then applies a
    /// no-spell tag (a line comes on screen), it removes its underline tag there. That tag was out
    /// of the buffer's tag table already, which GTK answered with a critical for every such line
    /// (`gtk_text_buffer_remove_tag: assertion 'GTK_IS_TEXT_TAG (tag)' failed`); it leaves the table
    /// with the adapter now. And checking that is switched off while it still starts, before its
    /// word lists are read and the scanner's states are there, lets go of the adapter at once: the
    /// task that was starting it kept it until it ran again.
    fn stopped_at_work_or_starting() {
        if !has_test_dictionary() {
            return;
        }
        let mut config = config(Vec::new());
        config.spell.language = TEST_LANGUAGE.into();
        let f = fixture("stop-starting", "main.tex", "fine text here\n", config);
        f.expect_flagged(&[], "on");
        let action = f
            .state
            .window
            .lookup_action(spell::TOGGLE_ACTION)
            .expect("win.toggle-spell");
        let buffer = f.editor.buffer();
        let tags = buffer.tag_table().size();
        // What the highlighter does when a line comes on screen.
        let retag = || {
            let (start, end) = buffer.bounds();
            buffer.apply_tag_by_name(highlight::NO_SPELL_TAG, &start, &end);
            buffer.remove_tag_by_name(highlight::NO_SPELL_TAG, &start, &end);
        };
        // Off while libspelling has work queued (for the text just typed), which holds the adapter.
        let before = common::logged_problems();
        buffer.insert_at_cursor("qqzzwrong words\n");
        action.activate(None);
        retag();
        common::assert_no_new_problems(before);
        assert!(spell::adapter(&f.editor).is_none(), "off");
        // The underline tag goes with the adapter, once libspelling's queued work has let go of it.
        common::pump_until(TIMEOUT, || buffer.tag_table().size() == tags - 1);
        common::pump_for(Duration::from_millis(100));
        // On, and off again before the main loop runs the task that starts the checking.
        action.activate(None);
        let adapter = spell::adapter(&f.editor)
            .expect("an adapter, not checking yet")
            .downgrade();
        assert!(!spell::is_checking(&f.editor));
        action.activate(None);
        assert!(spell::adapter(&f.editor).is_none(), "off again");
        assert!(adapter.upgrade().is_none(), "the adapter is gone");
        // (The tag leaves from an idle callback, after the adapter's own clean-up.)
        common::pump_for(Duration::from_millis(20));
        assert_eq!(
            buffer.tag_table().size(),
            tags - 1,
            "with its underline tag"
        );
        retag();
        common::assert_no_new_problems(before);
        common::pump_for(Duration::from_millis(100));
        assert!(spell::adapter(&f.editor).is_none() && !spell::is_checking(&f.editor));
        // And it starts again.
        action.activate(None);
        f.expect_flagged(&["qqzzwrong"], "on again");
    }

    /// A config reload that makes an environment math (`[editor] math_envs`), or prose again,
    /// changes the scanner's view of lines no one edited: on a line never on screen, the word in
    /// it loses its underline, and gets it back. The text does not change, so the tokens the filter
    /// keeps for the last line it looked at must not outlive the rules they were scanned with.
    fn math_envs_reload() {
        if !has_test_dictionary() {
            return;
        }
        let mut config = config(Vec::new());
        config.spell.language = TEST_LANGUAGE.into();
        // Only words of the test dictionary before it, so that the line below is the last one the
        // filter is asked about.
        let mut text = "fine text here\n".repeat(200);
        text.push_str("\\begin{qqzzmath} qqzzinside \\end{qqzzmath}\n");
        let f = fixture("math-envs", "main.tex", &text, config);
        f.expect_flagged(&["qqzzinside"], "an environment the scanner does not know");
        let h = highlight::highlighter(&f.editor).expect("highlighted");
        assert!(
            !h.is_tagged(200),
            "the environment's line was never on screen"
        );
        f.config(|c| c.editor.math_envs = vec!["qqzzmath".into()]);
        f.expect_flagged(&[], "a math environment");
        f.config(|c| c.editor.math_envs = Vec::new());
        f.expect_flagged(&["qqzzinside"], "prose again");
    }
}
