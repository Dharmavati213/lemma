//! WP3.5: the command palette, quick open (with Go to Line) and the keyboard shortcuts window.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_palette`.
//! `LEMMA_TEST_SNAPSHOTS=dir` saves `palette-light.png`, `palette-dark.png`,
//! `quick-open.png` and `shortcuts.png` there.

mod broadway_input;
mod common;

use adw::prelude::*;
use gtk::gdk;
use lemma_app::app::{self, ShortcutGroup};
use lemma_app::editor::{Editor, goto};
use lemma_app::palette::{self, Command};
use lemma_app::quick_open::{self, FileCandidate, Source};
use lemma_app::shortcuts;
use lemma_app::testmode;
use lemma_app::window::WindowState;
use lemma_app::workspace::{Workspace, normalize};
use lemma_config::{Config, Paths};
use lemma_core::ProjectRoot;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Duration;

fn main() -> ExitCode {
    if broadway_input::is_child() {
        return common::run(&[("palette_real_keys_child", real_keys::child)]);
    }
    let mut tests: Vec<common::Test> = vec![
        (
            "palette_lists_every_action_with_its_accelerator",
            every_action,
        ),
        ("palette_follows_keys_overrides", keys_overrides),
        (
            "palette_quick_actions_and_unavailable_reasons",
            quick_actions,
        ),
        ("palette_ranking_table", ranking_table),
        ("palette_runs_the_chosen_command", runs_command),
        ("palette_gives_the_focus_back_before_running", focus_back),
        ("palette_recent_commands_persist", recent_persist),
        ("palette_rows_show_keycaps_and_matches", rows_widgets),
        ("quick_open_orders_tabs_index_then_walk", quick_open_order),
        ("quick_open_ranks_and_opens", quick_open_ranks),
        #[cfg(unix)]
        (
            "quick_open_opens_names_that_are_not_utf8",
            quick_open_latin1_names,
        ),
        ("quick_open_goes_to_lines", quick_open_lines),
        ("pickers_replace_each_other", pickers_replace),
        ("shortcuts_window_lists_every_group", shortcuts_groups),
        (
            "shortcuts_window_follows_overrides_and_vim",
            shortcuts_overrides,
        ),
        ("shortcut_labels_from_key_names", shortcut_labels),
        ("palette_demo_resolves", demo),
        ("palette_keys_on_real_key_events", real_keys::parent),
    ];
    tests.extend_from_slice(prefs_dialog::TESTS);
    common::run(&tests)
}

const TIMEOUT: Duration = Duration::from_secs(20);

const MAIN: &str = "\\documentclass{article}\n\\begin{document}\n\\input{chapters/yoneda}\n\
                    Hello.\n\\bibliography{refs}\n\\end{document}\n";

fn block_on<F: Future>(f: F) -> F::Output {
    glib::MainContext::default().block_on(f)
}

struct Fixture {
    state: Rc<WindowState>,
    dir: PathBuf,
}

fn fixture(name: &str, files: &[(&str, &str)]) -> Fixture {
    fixture_with(name, files, None, |_| {})
}

fn fixture_with(
    name: &str,
    files: &[(&str, &str)],
    paths: Option<Paths>,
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
    config.history.enabled = false;
    configure(&mut config);
    let scripted = paths.is_none();
    let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
    let state = WindowState::new(&common::application(), Rc::new(config), paths, ws, scripted);
    state.set_session_autosave(Some(false));
    app::set_accels(&state.app, &state.config.keys);
    state.window.set_default_size(1000, 700);
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    Fixture { state, dir }
}

impl Fixture {
    fn open(&self, file: &str) -> Rc<Editor> {
        let editor = block_on(self.state.open_file(&self.dir.join(file))).expect("open");
        let view = editor.view().clone();
        common::pump_until(TIMEOUT, || view.is_mapped() && view.height() > 0);
        editor
    }

    fn path(&self, file: &str) -> PathBuf {
        normalize(&self.dir.join(file))
    }

    fn active_path(&self) -> Option<PathBuf> {
        self.state
            .active_editor()
            .map(|e| e.document().path().to_path_buf())
    }

    fn command(&self, name: &str) -> Command {
        palette::commands(&self.state)
            .into_iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("{name} is in the palette"))
    }

    /// Closes whatever picker or dialog is open and waits until it is gone.
    fn close_dialogs(&self) {
        palette::close(&self.state);
        if let Some(d) = self.state.window.visible_dialog() {
            d.force_close();
        }
        common::pump_until(TIMEOUT, || self.state.window.visible_dialog().is_none());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(d) = self.state.window.visible_dialog() {
            d.force_close();
        }
        self.state.window.destroy();
        common::pump_for(Duration::from_millis(20));
    }
}

/// Every action registered on the window and the application that takes no parameter.
fn registered_actions(state: &WindowState) -> Vec<String> {
    let mut out = Vec::new();
    let groups: [(&str, gio::ActionGroup); 2] = [
        ("win", state.window.clone().upcast()),
        ("app", state.app.clone().upcast()),
    ];
    for (prefix, group) in groups {
        for name in group.list_actions() {
            if group.action_parameter_type(&name).is_none() {
                out.push(format!("{prefix}.{name}"));
            }
        }
    }
    out.sort();
    out
}

fn every_action() {
    let f = fixture("every", &[("main.tex", MAIN)]);
    let _editor = f.open("main.tex");
    let commands = palette::commands(&f.state);
    let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), names.len(), "no command is listed twice");
    // Every registered action appears, with its accelerators from the registry.
    for action in registered_actions(&f.state) {
        let c = commands
            .iter()
            .find(|c| c.name == action)
            .unwrap_or_else(|| panic!("{action} is missing from the palette"));
        let accels: Vec<String> = f
            .state
            .app
            .accels_for_action(&action)
            .iter()
            .map(|a| a.to_string())
            .collect();
        assert_eq!(c.accels, accels, "{action}");
        assert!(!c.label.is_empty(), "{action} has a label");
    }
    // Actions nobody described get a label from their name (listed, so they can be described).
    let undescribed: Vec<String> = commands
        .iter()
        .filter(|c| !c.quick && app::action_info(&c.name).is_none())
        .map(|c| format!("{} ({})", c.name, c.label))
        .collect();
    println!("    actions without a description: {undescribed:?}");
    // Described actions keep their label and group.
    for info in app::ACTIONS {
        if let Some(c) = commands.iter().find(|c| c.name == info.name) {
            assert_eq!(c.label, info.label, "{}", info.name);
            assert_eq!(c.group, info.group, "{}", info.name);
        }
    }
    // The M3 actions are all there.
    for name in [
        "win.command-palette",
        "win.quick-open",
        "win.project-search",
        "win.shortcuts",
        "win.preferences",
        "win.pdf-search",
        "win.pdf-detach",
        "win.toggle-pdf-sidebar",
        "win.goto-definition",
        "win.goto-back",
        "win.goto-forward",
        "win.show-hover",
        "win.find-references",
        "win.rename-label",
        "win.jump-pair",
        "win.history",
        "win.word-count",
    ] {
        assert!(names.contains(&name), "{name} is in the palette");
    }
    // Default accelerators.
    let accels = |name: &str| canon_all(&f.command(name).accels);
    assert_eq!(accels("win.command-palette"), canon("<Control><Shift>p"));
    assert_eq!(accels("win.quick-open"), canon("<Control>p"));
    assert_eq!(accels("win.shortcuts"), canon("<Control>question"));
    assert_eq!(accels("win.build"), canon("F5"));
    assert_eq!(accels("win.review-accept"), canon("<Alt>y"));
    assert!(f.command("win.history").accels.is_empty());
    // Switches show their state.
    assert_eq!(f.command("win.toggle-vim").state, Some(false));
    assert_eq!(f.command("win.build").state, None);
    // In registry order (the test application has no `app.*` actions).
    let registered = registered_actions(&f.state);
    let first = app::ACTIONS
        .iter()
        .find(|a| registered.iter().any(|r| r == a.name))
        .unwrap();
    assert_eq!(names[0], first.name);
}

