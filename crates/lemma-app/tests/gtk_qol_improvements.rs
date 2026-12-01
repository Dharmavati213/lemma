//! Integration tests for project-wide diff history, automatic project-root switching,
//! LaTeX editing hotkeys, and tab/navigation QoL improvements.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_qol_improvements`.

mod common;

use adw::prelude::*;
use lemma_app::agent::history::{self, HistoryReason};
use lemma_app::editor::envtools;
use lemma_app::history_ui;
use lemma_app::projects;
use lemma_app::review_ui;
use lemma_app::window::WindowState;
use lemma_app::workspace::Workspace;
use lemma_config::{Config, Paths};
use lemma_core::{Origin, ProjectRoot, TextEdit};
use std::cell::Cell;
use std::future::Future;
use std::path::Path;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Duration;

fn main() -> ExitCode {
    isolate_environment();
    common::run(&[
        (
            "project_root_follows_outside_file_on_empty_window",
            project_root_follows_outside_file_on_empty_window,
        ),
        (
            "ancestor_root_expands_and_switch_project_works",
            ancestor_root_expands_and_switch_project_works,
        ),
        (
            "project_wide_diff_history_and_step_diff",
            project_wide_diff_history_and_step_diff,
        ),
        (
            "latex_editing_hotkeys_and_list_item",
            latex_editing_hotkeys_and_list_item,
        ),
        (
            "tab_navigation_reopen_closed_and_duplicate_titles",
            tab_navigation_reopen_closed_and_duplicate_titles,
        ),
    ])
}

const TIMEOUT: Duration = Duration::from_secs(30);

fn isolate_environment() {
    let root = common::target_tmpdir().join(format!("lemma-qol-imp-env-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    // SAFETY: single-threaded before GTK starts.
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
        std::env::set_var("XDG_STATE_HOME", root.join("state"));
        std::env::set_var("XDG_DATA_HOME", root.join("data"));
        std::env::set_var("XDG_CACHE_HOME", root.join("cache"));
        std::env::set_var("TMPDIR", root.join("tmp"));
    }
}

fn block_on<T: 'static>(fut: impl Future<Output = T> + 'static) -> T {
    let slot: Rc<std::cell::RefCell<Option<T>>> = Rc::new(std::cell::RefCell::new(None));
    let out = slot.clone();
    glib::spawn_future_local(async move {
        *out.borrow_mut() = Some(fut.await);
    });
    common::pump_until(TIMEOUT, || slot.borrow().is_some());
    slot.borrow_mut().take().unwrap()
}

fn paths_in(base: &Path) -> Paths {
    Paths {
        config_dir: base.join("config"),
        data_dir: base.join("data"),
        cache_dir: base.join("cache"),
        state_dir: base.join("state"),
        runtime_dir: base.join("runtime"),
        home: base.join("home"),
    }
}

fn make_window(dir: &Path, paths: Option<Paths>, history_on: bool) -> Rc<WindowState> {
    let mut config = Config::default();
    config.build.on_save = false;
    config.editor.vim = false;
    config.spell.enabled = false;
    config.history.enabled = history_on;
    config.history.min_interval_s = 0;
    let root = ProjectRoot::new(dir).unwrap();
    let ws = Workspace::new(root);
    let state = WindowState::new(&common::application(), Rc::new(config), paths, ws, true);
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    state
}

fn run_action(state: &WindowState, detailed: &str) {
    WidgetExt::activate_action(&state.window, detailed, None)
        .unwrap_or_else(|e| panic!("activate {detailed}: {e}"));
}

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
}

fn project_root_follows_outside_file_on_empty_window() {
    let base = common::temp_dir("qol-root-follow");
    let dir_a = base.join("proj_a");
    let dir_b = base.join("proj_b");
    write_files(&dir_a, &[("a.tex", "A\n")]);
    write_files(
        &dir_b,
        &[
            (".git/HEAD", "ref: refs/heads/main\n"),
            ("chapters/intro.tex", "\\section{Intro}\n"),
        ],
    );
    let dir_a = lemma_core::canonicalize(&dir_a).unwrap();
    let dir_b = lemma_core::canonicalize(&dir_b).unwrap();

    let state = make_window(&dir_a, Some(paths_in(&base.join("xdg"))), false);
    // Simulate session restore having pinned the old project root, with all tabs closed.
    state.pin_root();
    let root_changes = Rc::new(Cell::new(0usize));
    let changes_clone = root_changes.clone();
    state.connect_root_changed(move |_| {
        changes_clone.set(changes_clone.get() + 1);
    });

    let intro = dir_b.join("chapters/intro.tex");
    block_on({
        let s = state.clone();
        let p = intro.clone();
        async move { s.open_user_file(&p).await }
    })
    .unwrap();

    assert_eq!(state.workspace.root().path(), dir_b.as_path());
    assert!(root_changes.get() >= 1, "root_changed hook must fire");
    assert_eq!(
        state.active_editor().unwrap().document().path(),
        intro.as_path()
    );
    state.window.close();
}

fn ancestor_root_expands_and_switch_project_works() {
    let base = common::temp_dir("qol-ancestor");
    let proj = base.join("thesis");
    write_files(
        &proj,
        &[
            ("main.tex", "\\documentclass{book}\n\\input{chapters/c1}\n"),
            ("chapters/c1.tex", "\\chapter{One}\n"),
        ],
    );
    let proj = lemma_core::canonicalize(&proj).unwrap();
    let chapters = proj.join("chapters");

    let state = make_window(&chapters, Some(paths_in(&base.join("xdg"))), false);
    block_on({
        let s = state.clone();
        let p = chapters.join("c1.tex");
        async move { s.open_file(&p).await }
    })
    .unwrap();
    assert_eq!(state.workspace.root().path(), chapters.as_path());

    // Opening main.tex in the parent folder expands the project root to `proj` while keeping c1.tex open.
    block_on({
        let s = state.clone();
        let p = proj.join("main.tex");
        async move { s.open_user_file(&p).await }
    })
    .unwrap();
    assert_eq!(state.workspace.root().path(), proj.as_path());
    assert_eq!(state.editors().len(), 2);

    // Programmatically opening an outside file then invoking switch_to_active_file switches cleanly.
    let other = base.join("other");
    write_files(&other, &[("paper.tex", "hello\n")]);
    let other = lemma_core::canonicalize(&other).unwrap();
    block_on({
        let s = state.clone();
        let p = other.join("paper.tex");
        async move { s.open_file(&p).await }
    })
    .unwrap();
    assert_eq!(state.workspace.root().path(), proj.as_path());
    projects::switch_to_active_file(&state);
    assert_eq!(state.workspace.root().path(), other.as_path());
    state.window.close();
}