/// `accel` (alternatives separated by spaces) in GTK's canonical spelling
/// (`<Control><Shift>p` → `<Shift><Control>p`).
fn canon(accel: &str) -> String {
    accel
        .split(' ')
        .filter(|a| !a.is_empty())
        .map(|a| {
            let (key, mods) = gtk::accelerator_parse(a).unwrap_or_else(|| panic!("{a}"));
            gtk::accelerator_name(key, mods).to_string()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn canon_all(accels: &[String]) -> String {
    canon(&accels.join(" "))
}

fn keys_overrides() {
    let f = fixture("overrides", &[("main.tex", MAIN)]);
    let _editor = f.open("main.tex");
    let mut config = (*f.state.config.get()).clone();
    for (action, accel) in [
        ("win.build", "<Control>b"),
        ("win.save", ""),
        ("win.preferences", "<Control><Alt>comma"),
        ("win.history", "<Control><Shift>h"),
    ] {
        config.keys.bindings.insert(action.into(), accel.into());
    }
    f.state.set_config(Rc::new(config));
    let accels = |name: &str| canon_all(&f.command(name).accels);
    assert_eq!(accels("win.build"), canon("<Control>b"));
    assert!(f.command("win.save").accels.is_empty(), "removed binding");
    assert_eq!(accels("win.preferences"), canon("<Control><Alt>comma"));
    assert_eq!(accels("win.history"), canon("<Control><Shift>h"));
    // Every action still shows exactly what the registry has.
    for c in palette::commands(&f.state) {
        let accels: Vec<String> = f
            .state
            .app
            .accels_for_action(&c.name)
            .iter()
            .map(|a| a.to_string())
            .collect();
        assert_eq!(c.accels, accels, "{}", c.name);
    }
    // And the rows the palette shows.
    palette::show(&f.state);
    palette::set_query(&f.state, "build");
    let rows = palette::visible_rows(&f.state);
    let build = rows.iter().find(|r| r.key == "win.build").unwrap();
    assert_eq!(canon(&build.accel), canon("<Control>b"));
    palette::set_query(&f.state, "save");
    let rows = palette::visible_rows(&f.state);
    assert_eq!(rows[0].key, "win.save");
    assert_eq!(rows[0].accel, "");
    // Back to the defaults.
    let mut config = (*f.state.config.get()).clone();
    config.keys.bindings.clear();
    f.state.set_config(Rc::new(config));
    assert_eq!(accels("win.build"), canon("F5"));
    assert_eq!(accels("win.save"), canon("<Control>s"));
    f.close_dialogs();
}

fn quick_actions() {
    let f = fixture("quick", &[("main.tex", MAIN)]);
    let editor = f.open("main.tex");
    let quick: Vec<Command> = palette::commands(&f.state)
        .into_iter()
        .filter(|c| c.quick)
        .collect();
    let labels: Vec<&str> = quick.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Explain",
            "Proofread",
            "Make this proof more detailed",
            "Convert to align",
            "Translate to English"
        ],
        "the quick actions of prompts.toml, not the Problems-only one"
    );
    for c in &quick {
        assert_eq!(c.group, ShortcutGroup::Agent);
        assert!(c.name.starts_with("win.quick-"), "{}", c.name);
        assert!(!c.enabled, "no selection");
        assert_eq!(c.reason.as_deref(), Some("Select some text first"));
    }
    // With a selection they are available.
    let buffer = editor.buffer();
    let (start, end) = (buffer.iter_at_offset(0), buffer.iter_at_offset(9));
    buffer.select_range(&start, &end);
    common::pump_for(Duration::from_millis(20));
    let c = f.command("win.quick-proofread");
    assert!(c.enabled && c.reason.is_none());
    // A disabled action shows its reason, and choosing it rings the bell and keeps the
    // palette open.
    let pdf = f.command("win.pdf-search");
    assert!(!pdf.enabled);
    assert_eq!(
        pdf.reason.as_deref(),
        Some("Click into the PDF preview first")
    );
    palette::show(&f.state);
    palette::set_query(&f.state, "search in pdf");
    let rows = palette::visible_rows(&f.state);
    assert_eq!(rows[0].key, "win.pdf-search");
    assert!(!rows[0].enabled);
    assert!(
        rows[0]
            .subtitle
            .contains("Click into the PDF preview first")
    );
    assert!(!palette::activate_selected(&f.state));
    common::pump_for(Duration::from_millis(30));
    assert!(palette::is_open(&f.state));
    f.close_dialogs();
}

/// The names of the best matches of `query` (with `recent`), from the real commands.
fn ranked(commands: &[Command], query: &str, recent: &[&str]) -> Vec<String> {
    let recent: Vec<String> = recent.iter().map(|s| (*s).to_owned()).collect();
    palette::rank(commands, query, &recent)
        .iter()
        .map(|r| commands[r.index].name.clone())
        .collect()
}

fn ranking_table() {
    let f = fixture("ranking", &[("main.tex", MAIN)]);
    let _editor = f.open("main.tex");
    let commands = palette::commands(&f.state);
    // (query, recent, expected best match)
    let table: &[(&str, &[&str], &str)] = &[
        ("save", &[], "win.save"),
        ("save all", &[], "win.save-all"),
        ("palette", &[], "win.command-palette"),
        ("prefs", &[], "win.preferences"),
        ("prefernces", &[], "win.preferences"),
        ("keyboard", &[], "win.shortcuts"),
        ("build", &[], "win.build"),
        ("stop build", &[], "win.stop-build"),
        ("clean", &[], "win.clean-build"),
        ("next problem", &[], "win.problem-next"),
        ("prev problem", &[], "win.problem-prev"),
        ("go def", &[], "win.goto-definition"),
        ("references", &[], "win.find-references"),
        ("rename", &[], "win.rename-label"),
        ("accept", &[], "win.review-accept"),
        ("accept all", &[], "win.review-accept-all"),
        ("all accept", &[], "win.review-accept-all"),
        ("accept file", &[], "win.review-accept-file"),
        ("zoom in", &[], "win.pdf-zoom-in"),
        ("fit page", &[], "win.pdf-fit-page"),
        ("100", &[], "win.pdf-zoom-reset"),
        ("open pdf", &[], "win.pdf-open-external"),
        ("show in files", &[], "win.pdf-show-in-folder"),
        ("dark", &[], "win.pdf-invert"),
        ("thumb", &[], "win.toggle-pdf-sidebar"),
        ("vim", &[], "win.toggle-vim"),
        ("toggle pdf", &[], "win.toggle-pdf"),
        ("sync", &[], "win.sync-forward"),
        ("hist", &[], "win.history"),
        ("proofread", &[], "win.quick-proofread"),
        ("go to file", &[], "win.quick-open"),
        // Recent commands win ties, never a clearly better match.
        (
            "accept",
            &["win.review-accept-all"],
            "win.review-accept-all",
        ),
        ("build", &["win.stop-build"], "win.build"),
        ("", &["win.build", "win.save"], "win.build"),
    ];
    let mut failures = Vec::new();
    for (query, recent, expected) in table {
        let got = ranked(&commands, query, recent);
        if got.first().map(String::as_str) != Some(*expected) {
            failures.push(format!(
                "{query:?} (recent {recent:?}): expected {expected}, got {:?}",
                &got[..got.len().min(4)]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // Without a query: the recent ones in order, then the registry order.
    let all = ranked(&commands, "", &["win.save", "win.build"]);
    let rest: Vec<&str> = commands
        .iter()
        .map(|c| c.name.as_str())
        .filter(|n| !["win.save", "win.build"].contains(n))
        .collect();
    assert_eq!(all[..2], ["win.save", "win.build"]);
    assert_eq!(all[2..], rest);
    assert_eq!(all.len(), commands.len());
    // Nothing matches nonsense; every word must match.
    assert!(ranked(&commands, "qxzw", &[]).is_empty());
    assert!(ranked(&commands, "zoom qxzw", &[]).is_empty());
    // Matched characters are reported for bold rendering.
    let r = &palette::rank(&commands, "zoom", &[])[0];
    assert_eq!(&commands[r.index].label[..4], "Zoom");
    assert_eq!(r.positions, [0, 1, 2, 3]);
}

fn runs_command() {
    let f = fixture("runs", &[("main.tex", MAIN)]);
    let editor = f.open("main.tex");
    palette::set_recent(Vec::new());
    editor.view().grab_focus();
    let shown = f.state.sidebar.split.shows_sidebar();
    palette::show(&f.state);
    assert!(palette::is_open(&f.state));
    assert_eq!(
        f.state.window.visible_dialog().as_ref(),
        palette::dialog(&f.state).as_ref()
    );
    // The full list first, then filtered as the query is typed.
    assert_eq!(
        palette::visible(&f.state).len(),
        palette::commands(&f.state).len()
    );
    palette::set_query(&f.state, "sidebar");
    assert_eq!(
        palette::selected(&f.state).as_deref(),
        Some("win.toggle-sidebar")
    );
    // Down and Up move the selection and stop at the ends.
    let visible = palette::visible(&f.state);
    palette::move_selection(&f.state, 1);
    assert_eq!(palette::selected(&f.state).as_ref(), visible.get(1));
    palette::move_selection(&f.state, -5);
    assert_eq!(
        palette::selected(&f.state).as_deref(),
        Some("win.toggle-sidebar")
    );
    palette::move_selection(&f.state, 100);
    assert_eq!(palette::selected(&f.state).as_ref(), visible.last());
    palette::move_selection(&f.state, -100);
    // Enter: the dialog closes, then the command runs.
    assert!(palette::activate_selected(&f.state));
    common::pump_until(TIMEOUT, || {
        f.state.sidebar.split.shows_sidebar() != shown && !palette::is_open(&f.state)
    });
    assert!(f.state.window.visible_dialog().is_none());
    assert_eq!(palette::recent(), ["win.toggle-sidebar"]);
    // Scripted windows never write the recent commands.
    assert!(f.state.paths.is_none());
    // The list is the same again; the recent command is first without a query.
    palette::show(&f.state);
    assert_eq!(
        palette::visible(&f.state).first().map(String::as_str),
        Some("win.toggle-sidebar")
    );
    let first = &palette::visible_rows(&f.state)[0];
    assert_eq!(first.badge.as_deref(), Some("Recent"));
    // Escape: nothing runs.
    palette::close(&f.state);
    common::pump_until(TIMEOUT, || !palette::is_open(&f.state));
    common::pump_for(Duration::from_millis(30));
    assert_ne!(f.state.sidebar.split.shows_sidebar(), shown);
    assert_eq!(palette::recent(), ["win.toggle-sidebar"]);
    assert_eq!(editor.document().text(), MAIN);
}

fn focus_back() {
    let f = fixture("focus-back", &[("main.tex", MAIN)]);
    let pdf_file = f.dir.join("main.pdf");
    std::fs::copy(common::fixtures().join("proj/main.pdf"), &pdf_file).unwrap();
    let _editor = f.open("main.tex");
    let pdf = f.state.pdf.get().unwrap();
    f.state.pdf_pane.set_visible(true);
    pdf.open(&pdf_file);
    common::pump_until(TIMEOUT, || {
        pdf.pdf().is_some() && pdf.view().is_mapped() && pdf.view().height() > 0
    });
    assert!(pdf.view().grab_focus());
    let search = f.state.window.lookup_action("pdf-search").unwrap();
    common::pump_until(TIMEOUT, || search.is_enabled());
    // A command added at run time that records where the focus is when it runs.
    let focus_at_run: Rc<std::cell::RefCell<Option<bool>>> = Rc::default();
    let log = focus_at_run.clone();
    let (view, window) = (pdf.view().clone(), f.state.window.clone());
    let probe = gio::SimpleAction::new("test-focus-probe", None);
    probe.connect_activate(move |_, _| {
        let in_pdf = gtk::prelude::GtkWindowExt::focus(&window)
            .is_some_and(|w| w == *view.upcast_ref::<gtk::Widget>() || w.is_ancestor(&view));
        log.replace(Some(in_pdf));
    });
    f.state.window.add_action(&probe);
    app::describe_action(
        "win.test-focus-probe",
        "Focus Probe",
        ShortcutGroup::General,
        None,
    );
    // The palette sees the window behind it: the PDF has the focus, so its search is there.
    palette::show(&f.state);
    let c = f.command("win.pdf-search");
    assert!(c.enabled && c.reason.is_none(), "{c:?}");
    palette::set_query(&f.state, "focus probe");
    assert_eq!(
        palette::selected(&f.state).as_deref(),
        Some("win.test-focus-probe")
    );
    assert!(palette::activate_selected(&f.state));
    common::pump_until(TIMEOUT, || focus_at_run.borrow().is_some());
    assert_eq!(
        *focus_at_run.borrow(),
        Some(true),
        "the PDF had the focus back when the command ran"
    );
    assert!(search.is_enabled());
    f.state.window.remove_action("test-focus-probe");
}

fn recent_persist() {
    let f = fixture("recent", &[("main.tex", MAIN)]);
    let xdg = f.dir.join("xdg");
    let paths = Paths::from_vars(|name| match name {
        "HOME" => Some(xdg.join("home").into()),
        "XDG_CONFIG_HOME" => Some(xdg.join("config").into()),
        "XDG_STATE_HOME" => Some(xdg.join("state").into()),
        "XDG_DATA_HOME" => Some(xdg.join("data").into()),
        "XDG_CACHE_HOME" => Some(xdg.join("cache").into()),
        "XDG_RUNTIME_DIR" => Some(xdg.join("run").into()),
        _ => None,
    })
    .unwrap();
    assert!(paths.state_dir.starts_with(&f.dir));
    let file = paths.state_dir.join("palette.json");
    drop(f);
    let g = fixture_with(
        "recent-2",
        &[("main.tex", MAIN)],
        Some(paths.clone()),
        |_| {},
    );
    let _editor = g.open("main.tex");
    // A file from an earlier run is read the first time (invalid names are dropped).
    std::fs::create_dir_all(&paths.state_dir).unwrap();
    std::fs::write(&file, r#"["win.build", "not an action", "win.save"]"#).unwrap();
    palette::forget_recent();
    assert_eq!(palette::recent_for(&g.state), ["win.build", "win.save"]);
    palette::show(&g.state);
    palette::set_query(&g.state, "vim mode");
    assert_eq!(
        palette::selected(&g.state).as_deref(),
        Some("win.toggle-vim")
    );
    assert!(palette::activate_selected(&g.state));
    common::pump_until(TIMEOUT, || {
        std::fs::read_to_string(&file).is_ok_and(|t| t.starts_with("[\"win.toggle-vim\""))
    });
    let saved: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved, ["win.toggle-vim", "win.build", "win.save"]);
    assert!(g.state.vim_enabled(), "the command ran");
    g.state.set_vim_enabled(false);
    palette::set_recent(Vec::new());
}

/// Every widget inside `widget`, depth first.
fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut out = Vec::new();
    let mut stack = vec![widget.clone()];
    while let Some(w) = stack.pop() {
        let mut child = w.last_child();
        while let Some(c) = child {
            child = c.prev_sibling();
            stack.push(c);
        }
        out.push(w);
    }
    out
}

fn rows_widgets() {
    let f = fixture("rows", &[("main.tex", MAIN)]);
    let _editor = f.open("main.tex");
    palette::set_recent(vec!["win.toggle-pdf".into()]);
    palette::show(&f.state);
    palette::set_query(&f.state, "pdf");
    let dialog = palette::dialog(&f.state).unwrap();
    common::pump_until(TIMEOUT, || dialog.is_mapped() && dialog.height() > 0);
    assert!(block_on(testmode::wait_for_frames(&f.state.window, 2)));
    let widgets = descendants(dialog.upcast_ref());
    // Keycaps of the accelerators, the bold match, the dim reason of the greyed-out row.
    let shortcuts: Vec<String> = widgets
        .iter()
        .filter_map(|w| w.downcast_ref::<adw::ShortcutLabel>())
        .filter(|s| s.is_visible())
        .map(|s| s.accelerator().to_string())
        .collect();
    assert!(shortcuts.contains(&"F8".to_owned()), "{shortcuts:?}");
    assert!(
        shortcuts.contains(&"<Control>f".to_owned()),
        "{shortcuts:?}"
    );
    let markups: Vec<String> = widgets
        .iter()
        .filter_map(|w| w.downcast_ref::<gtk::Label>())
        .filter(|l| l.is_visible())
        .map(|l| l.label().to_string())
        .collect();
    assert!(
        markups.iter().any(|m| m == "Show <b>PDF</b> Preview"),
        "{markups:?}"
    );
    assert!(
        markups
            .iter()
            .any(|m| m.contains("Click into the PDF preview first")),
        "{markups:?}"
    );
    assert!(markups.iter().any(|m| m == "Recent"), "{markups:?}");
    let insensitive = widgets.iter().any(|w| {
        w.downcast_ref::<gtk::Label>()
            .is_some_and(|l| l.label().contains("Search in"))
            && !w.is_sensitive()
    });
    assert!(insensitive, "the unavailable command is greyed out");
    // The focus is in the search entry.
    let entry = widgets
        .iter()
        .find_map(|w| w.downcast_ref::<gtk::SearchEntry>().cloned())
        .unwrap();
    assert_eq!(entry.text(), "pdf");
    snapshot(&f, "palette-light.png");
    let style = adw::StyleManager::default();
    style.set_color_scheme(adw::ColorScheme::ForceDark);
    assert!(block_on(testmode::wait_for_frames(&f.state.window, 1)));
    snapshot(&f, "palette-dark.png");
    style.set_color_scheme(adw::ColorScheme::Default);
    palette::set_recent(Vec::new());
    f.close_dialogs();
}

/// Saves a snapshot of the window when `LEMMA_TEST_SNAPSHOTS` names a directory.
fn snapshot(f: &Fixture, name: &str) {
    if let Some(dir) = std::env::var_os("LEMMA_TEST_SNAPSHOTS") {
        let path = PathBuf::from(dir).join(name);
        block_on(testmode::snapshot_next_frame(&f.state.window, &path)).unwrap();
    }
}

const PROJECT: &[(&str, &str)] = &[
    ("main.tex", MAIN),
    ("chapters/yoneda.tex", "\\section{Yoneda}\n"),
    ("refs.bib", "@book{a, title={A}}\n"),
    ("notes.md", "# Notes\n"),
    ("appendix.tex", "\\section{Appendix}\n"),
    ("deep/er/z.sty", "% z\n"),
    ("figures/plot.png", "not text"),
    ("latexmkrc", "$pdf_mode = 1;\n"),
    (".build/main.aux", "\\relax\n"),
    (".git/HEAD", "ref: refs/heads/main\n"),
    ("build/out.tex", "% build output\n"),
];

fn quick_open_order() {
    let f = fixture_with("quick-order", PROJECT, None, |c| {
        c.build.outdir = "build".into();
    });
    let _appendix = f.open("appendix.tex");
    let _main = f.open("main.tex");
    // The project index: main.tex includes the chapter and the bibliography.
    {
        let mut index = f.state.workspace.index.borrow_mut();
        for file in ["main.tex", "chapters/yoneda.tex"] {
            let text = std::fs::read_to_string(f.dir.join(file)).unwrap();
            let idx = lemma_syntax::index_file(&text);
            index.update_file(f.path(file), std::sync::Arc::new(idx));
        }
        index
            .bibs
            .insert(f.path("refs.bib"), std::sync::Arc::new(Vec::new()));
    }
    let candidates = quick_open::candidates(&f.state);
    let shown: Vec<(&str, Source)> = candidates
        .iter()
        .map(|c| (c.display.as_str(), c.source))
        .collect();
    let yoneda = common::shown("chapters/yoneda.tex");
    assert_eq!(
        shown,
        [
            ("appendix.tex", Source::Tab),
            ("main.tex", Source::Tab),
            (yoneda.as_str(), Source::Index),
            ("refs.bib", Source::Index),
        ],
        "tabs first (the active one last), then the index"
    );
    // The walk: sources only; hidden directories and the build directory are skipped.
    let skip = vec![f.dir.join("build")];
    let walked: Vec<String> = quick_open::walk_files(&f.dir, &skip)
        .iter()
        .map(|p| p.strip_prefix(&f.dir).unwrap().display().to_string())
        .map(|p| p.replace(std::path::MAIN_SEPARATOR, "/"))
        .collect();
    assert_eq!(
        walked,
        [
            "appendix.tex",
            "latexmkrc",
            "main.tex",
            "notes.md",
            "refs.bib",
            "chapters/yoneda.tex",
            "deep/er/z.sty"
        ]
    );
    // The picker: tabs and index at once, the rest when the walk is done.
    quick_open::show(&f.state);
    assert!(quick_open::is_open(&f.state));
    common::pump_until(TIMEOUT, || palette::visible(&f.state).len() == 7);
    let rel = |key: &String| {
        Path::new(key)
            .strip_prefix(&f.dir)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| key.clone())
            .replace(std::path::MAIN_SEPARATOR, "/")
    };
    let visible: Vec<String> = palette::visible(&f.state).iter().map(rel).collect();
    assert_eq!(
        visible,
        [
            "appendix.tex",
            "main.tex",
            "chapters/yoneda.tex",
            "refs.bib",
            "latexmkrc",
            "notes.md",
            "deep/er/z.sty"
        ]
    );
    let rows = palette::visible_rows(&f.state);
    assert_eq!(rows[0].badge.as_deref(), Some("Open"));
    assert_eq!(rows[2].title, "yoneda.tex");
    if std::env::var_os("LEMMA_TEST_SNAPSHOTS").is_some() {
        palette::set_query(&f.state, "tex");
        let dialog = palette::dialog(&f.state).unwrap();
        common::pump_until(TIMEOUT, || dialog.is_mapped());
        assert!(block_on(testmode::wait_for_frames(&f.state.window, 2)));
        snapshot(&f, "quick-open.png");
        palette::set_query(&f.state, "");
    }
    assert_eq!(rows[2].subtitle, "chapters");
    assert_eq!(rows[2].badge, None);
    // An unsaved tab says so.
    f.state
        .active_editor()
        .unwrap()
        .buffer()
        .insert_at_cursor("x");
    f.close_dialogs();
    let candidates = quick_open::candidates(&f.state);
    assert!(
        candidates
            .iter()
            .any(|c| c.display == "main.tex" && c.dirty)
    );
    quick_open::show(&f.state);
    let rows = palette::visible_rows(&f.state);
    assert_eq!(rows[1].badge.as_deref(), Some("Unsaved"));
    f.close_dialogs();
}

fn quick_open_ranks() {
    let f = fixture("quick-rank", PROJECT);
    let _main = f.open("main.tex");
    let file = |display: &str, source| FileCandidate {
        path: f.dir.join(display),
        display: display.into(),
        source,
        dirty: false,
    };
    let files = [
        file("yoneda/notes.md", Source::Walk),
        file("chapters/yoneda.tex", Source::Walk),
        file("main.tex", Source::Tab),
        file("appendix.tex", Source::Walk),
        file("chapters/appendix-b.tex", Source::Index),
    ];
    let best = |q: &str| -> Vec<&str> {
        quick_open::rank_files(&files, q)
            .iter()
            .map(|r| files[r.index].display.as_str())
            .collect()
    };
    assert_eq!(best("yon")[0], "chapters/yoneda.tex", "file names first");
    assert_eq!(best("yoneda notes")[0], "yoneda/notes.md");
    assert_eq!(best("chap yon")[0], "chapters/yoneda.tex");
    assert_eq!(best("main")[0], "main.tex");
    assert_eq!(best("tex")[0], "main.tex", "an open tab wins a tie");
    assert_eq!(
        best("appendix")[..2],
        ["chapters/appendix-b.tex", "appendix.tex"],
        "the index bonus"
    );
    assert!(best("qqq").is_empty());

    // Choosing a file opens it.
    quick_open::show(&f.state);
    common::pump_until(TIMEOUT, || palette::visible(&f.state).len() >= 6);
    palette::set_query(&f.state, "yoneda");
    let selected = palette::selected(&f.state).unwrap();
    assert_eq!(PathBuf::from(&selected), f.path("chapters/yoneda.tex"));
    let row = &palette::visible_rows(&f.state)[0];
    assert_eq!(row.title_positions, [0, 1, 2, 3, 4, 5]);
    assert!(palette::activate_selected(&f.state));
    common::pump_until(TIMEOUT, || {
        f.active_path() == Some(f.path("chapters/yoneda.tex"))
    });
    assert!(!quick_open::is_open(&f.state));
    // An open file's tab is selected again.
    quick_open::show(&f.state);
    palette::set_query(&f.state, "main");
    assert!(palette::activate_selected(&f.state));
    common::pump_until(TIMEOUT, || f.active_path() == Some(f.path("main.tex")));
    assert_eq!(f.state.editors().len(), 2);
}

/// A file whose name is not UTF-8 (Latin-1 `café.tex`) is listed with replacement characters,
/// and choosing it opens that very file (also at a line), not a new empty one of the shown name.
#[cfg(unix)]
fn quick_open_latin1_names() {
    use std::os::unix::ffi::OsStrExt as _;
    let f = fixture("quick-latin1", PROJECT);
    let _main = f.open("main.tex");
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.tex");
    std::fs::write(f.dir.join(name), "caf\n").unwrap();
    let path = lemma_app::workspace::normalize(&f.dir.join(name));
    for query in ["caf", "caf:1"] {
        quick_open::show(&f.state);
        common::pump_until(TIMEOUT, || {
            palette::set_query(&f.state, query);
            palette::visible(&f.state).len() == 1
        });
        assert!(palette::activate_selected(&f.state));
        common::pump_until(TIMEOUT, || f.active_path() == Some(path.clone()));
        let editor = f.state.active_editor().unwrap();
        assert_eq!(editor.document().text(), "caf\n", "{query}");
        assert!(!editor.document().is_dirty());
        f.state.close_editor(&editor, true);
        common::pump_until(TIMEOUT, || f.active_path() != Some(path.clone()));
    }
}

/// Go to Line: `:N` and `:N:C` in the active document, `file:N` in the files that match.
fn quick_open_lines() {
    let f = fixture("quick-lines", PROJECT);
    let main = f.open("main.tex");
    let (main_path, yoneda) = (f.path("main.tex"), f.path("chapters/yoneda.tex"));
    let title = |i: usize| palette::visible_rows(&f.state)[i].title.clone();
    // `:` (Ctrl+G) asks for a number, with the document's lines.
    quick_open::show_goto_line(&f.state);
    assert!(quick_open::is_open(&f.state));
    let rows = palette::visible_rows(&f.state);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].title.as_str(), rows[0].subtitle.as_str()),
        ("Type a line number", "main.tex, 6 lines")
    );
    assert!(!rows[0].enabled);
    assert!(!palette::activate_selected(&f.state), "nothing to choose");
    // One row; a line past the end is the last one (the final line break makes none).
    palette::set_query(&f.state, ":4");
    assert_eq!(
        palette::visible(&f.state),
        [quick_open::line_key(&main_path, 4, None)]
    );
    assert_eq!(title(0), "Go to line 4");
    palette::set_query(&f.state, ":999999");
    assert_eq!(title(0), "Go to line 6");
    palette::set_query(&f.state, ":0");
    assert_eq!(title(0), "Go to line 1");
    // A column; Back returns from the jump.
    palette::set_query(&f.state, ":4:3");
    assert_eq!(title(0), "Go to line 4, column 3");
    let start = main.cursor_offset();
    assert!(palette::activate_selected(&f.state));
    let hello = MAIN.find("Hello.").unwrap();
    common::pump_until(TIMEOUT, || main.cursor_offset() == hello + 2);
    assert!(goto::back(&f.state));
    common::pump_until(TIMEOUT, || main.cursor_offset() == start);

    // `file:N`: the files that match, each to that line.
    quick_open::show(&f.state);
    common::pump_until(TIMEOUT, || palette::visible(&f.state).len() >= 6);
    palette::set_query(&f.state, "yon:1");
    let rows = palette::visible_rows(&f.state);
    assert_eq!(rows[0].key, quick_open::line_key(&yoneda, 1, None));
    assert_eq!(rows[0].title, "yoneda.tex");
    assert_eq!(rows[0].badge.as_deref(), Some("Line 1"));
    // An open document's lines clamp the line.
    palette::set_query(&f.state, "main.tex:99:2");
    let rows = palette::visible_rows(&f.state);
    assert_eq!(rows[0].key, quick_open::line_key(&main_path, 6, Some(2)));
    assert_eq!(rows[0].badge.as_deref(), Some("Line 6, column 2"));
    // As TeX writes it, and absolute.
    palette::set_query(&f.state, "./chapters/yoneda.tex:1:");
    assert_eq!(
        palette::selected(&f.state),
        Some(quick_open::line_key(&yoneda, 1, None))
    );
    palette::set_query(&f.state, &format!("{}:1", yoneda.display()));
    assert_eq!(
        palette::selected(&f.state),
        Some(quick_open::line_key(&yoneda, 1, None))
    );
    assert!(palette::activate_selected(&f.state));
    common::pump_until(TIMEOUT, || f.active_path() == Some(yoneda.clone()));
    assert_eq!(f.state.active_editor().unwrap().cursor_offset(), 0);
    assert!(goto::back(&f.state));
    common::pump_until(TIMEOUT, || {
        f.active_path() == Some(main_path.clone()) && main.cursor_offset() == start
    });

    // Without a document, `:4` asks for a file name.
    for editor in f.state.editors() {
        f.state.close_editor(&editor, true);
    }
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    quick_open::show_goto_line(&f.state);
    palette::set_query(&f.state, ":4");
    let rows = palette::visible_rows(&f.state);
    assert_eq!(rows[0].title, "No document is open");
    assert!(!rows[0].enabled);
    f.close_dialogs();
}

fn pickers_replace() {
    let f = fixture("replace", PROJECT);
    let _main = f.open("main.tex");
    palette::show(&f.state);
    palette::set_query(&f.state, "build");
    assert!(palette::is_open(&f.state));
    // The same picker again keeps its query (selected, to type over).
    palette::show(&f.state);
    assert!(palette::is_open(&f.state));
    assert_eq!(palette::selected(&f.state).as_deref(), Some("win.build"));
    // Quick open replaces it.
    let first = palette::dialog(&f.state).unwrap();
    quick_open::show(&f.state);
    assert!(quick_open::is_open(&f.state) && !palette::is_open(&f.state));
    common::pump_until(TIMEOUT, || !first.is_mapped());
    assert_ne!(palette::dialog(&f.state).as_ref(), Some(&first));
    common::pump_for(Duration::from_millis(50));
    assert!(f.state.active_editor().is_some());
    // The command palette runs other dialogs: the shortcuts window opens over nothing else.
    palette::show(&f.state);
    palette::set_query(&f.state, "keyboard shortcuts");
    assert!(palette::activate_selected(&f.state));
    common::pump_until(TIMEOUT, || shortcuts::dialog(&f.state).is_some());
    common::pump_until(TIMEOUT, || !palette::is_open(&f.state));
    f.close_dialogs();
    // Preferences from the palette.
    palette::show(&f.state);
    palette::set_query(&f.state, "preferences");
    assert!(palette::activate_selected(&f.state));
    common::pump_until(TIMEOUT, || lemma_app::prefs::dialog(&f.state).is_some());
    f.close_dialogs();
}