fn project_wide_diff_history_and_step_diff() {
    let base = common::temp_dir("qol-proj-history");
    let dir = base.join("proj");
    write_files(
        &dir,
        &[("main.tex", "alpha\nshared\n"), ("sec.tex", "one\nbody\n")],
    );
    let dir = lemma_core::canonicalize(&dir).unwrap();
    let paths = paths_in(&base.join("xdg"));
    let state = make_window(&dir, Some(paths), true);

    let ed_main = block_on({
        let s = state.clone();
        let p = dir.join("main.tex");
        async move { s.open_file(&p).await }
    })
    .unwrap();
    let ed_sec = block_on({
        let s = state.clone();
        let p = dir.join("sec.tex");
        async move { s.open_file(&p).await }
    })
    .unwrap();
    let doc_main = ed_main.document().clone();
    let doc_sec = ed_sec.document().clone();

    // Save initial baselines before turn 1.
    history::record_batch(
        &state,
        vec![
            (doc_main.path().to_path_buf(), doc_main.text()),
            (doc_sec.path().to_path_buf(), doc_sec.text()),
        ],
        HistoryReason::Turn(1),
    );
    // Simulate agent turn modifying both files + recording review hunks.
    review_ui::on_turn_started(&state, 1);
    review_ui::start_review(&doc_main, false);
    review_ui::start_review(&doc_sec, false);
    let m_len = doc_main.text().len();
    doc_main
        .apply_edits(
            &[TextEdit {
                range: 0..m_len,
                text: "ALPHA\nshared\n".into(),
            }],
            Origin::Agent { call: 1 },
        )
        .unwrap();
    let s_len = doc_sec.text().len();
    doc_sec
        .apply_edits(
            &[TextEdit {
                range: 0..s_len,
                text: "ONE\nbody\n".into(),
            }],
            Origin::Agent { call: 2 },
        )
        .unwrap();
    review_ui::recompute(&doc_main);
    review_ui::recompute(&doc_sec);
    review_ui::on_turn_ended(&state, 1);
    assert!(review_ui::hunk_count(&doc_main) >= 1);
    assert!(review_ui::hunk_count(&doc_sec) >= 1);
    block_on({
        let d1 = doc_main.clone();
        let d2 = doc_sec.clone();
        async move {
            d1.save().await.unwrap();
            d2.save().await.unwrap();
        }
    });
    history::record_turn_end(&state, 1);

    // Accept all changes: review_ui records an Accept milestone batch for both files.
    run_action(&state, "win.review-accept-all");
    assert_eq!(review_ui::hunk_count(&doc_main), 0);
    assert_eq!(review_ui::hunk_count(&doc_sec), 0);

    // Flush async history jobs.
    block_on(history::flush(&state));
    let all = block_on(history::all_entries(&state));
    assert!(
        all.iter().any(|e| e.reason == HistoryReason::TurnAfter(1)),
        "after-turn snapshot recorded: {all:?}"
    );
    assert!(
        all.iter().any(|e| e.reason == HistoryReason::Accept),
        "accept milestone recorded: {all:?}"
    );

    // Open Project Diff History: opens in Project Timeline mode with Step Diff ON.
    history_ui::show_project(&state);
    common::pump_until(TIMEOUT, || {
        history_ui::timeline(&state).is_some_and(|t| !t.is_busy() && t.page() != "loading")
    });
    let t = history_ui::timeline(&state).unwrap();
    assert!(t.is_project_mode());
    assert!(t.is_step_diff());
    let events = t.project_events();
    assert!(!events.is_empty());
    // Even though all changes were accepted (current == accepted), Step Diff shows the actual diff!
    assert_eq!(t.page(), "preview", "step diff must show diff after accept");
    let preview = t.preview_text();
    assert!(
        preview.contains("-alpha") && preview.contains("+ALPHA"),
        "expected main.tex diff in project preview: {preview}"
    );
    assert!(
        preview.contains("-one") && preview.contains("+ONE"),
        "expected sec.tex diff in project preview: {preview}"
    );

    // Select the Turn(1) "before" event and restore both files as hunks.
    let before_idx = events
        .iter()
        .position(|(r, _)| *r == HistoryReason::Turn(1))
        .expect("Turn(1) event present");
    assert!(t.select_entry(before_idx));
    common::pump_until(TIMEOUT, || !t.is_busy() && t.page() != "loading");
    let t_restore = t.clone();
    let hunks = block_on(async move { t_restore.restore().await }).unwrap();
    assert!(hunks >= 2, "restored both files as hunks: {hunks}");
    assert_eq!(doc_main.text(), "alpha\nshared\n");
    assert_eq!(doc_sec.text(), "one\nbody\n");
    state.window.close();
}