fn shortcuts_groups() {
    let f = fixture("shortcuts", &[("main.tex", MAIN)]);
    let _main = f.open("main.tex");
    let sections = shortcuts::sections(&f.state);
    let groups: Vec<ShortcutGroup> = sections.iter().map(|(g, _)| *g).collect();
    assert_eq!(groups, ShortcutGroup::ALL);
    for (group, entries) in &sections {
        assert!(!entries.is_empty(), "{} has shortcuts", group.title());
        for e in entries {
            assert!(!e.title.is_empty() && !e.accel.is_empty(), "{e:?}");
        }
    }
    // Accelerators in GTK's spelling; sequences (`g+d`) and keys (`Control_L`) as written.
    let find = |group: ShortcutGroup, title: &str| {
        sections
            .iter()
            .find(|(g, _)| *g == group)
            .and_then(|(_, list)| list.iter().find(|e| e.title == title))
            .map(|e| {
                if e.accel.contains('+') {
                    e.accel.clone()
                } else {
                    canon(&e.accel)
                }
            })
    };
    use ShortcutGroup::*;
    let table = [
        (General, "Save", "<Control>s"),
        (General, "Command Palette", "<Control><Shift>p"),
        (General, "Keyboard Shortcuts", "<Control>question"),
        (Navigation, "Go to File…", "<Control>p"),
        (Navigation, "Go to Definition", "F12"),
        (
            Navigation,
            "Go to the definition under the pointer",
            "Control_L",
        ),
        (Editing, "Rename Label", "F2"),
        (Editing, "Show completions", "<Control>space"),
        (Review, "Accept Change", "<Alt>y"),
        (Agent, "Edit with Agent…", "<Control>k"),
        (
            Agent,
            "Answer the agent's permission card: once / always / reject",
            "y <Shift>y n",
        ),
        (
            Agent,
            "Prompt box: the previous / next prompt you sent",
            "Up Down",
        ),
        (BuildPdf, "Build", "F5"),
        (BuildPdf, "Next Problem", "F4"),
        (BuildPdf, "Previous Problem", "<Shift>F4"),
        (Vim, "Go to Definition", "g+d"),
        (Vim, "Next Problem", "bracketright+e"),
        (Vim, "Previous Problem", "bracketleft+e"),
        (Vim, "Show Hover", "<Shift>k"),
        (Vim, "Next Change", "bracketright+h"),
        (Vim, "Focus Agent Prompt", "space+a"),
        (
            Vim,
            "Go back after a jump (else Vim's jump list)",
            "<Control>o",
        ),
        (Vim, "Jump to the matching delimiter", "percent"),
    ];
    for (group, title, accel) in table {
        let wanted = if accel.contains('+') {
            accel.to_owned()
        } else {
            canon(accel)
        };
        assert_eq!(find(group, title), Some(wanted), "{title}");
    }
    // Actions without a key are not listed.
    assert_eq!(find(Editing, "Local History"), None);

    // The dialog has one section per group, titled, with the items.
    shortcuts::show(&f.state);
    let dialog = shortcuts::dialog(&f.state).expect("the shortcuts dialog");
    common::pump_until(TIMEOUT, || dialog.is_mapped());
    assert_eq!(
        f.state.window.visible_dialog().as_ref(),
        Some(dialog.upcast_ref())
    );
    let widgets = descendants(dialog.upcast_ref());
    let labels: Vec<String> = widgets
        .iter()
        .filter_map(|w| w.downcast_ref::<gtk::Label>())
        .map(|l| l.label().to_string())
        .collect();
    for group in ShortcutGroup::ALL {
        assert!(
            labels.iter().any(|l| l == group.title()),
            "the section {} is shown: {labels:?}",
            group.title()
        );
    }
    assert!(labels.iter().any(|l| l == "Go to Definition"));
    // Shown again: the same dialog.
    shortcuts::show(&f.state);
    assert_eq!(shortcuts::dialog(&f.state).as_ref(), Some(&dialog));
    assert!(block_on(testmode::wait_for_frames(&f.state.window, 1)));
    snapshot(&f, "shortcuts.png");
    f.close_dialogs();
    common::pump_until(TIMEOUT, || shortcuts::dialog(&f.state).is_none());
}

fn shortcuts_overrides() {
    let f = fixture("shortcuts-keys", &[("main.tex", MAIN)]);
    let _main = f.open("main.tex");
    let mut config = (*f.state.config.get()).clone();
    config
        .keys
        .bindings
        .insert("win.build".into(), "<Control>b".into());
    config
        .keys
        .bindings
        .insert("win.save".into(), String::new());
    config.vim.normal.insert("gd".into(), String::new());
    config
        .vim
        .normal
        .insert("<Space>p".into(), "win.command-palette".into());
    f.state.set_config(Rc::new(config));
    let sections: BTreeMap<ShortcutGroup, Vec<shortcuts::ShortcutEntry>> =
        shortcuts::sections(&f.state).into_iter().collect();
    let accel = |group: ShortcutGroup, title: &str| {
        sections[&group]
            .iter()
            .find(|e| e.title == title)
            .map(|e| e.accel.clone())
    };
    assert_eq!(
        accel(ShortcutGroup::BuildPdf, "Build").map(|a| canon(&a)),
        Some(canon("<Control>b"))
    );
    assert_eq!(accel(ShortcutGroup::General, "Save"), None, "removed");
    assert_eq!(
        accel(ShortcutGroup::Vim, "Go to Definition"),
        None,
        "unmapped"
    );
    assert_eq!(
        accel(ShortcutGroup::Vim, "Command Palette").as_deref(),
        Some("space+p")
    );
}

fn shortcut_labels() {
    let cases = [
        ("Tab / Shift+Tab", "Tab <Shift>Tab", false),
        ("Ctrl+Space", "<Control>space", false),
        ("Ctrl+Click", "Control_L", true),
        ("Ctrl+Click in the PDF", "Control_L", true),
        ("Ctrl+O", "<Control>o", false),
        ("%", "percent", false),
        ("y / Shift+Y / n", "y <Shift>y n", false),
        ("Up / Down", "Up Down", false),
        ("F12", "F12", false),
        ("Alt+]", "<Alt>bracketright", false),
        ("h / l / Left / Right", "h l Left Right", false),
        (
            "Ctrl+Plus / Ctrl+Minus",
            "<Control>plus <Control>minus",
            false,
        ),
        ("Ctrl+1", "<Control>1", false),
    ];
    for (label, accel, click) in cases {
        assert_eq!(
            shortcuts::key_accelerator(label),
            Some((accel.to_owned(), click)),
            "{label}"
        );
    }
    assert_eq!(shortcuts::key_accelerator("Hyper+x"), None);
    // Every key of the registry converts, and adw parses it without complaint.
    for (keys, _, _) in app::KEY_LAYER_SHORTCUTS {
        let (accel, _) = shortcuts::key_accelerator(keys).unwrap_or_else(|| panic!("{keys}"));
        for alternative in accel.split(' ') {
            for key in alternative.split('+') {
                assert!(gtk::accelerator_parse(key).is_some(), "{keys}: {key}");
            }
        }
    }
    // Vim sequences.
    for (keys, accel) in [
        ("gd", Some("g+d")),
        ("]h", Some("bracketright+h")),
        ("<Space>a", Some("space+a")),
        ("K", Some("<Shift>k")),
        ("<C-k>", Some("<Control>k")),
        ("<lt>", Some("less")),
        ("%", Some("percent")),
        ("<S-Tab>", Some("<Shift>Tab")),
        ("<M-x>", Some("<Alt>x")),
        ("<Leader>x", None),
    ] {
        assert_eq!(palette::vim_accelerator(keys).as_deref(), accel, "{keys}");
    }
    // What the label shows.
    let label = adw::ShortcutLabel::new("g+d");
    let texts: Vec<String> = descendants(label.upcast_ref())
        .iter()
        .filter_map(|w| w.downcast_ref::<gtk::Label>())
        .map(|l| l.label().to_string())
        .collect();
    assert!(
        texts.contains(&"G".to_owned()) && texts.contains(&"D".to_owned()),
        "{texts:?}"
    );
}

fn demo() {
    let f = fixture("demo", &[("main.tex", MAIN)]);
    let _main = f.open("main.tex");
    palette::set_recent(Vec::new());
    block_on(palette::run_demo(f.state.clone())).unwrap();
    assert!(palette::is_open(&f.state));
    let visible = palette::visible(&f.state);
    assert_eq!(visible[0], "win.toggle-pdf", "the recent command first");
    assert!(visible.contains(&"win.pdf-search".to_owned()));
    palette::set_recent(Vec::new());
    f.close_dialogs();
}

// ----- real key events -----

mod real_keys {
    //! The palette, quick open, the shortcuts window and Preferences on real key events (a
    //! private Broadway daemon, see `tests/broadway_input`): the search entry has the keyboard,
    //! Enter runs, Escape closes, and the focus goes back to the editor. Ctrl+N in a picker is
    //! its Down (the window's accelerators, New File's among them, do not reach a dialog), and
    //! Go to Line's `:` (Ctrl+G) stays when the line number is typed.
    //!
    //! GTK drops key events whose target is not mapped yet: a dialog's entry is mapped in the
    //! dialog's first frame, which Broadway draws about a second later (on Wayland, within a
    //! frame). So the keys are typed once the picker has been drawn.

    use super::*;
    use broadway_input::{Browser, CONTROL, SHIFT};
    use std::cell::Cell;

    macro_rules! step {
        ($($arg:tt)*) => { println!("child: {}", format!($($arg)*)) };
    }

    pub fn parent() {
        broadway_input::run_child("palette_real_keys_child", 35);
    }