fn latex_editing_hotkeys_and_list_item() {
    let base = common::temp_dir("qol-latex-keys");
    let dir = base.join("proj");
    write_files(
        &dir,
        &[(
            "main.tex",
            "hello world\nsecond line\n\\begin{itemize}\n  \\item first\n\\end{itemize}\n",
        )],
    );
    let dir = lemma_core::canonicalize(&dir).unwrap();
    let state = make_window(&dir, Some(paths_in(&base.join("xdg"))), false);
    let editor = block_on({
        let s = state.clone();
        let p = dir.join("main.tex");
        async move { s.open_file(&p).await }
    })
    .unwrap();
    let doc = editor.document().clone();

    // Select "world" (bytes 6..11) and toggle inline math twice.
    let a = doc.iter_at_byte(6).unwrap();
    let b = doc.iter_at_byte(11).unwrap();
    editor.buffer().select_range(&b, &a);
    run_action(&state, "win.inline-math");
    assert!(doc.text().starts_with("hello $world$\n"));
    run_action(&state, "win.inline-math");
    assert!(doc.text().starts_with("hello world\n"));

    // Select "world" and wrap in monospace, then undo cleanly.
    let a = doc.iter_at_byte(6).unwrap();
    let b = doc.iter_at_byte(11).unwrap();
    editor.buffer().select_range(&b, &a);
    run_action(&state, "win.monospace");
    assert!(doc.text().starts_with("hello \\texttt{world}\n"));
    editor.buffer().undo();
    assert!(doc.text().starts_with("hello world\n"));

    // Move line 1 down past line 2 and back up.
    editor.place_cursor_at(0);
    run_action(&state, "win.move-line-down");
    assert!(doc.text().starts_with("second line\nhello world\n"));
    run_action(&state, "win.move-line-up");
    assert!(doc.text().starts_with("hello world\nsecond line\n"));

    // Duplicate line 1.
    editor.place_cursor_at(2);
    run_action(&state, "win.duplicate-line");
    assert!(
        doc.text()
            .starts_with("hello world\nhello world\nsecond line\n")
    );
    editor.buffer().undo();

    // Insert Row / Item Below inside itemize adds `\item `.
    let pos = doc.text().find("first").unwrap();
    editor.place_cursor_at(pos);
    run_action(&state, "win.insert-row-below");
    assert!(
        doc.text()
            .contains("  \\item first\n  \\item \n\\end{itemize}"),
        "{}",
        doc.text()
    );

    // Wrap current line in an environment.
    editor.place_cursor_at(0);
    envtools::wrap_environment_in(&editor, "center").unwrap();
    assert!(
        doc.text()
            .starts_with("\\begin{center}\n  hello world\n\\end{center}\n")
    );
    state.window.close();
}

fn tab_navigation_reopen_closed_and_duplicate_titles() {
    let base = common::temp_dir("qol-tabs");
    let dir = base.join("proj");
    write_files(
        &dir,
        &[
            ("main.tex", "main\n"),
            ("ch1/sec.tex", "ch1\n"),
            ("ch2/sec.tex", "ch2\n"),
        ],
    );
    let dir = lemma_core::canonicalize(&dir).unwrap();
    let state = make_window(&dir, Some(paths_in(&base.join("xdg"))), false);

    for rel in ["main.tex", "ch1/sec.tex", "ch2/sec.tex"] {
        block_on({
            let s = state.clone();
            let p = dir.join(rel);
            async move { s.open_file(&p).await }
        })
        .unwrap();
    }

    let titles = |s: &WindowState| -> Vec<String> {
        (0..s.tab_view.n_pages())
            .map(|i| s.tab_view.nth_page(i).title().to_string())
            .collect()
    };
    assert_eq!(titles(&state), vec!["main.tex", "ch1/sec.tex", "ch2/sec.tex"]);

    // Currently on tab 2 (ch2/sec.tex); Next Tab wraps to tab 0 (main.tex).
    run_action(&state, "win.next-tab");
    assert_eq!(
        state.tab_view.selected_page().unwrap().title(),
        "main.tex"
    );
    // Previous Tab wraps back to tab 2 (ch2/sec.tex).
    run_action(&state, "win.prev-tab");
    assert_eq!(
        state.tab_view.selected_page().unwrap().title(),
        "ch2/sec.tex"
    );

    // Close ch2/sec.tex -> ch1/sec.tex simplifies back to "sec.tex".
    run_action(&state, "win.close-tab");
    assert_eq!(titles(&state), vec!["main.tex", "sec.tex"]);

    // Reopen Closed Tab brings ch2/sec.tex back and re-disambiguates.
    run_action(&state, "win.reopen-closed-tab");
    common::pump_until(TIMEOUT, || state.tab_view.n_pages() == 3);
    assert_eq!(titles(&state), vec!["main.tex", "ch1/sec.tex", "ch2/sec.tex"]);

    // Close Other Tabs leaves only the active tab.
    run_action(&state, "win.close-other-tabs");
    assert_eq!(state.tab_view.n_pages(), 1);
    assert_eq!(state.tab_view.nth_page(0).title(), "sec.tex");
    state.window.close();
}