    /// Runs the main loop until `done`; on a timeout, fails with what the picker shows.
    fn wait(state: &WindowState, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + TIMEOUT;
        while !done() {
            if std::time::Instant::now() > deadline {
                let focus = gtk::prelude::GtkWindowExt::focus(&state.window)
                    .map(|w| format!("{} has_focus={}", w.type_().name(), w.has_focus()));
                let visible = palette::visible(state);
                panic!(
                    "timed out waiting for {what}: focus {focus:?}, query {:?}, selected {:?}, \
                     visible {:?}",
                    entry(state).map(|e| e.text().to_string()),
                    palette::selected(state),
                    &visible[..visible.len().min(4)]
                );
            }
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The search entry of the open picker.
    fn entry(state: &WindowState) -> Option<gtk::SearchEntry> {
        palette::dialog(state).and_then(|d| {
            descendants(d.upcast_ref())
                .into_iter()
                .find_map(|w| w.downcast::<gtk::SearchEntry>().ok())
        })
    }

    /// Waits until the open picker's entry has the keyboard focus and has been drawn.
    fn wait_ready(state: &WindowState, browser: &mut Browser) {
        browser.with_drawing(|| {
            wait(state, "the picker's entry", || {
                entry(state).is_some_and(|e| e.is_mapped())
                    && gtk::prelude::GtkWindowExt::focus(&state.window).is_some_and(|w| {
                        w.has_focus() && w.ancestor(gtk::SearchEntry::static_type()).is_some()
                    })
            });
            assert!(block_on(testmode::wait_for_frames(&state.window, 1)));
        });
    }

    /// Waits until the dialog `present` returns has the focus and has been drawn (Escape goes
    /// to it).
    fn wait_drawn(state: &WindowState, browser: &mut Browser, present: impl Fn() -> bool) {
        browser.with_drawing(|| {
            wait(state, "the dialog", &present);
            let dialog = state.window.visible_dialog().unwrap();
            wait(state, "the dialog's focus", || {
                dialog.is_mapped()
                    && gtk::prelude::GtkWindowExt::focus(&state.window)
                        .is_some_and(|w| w.has_focus() && w.is_mapped() && w.is_ancestor(&dialog))
            });
            assert!(block_on(testmode::wait_for_frames(&state.window, 1)));
        });
    }

    pub fn child() {
        let f = fixture_with("real-keys", PROJECT, None, |c| c.editor.vim = true);
        let editor = f.open("main.tex");
        palette::set_recent(Vec::new());
        let view = editor.view().clone();
        wait(&f.state, "the window", || f.state.window.is_active());
        view.grab_focus();
        wait(&f.state, "the view's focus", || view.has_focus());
        // Use `Browser::connect_keys_drawing()` so frames tick at full speed between keys without
        // holding a browser WebSocket across consecutive `AdwDialog` frames (which hits an
        // upstream GTK 4.24.2 `gtk4-broadwayd` `broadway-output.c:458` assertion).
        let mut browser = Browser::connect_keys_drawing();
        browser.settle = Duration::from_millis(20);
        let mode = || editor.vim_status().unwrap().mode;
        let normal = mode();

        step!("Ctrl+Shift+P, type, Down, Up, Enter");
        let shown = f.state.sidebar.split.shows_sidebar();
        browser.key(gdk::Key::P, CONTROL | SHIFT);
        wait(&f.state, "the palette", || palette::is_open(&f.state));
        wait_ready(&f.state, &mut browser);
        browser.text("sidebar");
        wait(&f.state, "the query", || {
            palette::selected(&f.state).as_deref() == Some("win.toggle-sidebar")
        });
        let second = palette::visible(&f.state).get(1).cloned();
        browser.key(gdk::Key::Down, 0);
        wait(&f.state, "Down", || palette::selected(&f.state) == second);
        browser.key(gdk::Key::Up, 0);
        wait(&f.state, "Up", || {
            palette::selected(&f.state).as_deref() == Some("win.toggle-sidebar")
        });
        browser.key(gdk::Key::Return, 0);
        wait(&f.state, "the command", || {
            !palette::is_open(&f.state) && f.state.sidebar.split.shows_sidebar() != shown
        });
        // The focus is back in the editor, nothing was typed, Vim is still in normal mode.
        f.state.sidebar.split.set_show_sidebar(shown);
        wait(&f.state, "the editor's focus", || view.has_focus());
        assert_eq!(editor.document().text(), MAIN);
        assert_eq!(mode(), normal);

        step!("Escape closes without running");
        browser.key(gdk::Key::P, CONTROL | SHIFT);
        wait(&f.state, "the palette", || palette::is_open(&f.state));
        wait_ready(&f.state, &mut browser);
        browser.text("build");
        wait(&f.state, "the query", || {
            palette::selected(&f.state).as_deref() == Some("win.build")
        });
        browser.key(gdk::Key::Escape, 0);
        wait(&f.state, "the palette to close", || {
            !palette::is_open(&f.state)
        });
        wait(&f.state, "the editor's focus", || view.has_focus());
        assert_eq!(palette::recent(), ["win.toggle-sidebar"]);
        assert_eq!(mode(), normal);

        step!("Ctrl+P opens a file");
        browser.key(gdk::Key::p, CONTROL);
        wait(&f.state, "quick open", || quick_open::is_open(&f.state));
        wait_ready(&f.state, &mut browser);
        browser.text("yoneda");
        wait(&f.state, "the file", || {
            palette::selected(&f.state).is_some_and(|s| s.ends_with("yoneda.tex"))
        });
        browser.key(gdk::Key::Return, 0);
        wait(&f.state, "the chapter", || {
            f.active_path() == Some(f.path("chapters/yoneda.tex"))
        });
        let chapter = f.state.active_editor().unwrap();
        wait(&f.state, "the chapter's focus", || {
            chapter.view().has_focus()
        });

        step!("Ctrl+Shift+P then Ctrl+P switches pickers");
        browser.key(gdk::Key::P, CONTROL | SHIFT);
        wait(&f.state, "the palette", || palette::is_open(&f.state));
        wait_ready(&f.state, &mut browser);
        browser.key(gdk::Key::p, CONTROL);
        wait(&f.state, "quick open", || quick_open::is_open(&f.state));
        wait_ready(&f.state, &mut browser);
        browser.key(gdk::Key::Escape, 0);
        wait(&f.state, "no dialog", || {
            f.state.window.visible_dialog().is_none()
        });
        wait(&f.state, "the chapter's focus", || {
            chapter.view().has_focus()
        });

        step!("Ctrl+? and Escape");
        browser.key(gdk::Key::question, CONTROL);
        wait_drawn(&f.state, &mut browser, || {
            shortcuts::dialog(&f.state).is_some()
        });
        browser.key(gdk::Key::Escape, 0);
        wait(&f.state, "no dialog", || {
            f.state.window.visible_dialog().is_none()
        });
        wait(&f.state, "the chapter's focus", || {
            chapter.view().has_focus()
        });

        step!("Ctrl+, and Escape");
        browser.key(gdk::Key::comma, CONTROL);
        wait_drawn(&f.state, &mut browser, || {
            lemma_app::prefs::dialog(&f.state).is_some()
        });
        browser.key(gdk::Key::Escape, 0);
        wait(&f.state, "no dialog", || {
            f.state.window.visible_dialog().is_none()
        });
        wait(&f.state, "the chapter's focus", || {
            chapter.view().has_focus()
        });
        assert_eq!(
            chapter.document().text(),
            "\\section{Yoneda}\n",
            "no key reached the editor"
        );
        assert_eq!(mode(), normal);

        step!("Ctrl+N in quick open is its Down, not New File");
        let asked = Rc::new(Cell::new(0));
        let count = asked.clone();
        lemma_app::file_commands::set_dialog_hook(Some(Box::new(move |_| {
            count.set(count.get() + 1);
            None
        })));
        browser.key(gdk::Key::p, CONTROL);
        wait(&f.state, "quick open", || quick_open::is_open(&f.state));
        wait_ready(&f.state, &mut browser);
        let second = palette::visible(&f.state).get(1).cloned();
        assert!(second.is_some());
        browser.key(gdk::Key::n, CONTROL);
        wait(&f.state, "Ctrl+N to move the selection", || {
            palette::selected(&f.state) == second
        });
        common::pump_for(Duration::from_millis(50));
        assert_eq!(asked.get(), 0, "Ctrl+N ran New File in the picker");
        browser.key(gdk::Key::Escape, 0);
        wait(&f.state, "no dialog", || {
            f.state.window.visible_dialog().is_none()
        });

        step!("Ctrl+G, a line number and Enter, then Alt+Left (Vim off)");
        f.state.set_vim_enabled(false);
        f.state.select_editor(&editor);
        wait(&f.state, "the editor's focus", || view.has_focus());
        let start = editor.cursor_offset();
        browser.key(gdk::Key::g, CONTROL);
        wait(&f.state, "quick open", || quick_open::is_open(&f.state));
        wait_ready(&f.state, &mut browser);
        let query = || entry(&f.state).map(|e| e.text().to_string());
        assert_eq!(query().as_deref(), Some(":"));
        assert_eq!(
            palette::visible_rows(&f.state)[0].title,
            "Type a line number"
        );
        // The `:` stays: the digits are typed after it.
        browser.text("4");
        let main = f.path("main.tex");
        wait(&f.state, "the line row", || {
            palette::selected(&f.state) == Some(quick_open::line_key(&main, 4, None))
        });
        assert_eq!(query().as_deref(), Some(":4"));
        browser.key(gdk::Key::Return, 0);
        let line_4 = MAIN.find("Hello.").unwrap();
        wait(&f.state, "line 4", || editor.cursor_offset() == line_4);
        wait(&f.state, "the editor's focus", || view.has_focus());
        browser.key(gdk::Key::Left, broadway_input::ALT);
        wait(&f.state, "Alt+Left back", || {
            editor.cursor_offset() == start
        });
        assert_eq!(editor.document().text(), MAIN, "no key was typed");
        assert_eq!(asked.get(), 0);
        lemma_app::file_commands::set_dialog_hook(None);
    }
}

mod prefs_dialog {
    //! WP3.5: the Preferences dialog (`prefs.rs`): every control (switches, spin buttons, the
    //! auto-save combo row, the font and the language) round-trips to `config.toml` without losing
    //! comments (also through a symbolic link), takes effect at once (auto-save then saves an edit
    //! by itself), follows edits made elsewhere, and refuses what it cannot write.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_prefs`.
    //! `LEMMA_TEST_SNAPSHOTS=dir` saves `prefs-light.png` and `prefs-dark.png` there.

    use super::common;

    use adw::prelude::*;
    use lemma_app::editor::Editor;
    use lemma_app::prefs::{self, Kind};
    use lemma_app::settings::SettingsFiles;
    use lemma_app::testmode;
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::{Autosave, Config};
    use lemma_core::ProjectRoot;
    use std::cell::RefCell;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::Duration;

    pub(super) const TESTS: &[common::Test] = &[
        ("prefs_dialog_shows_every_setting", layout),
        ("prefs_every_control_round_trips_with_comments", round_trip),
        ("prefs_changes_take_effect_live", live),
        ("prefs_follow_edits_made_elsewhere", follow),
        ("prefs_numbers_are_written_once_settled", debounce),
        ("prefs_refuse_what_they_cannot_write", refusals),
        ("prefs_open_config_file", open_file),
        ("prefs_show_paths_as_text", paths_as_text),
        ("prefs_demo_resolves", demo),
    ];

    const TIMEOUT: Duration = Duration::from_secs(20);

    const DOC: &str = "\\documentclass{article}\n\\begin{document}\nHello.\n\\end{document}\n";

    /// A configuration with comments everywhere: on lines of their own, and at the end of lines
    /// the dialog changes.
    const COMMENTED: &str = "\
# My Lemma settings (kept in dotfiles).

[editor]
# The font I like.
font = \"Monospace 11\"   # do not change lightly
wrap = true # soft wrap
vim = false

# Typing helpers.
[typing]
autopair = true  # pairs
autosnippets = true

[history]
max_days = 30 # a month

[keys]
\"win.build\" = \"F5\" # the default
";

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    struct Fixture {
        state: Rc<WindowState>,
        dir: PathBuf,
        /// The file the dialog writes (a symbolic link's target when `link` is set).
        target: PathBuf,
        /// The `config.toml` the app reads.
        config: PathBuf,
    }

    /// A window whose settings come from `dir/config/config.toml` (with `text`), a symbolic link to
    /// `dir/dotfiles/lemma.toml` when `link`.
    fn fixture(name: &str, text: &str, link: bool) -> Fixture {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_cursor_blink(false);
            settings.set_gtk_enable_animations(false);
        }
        let dir = common::temp_dir(name);
        std::fs::write(dir.join("main.tex"), DOC).unwrap();
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let config = config_dir.join("config.toml");
        let target = if link {
            common::require_symlinks();
            let dotfiles = dir.join("dotfiles");
            std::fs::create_dir_all(&dotfiles).unwrap();
            let target = dotfiles.join("lemma.toml");
            std::fs::write(&target, text).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &config).unwrap();
            target
        } else {
            std::fs::write(&config, text).unwrap();
            config.clone()
        };
        let mut parsed = lemma_config::parse(text).unwrap_or_default();
        // The window starts without Vim and spell checking (then takes the file's values, as the
        // app does: `editor.vim` only decides new windows).
        parsed.editor.vim = false;
        parsed.spell.enabled = false;
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let state = WindowState::new(&common::application(), Rc::new(parsed), None, ws, true);
        state.set_session_autosave(Some(false));
        state.set_settings_files(Some(SettingsFiles::next_to(config.clone())));
        // What the file says is the window's configuration (as the app starts).
        if let Ok(c) = lemma_config::parse(text) {
            state.set_config(Rc::new(c));
        }
        state.window.set_default_size(1000, 760);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        Fixture {
            state,
            dir,
            target,
            config,
        }
    }

    impl Fixture {
        fn open(&self, file: &str) -> Rc<Editor> {
            let editor = block_on(self.state.open_file(&self.dir.join(file))).expect("open");
            let view = editor.view().clone();
            common::pump_until(TIMEOUT, || view.is_mapped() && view.height() > 0);
            editor
        }

        fn show(&self) -> adw::PreferencesDialog {
            prefs::show(&self.state);
            let dialog = prefs::dialog(&self.state).expect("the dialog");
            common::pump_until(TIMEOUT, || dialog.is_mapped());
            dialog
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.target).unwrap()
        }

        fn file_config(&self) -> Config {
            lemma_config::parse(&self.text()).expect("a valid configuration")
        }

        fn close(&self) {
            if let Some(d) = prefs::dialog(&self.state) {
                d.force_close();
            }
            common::pump_until(TIMEOUT, || prefs::dialog(&self.state).is_none());
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(d) = self.state.window.visible_dialog() {
                d.force_close();
            }
            self.state.window.destroy();
            common::pump_for(Duration::from_millis(20));
        }
    }

    /// Every widget inside `widget`, depth first.
    fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut out = Vec::new();
        let mut stack = vec![widget.clone()];
        while let Some(w) = stack.pop() {
            let mut child = w.last_child();
            while let Some(c) = child {
                child = c.prev_sibling();
                stack.push(c);
            }
            out.push(w);
        }
        out
    }

    /// The comments of `text`: whole-line comments and the comments at the end of lines.
    fn comments(text: &str) -> Vec<String> {
        text.lines()
            .filter_map(|l| l.find('#').map(|i| l[i..].to_owned()))
            .collect()
    }

    fn layout() {
        let f = fixture("layout", COMMENTED, false);
        let dialog = f.show();
        // (The dialog's own search results page has no title.)
        let pages: Vec<adw::PreferencesPage> = descendants(dialog.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<adw::PreferencesPage>().ok())
            .filter(|p| !p.title().is_empty())
            .collect();
        let titles: Vec<String> = pages.iter().map(|p| p.title().to_string()).collect();
        let wanted: Vec<&str> = prefs::PAGES.iter().map(|p| p.title).collect();
        assert_eq!(titles, wanted);
        for (page, spec) in pages.iter().zip(prefs::PAGES) {
            assert_eq!(page.icon_name().as_deref(), Some(spec.icon));
            let rows: Vec<String> = descendants(page.upcast_ref())
                .iter()
                .filter_map(|w| w.downcast_ref::<adw::PreferencesRow>())
                .map(|r| r.title().to_string())
                .collect();
            for group in spec.groups {
                for setting in group.settings {
                    assert!(
                        rows.iter().any(|r| r == setting.title),
                        "{} on {}: {rows:?}",
                        setting.title,
                        spec.title
                    );
                }
            }
        }
        // The spec's list: font, Vim, wrap, build on save, dark PDF, spelling and its language,
        // typing helpers, completion, history limits, notifications, outline, math preview; and
        // the documented switches added later (auto-save, the recovery of unsaved changes,
        // replacements, chktex, the git gutter, the word count, session restore, the PDF's copy, the precompiled preamble).
        let keys: Vec<(&str, &str)> = prefs::settings().map(|s| (s.section, s.key)).collect();
        for key in [
            ("editor", "font"),
            ("editor", "vim"),
            ("editor", "wrap"),
            ("editor", "autosave"),
            ("editor", "recovery"),
            ("typing", "replacements"),
            ("lint", "chktex"),
            ("git", "gutter"),
            ("status", "word_count"),
            ("session", "restore"),
            ("build", "on_save"),
            ("build", "copy_pdf"),
            ("build", "fast_preamble"),
            ("pdf", "dark_invert"),
            ("spell", "enabled"),
            ("spell", "language"),
            ("typing", "autopair"),
            ("typing", "smart_dollar"),
            ("typing", "auto_end"),
            ("typing", "item_on_enter"),
            ("typing", "autosnippets"),
            ("completion", "auto"),
            ("history", "max_mib"),
            ("history", "max_days"),
            ("agent", "notify_on_turn_end"),
            ("outline", "follow_cursor"),
            ("preview", "math_hover"),
        ] {
            assert!(keys.contains(&key), "{key:?}");
        }
        // Auto-save is a combo row of its three values, showing the configured one.
        let autosave = descendants(pages[0].upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<adw::ComboRow>().ok())
            .find(|r| r.title() == "Save Automatically")
            .expect("the auto-save row");
        assert_eq!(autosave.model().map(|m| m.n_items()), Some(3));
        assert_eq!(autosave.selected(), 0, "off");
        assert_eq!(
            prefs::choice_value(&f.state, "editor", "autosave"),
            Some("off")
        );
        // The configuration file row, with its path and Open button, on the first page.
        let first = descendants(pages[0].upcast_ref());
        let path_row = first
            .iter()
            .filter_map(|w| w.downcast_ref::<adw::ActionRow>())
            .find(|r| r.title() == "config.toml")
            .expect("the configuration file row");
        assert_eq!(
            path_row.subtitle().as_deref(),
            Some(f.config.to_str().unwrap())
        );
        assert!(first.iter().any(|w| {
            w.downcast_ref::<gtk::Button>()
                .is_some_and(|b| b.label().as_deref() == Some("_Open") && b.is_sensitive())
        }));
        // Opening it again keeps the one dialog.
        prefs::show(&f.state);
        assert_eq!(prefs::dialog(&f.state).as_ref(), Some(&dialog));
        f.close();
    }

    fn round_trip() {
        let f = fixture("round-trip", COMMENTED, true);
        let original_comments = comments(COMMENTED);
        let _editor = f.open("main.tex");
        f.show();
        let mut checked = 0;
        for setting in prefs::settings() {
            let (section, key) = (setting.section, setting.key);
            let before = f.state.config.get();
            match setting.kind {
                Kind::Bool(get) => {
                    let wanted = !get(&before);
                    assert_eq!(prefs::bool_value(&f.state, section, key), Some(!wanted));
                    assert!(
                        prefs::set_bool(&f.state, section, key, wanted),
                        "{section}.{key}"
                    );
                    assert_eq!(get(&f.file_config()), wanted, "{section}.{key} in the file");
                    assert_eq!(get(&f.state.config), wanted, "{section}.{key} applied");
                    // And back.
                    assert!(prefs::set_bool(&f.state, section, key, !wanted));
                    assert_eq!(get(&f.file_config()), !wanted, "{section}.{key} back");
                    assert_eq!(get(&f.state.config), !wanted);
                }
                Kind::Number {
                    get,
                    min,
                    max,
                    step,
                } => {
                    let old = get(&before);
                    let wanted = if old + step <= max { old + step } else { min };
                    assert_eq!(prefs::number_value(&f.state, section, key), Some(old));
                    assert!(prefs::set_number(&f.state, section, key, wanted));
                    prefs::flush(&f.state);
                    assert_eq!(get(&f.file_config()), wanted, "{section}.{key} in the file");
                    assert_eq!(get(&f.state.config), wanted, "{section}.{key} applied");
                }
                Kind::Choice { get, options } => {
                    let old = get(&before);
                    assert_eq!(prefs::choice_value(&f.state, section, key), Some(old));
                    // Every other value, then back.
                    for &(value, _) in options.iter().filter(|(v, _)| *v != old) {
                        assert!(prefs::set_choice(&f.state, section, key, value));
                        assert_eq!(get(&f.file_config()), value, "{section}.{key} in the file");
                        assert_eq!(get(&f.state.config), value, "{section}.{key} applied");
                        assert_eq!(prefs::choice_value(&f.state, section, key), Some(value));
                    }
                    assert!(prefs::set_choice(&f.state, section, key, old));
                    assert_eq!(get(&f.file_config()), old, "{section}.{key} back");
                    assert!(!prefs::set_choice(&f.state, section, key, "no such value"));
                }
                Kind::Font => {
                    assert_eq!(
                        prefs::font_value(&f.state).as_deref(),
                        Some(lemma_config::DEFAULT_FONT)
                    );
                    assert!(prefs::set_font(&f.state, "DejaVu Sans Mono 13"));
                    assert_eq!(f.file_config().editor.font, "DejaVu Sans Mono 13");
                    assert_eq!(f.state.config.editor.font, "DejaVu Sans Mono 13");
                }
                Kind::Language => {
                    let (current, codes) = prefs::language_value(&f.state).unwrap();
                    assert_eq!(current, before.spell.language);
                    let other = codes.iter().find(|c| **c != current).cloned();
                    match other {
                        Some(other) => {
                            assert!(prefs::set_language(&f.state, &other));
                            assert_eq!(f.file_config().spell.language, other);
                            assert_eq!(f.state.config.spell.language, other);
                            assert!(prefs::set_language(&f.state, &current));
                            assert_eq!(f.file_config().spell.language, current);
                        }
                        None => println!("    (one dictionary installed: the language stays)"),
                    }
                }
            }
            // Nothing else changed: every comment is still there, in order.
            let text = f.text();
            assert_eq!(
                comments(&text),
                original_comments,
                "after {section}.{key}:\n{text}"
            );
            checked += 1;
        }
        assert_eq!(checked, prefs::settings().count());
        // Lines the dialog changed keep their comments; the link is still a link.
        let text = f.text();
        assert!(
            text.contains("font = \"DejaVu Sans Mono 13\"   # do not change lightly\n"),
            "{text}"
        );
        assert!(text.contains("max_days = 31 # a month\n"), "{text}");
        assert!(text.starts_with(
            "# My Lemma settings (kept in dotfiles).\n\n[editor]\n# The font I like.\n"
        ));
        assert!(text.contains("\"win.build\" = \"F5\" # the default\n"));
        assert!(std::fs::symlink_metadata(&f.config).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&f.config).unwrap(), text);
        // The whole file means what the window uses.
        assert_eq!(f.file_config(), *f.state.config.get());
        f.close();
    }

    /// Builds on save off (the tests save nothing, but a build would be noise); no spell checking
    /// or Vim at first.
    const LIVE: &str =
        "[build]\non_save = false\n\n[spell]\nenabled = false\n\n[editor]\nvim = false\n";

    fn live() {
        let f = fixture("live", LIVE, false);
        let editor = f.open("main.tex");
        f.show();
        // Wrapping: every editor at once.
        assert_eq!(editor.view().wrap_mode(), gtk::WrapMode::WordChar);
        assert!(prefs::set_bool(&f.state, "editor", "wrap", false));
        assert_eq!(editor.view().wrap_mode(), gtk::WrapMode::None);
        // Vim: switched in this window too.
        assert!(!f.state.vim_enabled());
        assert!(prefs::set_bool(&f.state, "editor", "vim", true));
        assert!(f.state.vim_enabled() && editor.vim().is_some());
        assert!(prefs::set_bool(&f.state, "editor", "vim", false));
        assert!(!f.state.vim_enabled() && editor.vim().is_none());
        // The PDF strip.
        assert!(!f.state.pdf_sidebar.split.shows_sidebar());
        assert!(prefs::set_bool(&f.state, "pdf", "thumbnails", true));
        assert!(f.state.pdf_sidebar.split.shows_sidebar());
        // Spell checking starts and stops (with a dictionary to check against).
        if common::english_dictionary() {
            assert!(prefs::set_bool(&f.state, "spell", "enabled", true));
            common::pump_until(TIMEOUT, || lemma_app::editor::spell::is_checking(&editor));
            assert!(prefs::set_bool(&f.state, "spell", "enabled", false));
            common::pump_until(TIMEOUT, || !lemma_app::editor::spell::is_checking(&editor));
        } else {
            println!(
                "SKIP: no en_US spelling dictionary installed; spell checking is not switched"
            );
        }
        // The rest is read where it is used: the window's configuration has it.
        assert!(prefs::set_bool(&f.state, "typing", "autopair", false));
        assert!(!f.state.config.typing.autopair);
        assert!(prefs::set_bool(&f.state, "outline", "follow_cursor", false));
        assert!(!f.state.config.outline.follow_cursor);
        assert!(prefs::set_number(&f.state, "preview", "delay_ms", 500));
        prefs::flush(&f.state);
        assert_eq!(f.state.config.preview.delay_ms, 500);
        // The font: the editor CSS follows (the configuration has it; the shell installs it).
        assert!(prefs::set_font(&f.state, "Monospace 14"));
        assert_eq!(f.state.config.editor.font, "Monospace 14");
        // Auto-save after a change: the user's next edit is saved by itself.
        lemma_app::autosave::set_idle_delay(&f.state, Duration::from_millis(50));
        assert!(prefs::set_choice(&f.state, "editor", "autosave", "idle"));
        assert_eq!(f.state.config.editor.autosave, Autosave::Idle);
        let buffer = editor.buffer();
        buffer.begin_user_action();
        buffer.insert(&mut buffer.end_iter(), "% saved by itself\n");
        buffer.end_user_action();
        assert!(lemma_app::autosave::is_scheduled(&f.state));
        let main = f.dir.join("main.tex");
        common::pump_until(TIMEOUT, || {
            std::fs::read_to_string(&main).is_ok_and(|t| t.ends_with("% saved by itself\n"))
        });
        // The new keys went into their sections.
        let text = f.text();
        assert!(text.starts_with("[build]\non_save = false\n"), "{text}");
        assert!(text.contains("[pdf]\nthumbnails = true\n"), "{text}");
        assert!(text.contains("autosave = \"idle\"\n"), "{text}");
        assert_eq!(f.file_config().editor.autosave, Autosave::Idle);
        f.close();
    }

    fn follow() {
        let f = fixture("follow", COMMENTED, false);
        f.show();
        assert_eq!(prefs::bool_value(&f.state, "editor", "wrap"), Some(true));
        assert_eq!(
            prefs::number_value(&f.state, "history", "max_days"),
            Some(30)
        );
        // Another program changes the file; the live reload applies it.
        let edited = COMMENTED
            .replace("wrap = true", "wrap = false\nautosave = \"focus\"")
            .replace("max_days = 30", "max_days = 7")
            .replace("font = \"Monospace 11\"", "font = \"Monospace 9\"");
        std::fs::write(&f.target, &edited).unwrap();
        f.state
            .set_config(Rc::new(lemma_config::parse(&edited).unwrap()));
        assert_eq!(prefs::bool_value(&f.state, "editor", "wrap"), Some(false));
        assert_eq!(
            prefs::number_value(&f.state, "history", "max_days"),
            Some(7)
        );
        assert_eq!(prefs::font_value(&f.state).as_deref(), Some("Monospace 9"));
        assert_eq!(
            prefs::choice_value(&f.state, "editor", "autosave"),
            Some("focus")
        );
        common::pump_for(prefs::NUMBER_DEBOUNCE + Duration::from_millis(100));
        prefs::flush(&f.state);
        assert_eq!(f.text(), edited, "following the file writes nothing back");
        // Closing disconnects: a later change does not reach the closed dialog.
        f.close();
        f.state
            .set_config(Rc::new(lemma_config::parse(COMMENTED).unwrap()));
        assert_eq!(f.text(), edited);
    }

    fn debounce() {
        let f = fixture("debounce", COMMENTED, false);
        f.show();
        for days in [31, 32, 33, 40] {
            assert!(prefs::set_number(&f.state, "history", "max_days", days));
            common::pump_for(Duration::from_millis(30));
        }
        assert_eq!(f.text(), COMMENTED, "nothing written while changing");
        assert_eq!(f.state.config.history.max_days, 30);
        common::pump_until(TIMEOUT, || f.file_config().history.max_days == 40);
        assert_eq!(f.state.config.history.max_days, 40);
        // Closing writes what waits.
        assert!(prefs::set_number(&f.state, "history", "max_mib", 300));
        f.close();
        assert_eq!(f.file_config().history.max_mib, 300);
        assert!(f.text().contains("max_days = 40 # a month\n"));
    }

    fn toasts(dialog: &adw::PreferencesDialog) -> Vec<String> {
        descendants(dialog.upcast_ref())
            .iter()
            .filter_map(|w| w.downcast_ref::<gtk::Label>())
            .filter(|l| l.ancestor(adw::ToastOverlay::static_type()).is_some())
            .map(|l| l.label().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    fn refusals() {
        // An inline table the line editor cannot follow: refused, the switch goes back.
        let inline = "# mine\neditor = { wrap = false }\n";
        let f = fixture("refuse-inline", inline, false);
        let dialog = f.show();
        assert_eq!(prefs::bool_value(&f.state, "editor", "wrap"), Some(false));
        assert!(prefs::set_bool(&f.state, "editor", "wrap", true));
        assert_eq!(f.text(), inline, "nothing written");
        assert_eq!(
            prefs::bool_value(&f.state, "editor", "wrap"),
            Some(false),
            "reverted"
        );
        assert!(!f.state.config.editor.wrap);
        common::pump_until(TIMEOUT, || !toasts(&dialog).is_empty());
        let shown = toasts(&dialog).join(" ");
        assert!(
            shown.contains("Could not change “Wrap Long Lines”"),
            "{shown}"
        );
        f.close();
        drop(f);

        // LEMMA_CONFIG=/dev/null: nothing can be written; the dialog says so. (Windows has no such
        // file.)
        if !cfg!(windows) {
            let f = fixture("refuse-null", "", false);
            f.state
                .set_settings_files(Some(SettingsFiles::next_to("/dev/null".into())));
            assert!(!prefs::is_writable(&f.state));
            let dialog = f.show();
            let widgets = descendants(dialog.upcast_ref());
            let groups: Vec<&adw::PreferencesGroup> = widgets
                .iter()
                .filter_map(|w| w.downcast_ref::<adw::PreferencesGroup>())
                .collect();
            let titles: Vec<&str> = prefs::PAGES
                .iter()
                .flat_map(|p| p.groups.iter().map(|g| g.title))
                .collect();
            let controls: Vec<&&adw::PreferencesGroup> = groups
                .iter()
                .filter(|g| titles.contains(&g.title().as_str()))
                .collect();
            assert!(controls.len() >= titles.len() - 1, "{}", controls.len());
            assert!(
                controls.iter().all(|g| !g.is_sensitive()),
                "the controls are insensitive"
            );
            assert!(groups.iter().any(|g| {
                g.description()
                    .is_some_and(|d| d.contains("cannot be changed here"))
            }));
            // A change anyway is refused and reverted.
            let before = f.state.config.get();
            assert!(prefs::set_bool(&f.state, "editor", "wrap", false));
            assert_eq!(prefs::bool_value(&f.state, "editor", "wrap"), Some(true));
            assert_eq!(*f.state.config.get(), *before);
            common::pump_until(TIMEOUT, || !toasts(&dialog).is_empty());
            let shown = toasts(&dialog).join(" ");
            assert!(shown.contains("not a file"), "{shown}");
            f.close();
            drop(f);
        }

        // A configuration the user made read-only (or one in a read-only store, linked to) is not
        // replaced: the controls are insensitive, and a change anyway is refused.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let f = fixture("refuse-read-only", COMMENTED, true);
            let mode = |m| std::fs::Permissions::from_mode(m);
            std::fs::set_permissions(&f.target, mode(0o444)).unwrap();
            assert!(!prefs::is_writable(&f.state));
            let refused = f
                .state
                .edit_config_file(|text| Ok(format!("{text}# more\n")));
            std::fs::set_permissions(&f.target, mode(0o644)).unwrap();
            let error = refused.expect_err("a read-only file is refused");
            assert!(error.contains("read-only"), "{error}");
            assert_eq!(f.text(), COMMENTED, "nothing written");
            assert!(
                std::fs::symlink_metadata(&f.config)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );

            // Read-only for the user although some write bit is set (root's 0644 file in the user's
            // folder is the usual case; here the owner's bits deny what the group's allow): the
            // rename would have replaced it with the user's own file.
            std::fs::set_permissions(&f.target, mode(0o464)).unwrap();
            assert!(!prefs::is_writable(&f.state));
            let refused = f
                .state
                .edit_config_file(|text| Ok(format!("{text}# more\n")));
            std::fs::set_permissions(&f.target, mode(0o644)).unwrap();
            let error = refused.expect_err("a file the user cannot write is refused");
            assert!(error.contains("read-only"), "{error}");
            assert_eq!(f.text(), COMMENTED, "nothing written");
            // A file the user can write, in a folder the user cannot: the rename would fail.
            let folder = f.target.parent().unwrap().to_path_buf();
            std::fs::set_permissions(&folder, mode(0o555)).unwrap();
            let writable = prefs::is_writable(&f.state);
            let refused = f
                .state
                .edit_config_file(|text| Ok(format!("{text}# more\n")));
            std::fs::set_permissions(&folder, mode(0o755)).unwrap();
            assert!(
                !writable,
                "a file in a read-only folder is shown as writable"
            );
            let error = refused.expect_err("a file in a read-only folder is refused");
            assert!(error.contains("cannot be written"), "{error}");
            assert_eq!(f.text(), COMMENTED, "nothing written");
            assert!(prefs::is_writable(&f.state));
        }
    }

    fn open_file() {
        let f = fixture("open-file", COMMENTED, false);
        let opened: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
        let log = opened.clone();
        prefs::set_open_hook(Some(Box::new(move |p: &Path| {
            log.borrow_mut().push(p.into())
        })));
        prefs::open_file(&f.state);
        assert_eq!(*opened.borrow(), std::slice::from_ref(&f.config));
        assert_eq!(f.text(), COMMENTED, "an existing file is left alone");
        // A missing file is created first (with a comment that says what it is).
        let fresh = f.dir.join("fresh/config.toml");
        f.state
            .set_settings_files(Some(SettingsFiles::next_to(fresh.clone())));
        prefs::open_file(&f.state);
        assert_eq!(opened.borrow().last(), Some(&fresh));
        let text = std::fs::read_to_string(&fresh).unwrap();
        assert!(text.starts_with("# "), "{text}");
        assert_eq!(lemma_config::parse(&text).unwrap(), Config::default());
        prefs::set_open_hook(None);
    }

    /// The configuration file's path is shown as it is: an `&` or `<` in a folder name is no markup
    /// (the row's subtitle is markup, with the path escaped in it; else GTK warns and shows nothing).
    fn paths_as_text() {
        common::require_any_file_name();
        let f = fixture("smith & jones <draft>", COMMENTED, false);
        let before = common::logged_problems();
        let dialog = f.show();
        let shown = descendants(dialog.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<adw::ActionRow>().ok())
            .any(|row| {
                row.subtitle()
                    .is_some_and(|s| s.contains("smith &amp; jones &lt;draft&gt;"))
            });
        assert!(shown, "the path is shown");
        common::assert_no_new_problems(before);
        f.close();
    }

    /// Saves a snapshot of the window when `LEMMA_TEST_SNAPSHOTS` names a directory.
    fn snapshot(f: &Fixture, name: &str) {
        if let Some(dir) = std::env::var_os("LEMMA_TEST_SNAPSHOTS") {
            let path = PathBuf::from(dir).join(name);
            block_on(testmode::snapshot_next_frame(&f.state.window, &path)).unwrap();
        }
    }

    fn demo() {
        let f = fixture("demo", COMMENTED, false);
        let _editor = f.open("main.tex");
        block_on(prefs::run_demo(f.state.clone())).unwrap();
        assert!(prefs::dialog(&f.state).is_some_and(|d| d.is_mapped()));
        snapshot(&f, "prefs-light.png");
        let style = adw::StyleManager::default();
        style.set_color_scheme(adw::ColorScheme::ForceDark);
        assert!(block_on(testmode::wait_for_frames(&f.state.window, 1)));
        snapshot(&f, "prefs-dark.png");
        style.set_color_scheme(adw::ColorScheme::Default);
        // The other pages, and the end of the first one (the configuration file).
        let dialog = prefs::dialog(&f.state).unwrap();
        let pages: Vec<adw::PreferencesPage> = descendants(dialog.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<adw::PreferencesPage>().ok())
            .filter(|p| !p.title().is_empty())
            .collect();
        if std::env::var_os("LEMMA_TEST_SNAPSHOTS").is_some() {
            if let Some(scrolled) = descendants(pages[0].upcast_ref())
                .into_iter()
                .find_map(|w| w.downcast::<gtk::ScrolledWindow>().ok())
            {
                let adj = scrolled.vadjustment();
                adj.set_value(adj.upper());
            }
            assert!(block_on(testmode::wait_for_frames(&f.state.window, 1)));
            snapshot(&f, "prefs-editor-end.png");
            for (page, name) in pages[1..]
                .iter()
                .zip(["prefs-preview.png", "prefs-agent.png"])
            {
                dialog.set_visible_page(page);
                assert!(block_on(testmode::wait_for_frames(&f.state.window, 1)));
                snapshot(&f, name);
            }
        }
        assert_eq!(f.text(), COMMENTED, "opening writes nothing");
        f.close();
    }
}
