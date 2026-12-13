//! The M3 shell hooks (WP3.0): the hover and goto registries, the back-jump list, the new
//! actions and their accelerators (also on real key events), the Search page, the PDF strip,
//! the status-bar slot, the session hooks and editing `config.toml` for Preferences.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_shell_m3`.
//! `LEMMA_TEST_SNAPSHOTS=dir` saves `m3-hover-light.png` and `m3-hover-dark.png` (a hover
//! popover from a test provider) there.

mod broadway_input;
mod common;

use adw::prelude::*;
use gtk::gdk;
use lemma_app::app::{self, ShortcutGroup};
use lemma_app::editor::goto::{self, GotoTarget};
use lemma_app::editor::hover::{self, HoverContent};
use lemma_app::editor::keys::{self, KeyEvent};
use lemma_app::editor::{Editor, TextPoint, Trigger, VimMode};
use lemma_app::settings::SettingsFiles;
use lemma_app::testmode;
use lemma_app::window::{PAGE_OUTLINE, PAGE_SEARCH, WindowState};
use lemma_app::workspace::{Workspace, normalize};
use lemma_config::{Config, ConfigValue};
use lemma_core::ProjectRoot;
use lemma_syntax::{Context, TokenKind};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Duration;

fn main() -> ExitCode {
    if broadway_input::is_child() {
        return common::run(&[("m3_real_keys_child", real_keys::child)]);
    }
    let mut tests: Vec<common::Test> = vec![
        ("m3_actions_have_their_default_accelerators", actions),
        ("m3_accelerators_follow_keys_overrides", accel_overrides),
        (
            "no_accelerator_is_shared_or_taken_from_typing",
            accel_collisions,
        ),
        ("main_menu_lists_the_m3_entries", menu_entries),
        ("sidebar_search_page_and_status_slot", sidebar_and_status),
        ("pdf_strip_slot_toggle_and_config", pdf_strip),
        (
            "pdf_search_enabled_only_with_the_pdf_focused",
            pdf_search_focus,
        ),
        ("text_point_names_under_the_point", text_point),
        ("hover_providers_by_priority", hover_priority),
        ("hover_markup_popover_keeps_the_focus", hover_markup),
        ("hover_pointer_dwell_range_and_leaving", hover_pointer),
        ("hover_hides_on_typing_and_scrolling", hover_hiding),
        ("hover_pending_latest_wins_and_spinner", hover_pending),
        ("hover_keyboard_alt_k_and_vim_k", hover_keyboard),
        ("hover_invalid_markup_is_plain_text", hover_invalid_markup),
        ("hover_and_goto_detach_with_the_tab", registries_detach),
        ("goto_resolvers_by_priority", goto_priority),
        ("goto_definition_back_and_forward", goto_jumps),
        ("goto_back_follows_edits_and_is_capped", goto_marks_and_cap),
        ("goto_vim_gd_and_ctrl_o", goto_vim),
        ("goto_ctrl_click_and_link_underline", goto_pointer),
        ("goto_line_pdf_and_external_targets", goto_targets),
        ("goto_back_handlers_run_first", goto_back_handlers),
        ("session_saves_are_debounced", session_hooks),
        ("edit_config_file_keeps_comments_and_applies", edit_config),
        ("m3_stub_actions_are_wired", stubs_wired),
        ("m3_keys_on_real_key_events", real_keys::parent),
    ];
    tests.extend_from_slice(shell_m2::TESTS);
    tests.extend_from_slice(app_cli::TESTS);
    common::run(&tests)
}

const TIMEOUT: Duration = Duration::from_secs(20);

fn block_on<F: Future>(f: F) -> F::Output {
    glib::MainContext::default().block_on(f)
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
    config.preview.delay_ms = 60;
    // The registry tests use their own providers (WP3.3's real math preview is off).
    config.preview.math_hover = false;
    configure(&mut config);
    let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
    let state = WindowState::new(&common::application(), Rc::new(config), None, ws, true);
    state.window.set_default_size(1000, 700);
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    Fixture { state, dir }
}

impl Fixture {
    fn open(&self, file: &str) -> Rc<Editor> {
        let editor = block_on(self.state.open_file(&self.dir.join(file))).expect("open");
        // The registries are tested with their own providers and resolvers (WP3.2's are tested
        // in gtk_goto.rs).
        lemma_app::labels::remove_tools(&editor);
        // Laid out and drawn: positions on screen exist.
        let view = editor.view().clone();
        common::pump_until(TIMEOUT, || view.is_mapped() && view.height() > 0);
        assert!(block_on(testmode::wait_for_frames(&self.state.window, 1)));
        editor
    }

    fn path(&self, file: &str) -> PathBuf {
        normalize(&self.dir.join(file))
    }

    fn activate(&self, action: &str) {
        WidgetExt::activate_action(&self.state.window, action, None).unwrap();
    }

    fn active_path(&self) -> Option<PathBuf> {
        self.state
            .active_editor()
            .map(|e| e.document().path().to_path_buf())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.window.destroy();
        common::pump_for(Duration::from_millis(20));
    }
}

/// The byte offset of the first `needle` in `editor`'s text, plus `delta`.
fn offset_of(editor: &Editor, needle: &str, delta: usize) -> usize {
    editor
        .document()
        .text()
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} is in the text"))
        + delta
}

/// The middle of the character at `offset`, in the view's widget coordinates.
fn point_of(editor: &Editor, offset: usize) -> (f64, f64) {
    let view = editor.view();
    let iter = editor.iter_near(offset).unwrap();
    let rect = view.iter_location(&iter);
    let (x, y) = view.buffer_to_window_coords(
        gtk::TextWindowType::Widget,
        rect.x() + rect.width() / 2,
        rect.y() + rect.height() / 2,
    );
    let point = (f64::from(x), f64::from(y));
    assert_eq!(
        editor.offset_at_point(point.0, point.1),
        Some(offset),
        "the point {point:?} is over byte {offset}"
    );
    point
}

/// Every pixel column of the character at `offset` maps back to it, both halves (the edge
/// columns are shared with the neighbours: positions are fractional).
fn assert_character_columns(editor: &Editor, offset: usize) {
    let view = editor.view();
    let rect = view.iter_location(&editor.iter_near(offset).unwrap());
    for bx in rect.x() + 1..rect.x() + rect.width() - 1 {
        let (x, y) = view.buffer_to_window_coords(
            gtk::TextWindowType::Widget,
            bx,
            rect.y() + rect.height() / 2,
        );
        assert_eq!(
            editor.offset_at_point(f64::from(x), f64::from(y)),
            Some(offset),
            "column {bx} of the character at byte {offset}"
        );
    }
}

fn set_cursor(editor: &Editor, offset: usize) {
    assert!(editor.place_cursor_at(offset));
}

fn label_text(widget: &gtk::Widget) -> String {
    widget
        .downcast_ref::<gtk::Label>()
        .map(|l| l.text().to_string())
        .unwrap_or_default()
}

const DOC: &str = "\\documentclass{article}\n\
\\newcommand{\\cF}{\\mathcal{F}}\n\
\\begin{document}\n\
See \\cref{eq:a, eq:b} and \\cite{knuth}.\n\
$\\cF \\to \\Hom$ text \\\\word\n\
\\input{chapters/a}\n\
\\end{document}\n";

const CHAPTER: &str = "\\section{A}\n\\label{sec:a}\nText of chapter A.\n";

// ----- actions, accelerators, menus, slots -----

/// The entries of `app::DEFAULT_ACCELS` from M3 on (the find bar's came later).
fn m3_accels() -> Vec<(&'static str, &'static [&'static str])> {
    let first = app::DEFAULT_ACCELS
        .iter()
        .position(|(a, _)| *a == "win.command-palette")
        .unwrap();
    app::DEFAULT_ACCELS[first..].to_vec()
}

fn same_accels(got: &[glib::GString], want: &[&str]) -> bool {
    let parse = |a: &str| gtk::accelerator_parse(a).expect("an accelerator");
    got.len() == want.len() && got.iter().zip(want).all(|(g, w)| parse(g) == parse(w))
}

fn actions() {
    let f = fixture("actions", &[]);
    app::set_accels(&f.state.app, &f.state.config.keys);
    let expected = [
        ("win.command-palette", "<Control><Shift>p"),
        ("win.quick-open", "<Control>p"),
        ("win.project-search", "<Control><Shift>f"),
        ("win.shortcuts", "<Control>question"),
        ("win.preferences", "<Control>comma"),
        ("win.pdf-search", "<Control>f"),
        ("win.goto-definition", "F12"),
        ("win.find-references", "<Shift>F12"),
        ("win.rename-label", "F2"),
        ("win.jump-pair", "<Control>percent"),
        ("win.goto-back", "<Alt>Left"),
        ("win.goto-forward", "<Alt>Right"),
        ("win.show-hover", "<Alt>k"),
        // The find bar.
        ("win.find", "<Control>f"),
        ("win.find-replace", "<Control>h"),
        ("win.find-next", "F3"),
        ("win.find-prev", "<Shift>F3"),
        // Go to Line, New File and Save As.
        ("win.goto-line", "<Control>g"),
        ("win.new-file", "<Control>n"),
        ("win.save-as", "<Control><Shift>s"),
        // Tab navigation & reopen closed tab.
        ("win.next-tab", "<Control>Page_Down"),
        ("win.prev-tab", "<Control>Page_Up"),
        ("win.reopen-closed-tab", "<Control><Shift>t"),
    ];
    assert_eq!(m3_accels().len(), expected.len());
    for (action, accel) in expected {
        let got = f.state.app.accels_for_action(action);
        assert!(same_accels(&got, &[accel]), "{action}: {got:?}");
        assert!(app::action_info(action).is_some(), "{action} is described");
    }
    for name in [
        "command-palette",
        "quick-open",
        "project-search",
        "shortcuts",
        "preferences",
        "pdf-search",
        "pdf-detach",
        "goto-definition",
        "goto-back",
        "goto-forward",
        "show-hover",
        "find-references",
        "rename-label",
        "jump-pair",
        "history",
        "word-count",
        "toggle-pdf-sidebar",
        "find",
        "find-replace",
        "find-next",
        "find-prev",
        "goto-line",
        "new-file",
        "save-as",
    ] {
        assert!(f.state.window.lookup_action(name).is_some(), "win.{name}");
        assert!(app::action_info(&format!("win.{name}")).is_some(), "{name}");
    }
    assert_eq!(
        app::action_info("win.goto-line").unwrap().group,
        ShortcutGroup::Navigation
    );
    assert!(
        app::action_info("win.goto-line")
            .unwrap()
            .unavailable
            .is_some_and(|why| why.contains(":12")),
        "Vim's way is named"
    );
    for name in ["win.new-file", "win.save-as"] {
        assert_eq!(
            app::action_info(name).unwrap().group,
            app::action_info("win.save").unwrap().group,
            "{name} is in Save's group"
        );
    }
    // Groups for the shortcuts window.
    assert_eq!(
        app::action_info("win.goto-definition").unwrap().group,
        ShortcutGroup::Navigation
    );
    assert_eq!(
        app::action_info("win.pdf-search").unwrap().group,
        ShortcutGroup::BuildPdf
    );
    assert_eq!(
        app::action_info("win.find").unwrap().group,
        ShortcutGroup::Navigation
    );
    // The Vim bindings of M3.
    let vim = f.state.config.vim.normal_bindings();
    assert_eq!(vim["gd"], "win.goto-definition");
    assert_eq!(vim["K"], "win.show-hover");
}

/// WP3.10: no key runs two actions (except the keys of `app::SHARED_ACCELS`, whose actions are
/// never enabled together); every accelerator has Ctrl or Alt or is a function key (a plain or
/// Shift+ key would be taken from typing and from Vim); Ctrl+W, Ctrl+O and Ctrl+N stay Close Tab,
/// Open and New File (§11: in the editor with Vim on they go to Vim); the keys the panes handle
/// themselves (the Search page, the PDF view and its search bar, the pickers, context menus) are
/// no accelerator, which would run first, except the find bar's Ctrl+H and Go to Line's Ctrl+G,
/// which are enabled only while an editor or the find bar has the focus, and New File's Ctrl+N,
/// which does not reach the pickers (dialogs: on real keys in `gtk_palette`); and the
/// `[vim.normal]` defaults neither shadow each other nor take the key-layer handlers' `%` and
/// Ctrl+O.
fn accel_collisions() {
    let f = fixture("accel-collisions", &[("main.tex", DOC)]);
    let _editor = f.open("main.tex");
    app::set_accels(&f.state.app, &f.state.config.keys);
    let mut owners: std::collections::HashMap<(gdk::Key, gdk::ModifierType), String> =
        std::collections::HashMap::new();
    let actions = f.state.app.list_action_descriptions();
    // Every window action with a default key (39 when this was written).
    assert!(actions.len() > 30, "{actions:?}");
    let shared = |key: (gdk::Key, gdk::ModifierType), a: &str, b: &str| {
        app::SHARED_ACCELS.iter().any(|(accel, actions)| {
            gtk::accelerator_parse(*accel).is_some_and(|(k, m)| (k.to_lower(), m) == key)
                && actions.contains(&a)
                && actions.contains(&b)
        })
    };
    for action in &actions {
        for accel in f.state.app.accels_for_action(action) {
            let (key, mods) = gtk::accelerator_parse(&accel)
                .unwrap_or_else(|| panic!("{action}: {accel} does not parse"));
            let id = (key.to_lower(), mods);
            if let Some(other) = owners.insert(id, action.to_string())
                && !shared(id, &other, action)
            {
                panic!("{accel} runs both {other} and {action}");
            }
            let function_key = key
                .name()
                .is_some_and(|n| n.strip_prefix('F').is_some_and(|d| d.parse::<u8>().is_ok()));
            let modified =
                mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
            assert!(
                modified || function_key,
                "{action}: {accel} would be taken from typing"
            );
        }
    }
    let owner = |accel: &str| {
        let (key, mods) = gtk::accelerator_parse(accel).unwrap();
        owners.get(&(key.to_lower(), mods)).cloned()
    };
    assert_eq!(owner("<Control>w").as_deref(), Some("win.close-tab"));
    assert_eq!(owner("<Control>o").as_deref(), Some("app.open"));
    // Disabled while the Search page has the focus, which keeps its own Ctrl+H (on real keys in
    // `real_keys`).
    assert_eq!(owner("<Control>h").as_deref(), Some("win.find-replace"));
    // Disabled while the PDF has the focus, so its search entry keeps Ctrl+G (the next match; on
    // real keys in `real_keys`).
    assert_eq!(owner("<Control>g").as_deref(), Some("win.goto-line"));
    // The pickers' Ctrl+N (Down) is theirs: the window's accelerators do not reach a dialog.
    assert_eq!(owner("<Control>n").as_deref(), Some("win.new-file"));
    for local in [
        // The Search page and the find bar.
        "<Alt>c",
        "<Alt>w",
        "<Alt>r",
        "<Control><Alt>Return",
        "<Control>Return",
        // The PDF view, its search bar and the detached PDF window's Ctrl+F (a window of its own).
        "<Control><Shift>g",
        "<Control>plus",
        "<Control>equal",
        "<Control>minus",
        "<Control>0",
        "<Control>1",
        "BackSpace",
        "slash",
        "Escape",
        // The pickers (palette, quick open) and context menus; completion.
        "<Control>j",
        "<Shift>F10",
        "Menu",
        "<Control>space",
    ] {
        assert_eq!(owner(local), None, "{local} is a pane's own key");
    }
    let bindings: Vec<&str> = lemma_config::DEFAULT_VIM_NORMAL
        .iter()
        .map(|(keys, _)| *keys)
        .collect();
    for a in &bindings {
        for b in &bindings {
            assert!(a == b || !b.starts_with(a), "{a} shadows {b}");
        }
        assert!(
            !a.starts_with('%') && !a.to_lowercase().starts_with("<c-o>"),
            "{a} takes a key-layer key"
        );
    }
    for (_, action) in lemma_config::DEFAULT_VIM_NORMAL {
        let name = action.strip_prefix("win.").unwrap();
        assert!(f.state.window.lookup_action(name).is_some(), "{action}");
    }
}

fn accel_overrides() {
    let f = fixture("accel-overrides", &[]);
    let app = &f.state.app;
    let mut keys = lemma_config::KeysCfg::default();
    keys.bindings
        .insert("win.quick-open".into(), "<Control><Alt>p".into());
    keys.bindings.insert("win.goto-back".into(), String::new());
    app::set_accels(app, &keys);
    assert!(same_accels(
        &app.accels_for_action("win.quick-open"),
        &["<Control><Alt>p"]
    ));
    assert!(app.accels_for_action("win.goto-back").is_empty());
    // A reload without the overrides brings the defaults back.
    app::reapply_accels(app, &keys, &lemma_config::KeysCfg::default());
    assert!(same_accels(
        &app.accels_for_action("win.quick-open"),
        &["<Control>p"]
    ));
    assert!(same_accels(
        &app.accels_for_action("win.goto-back"),
        &["<Alt>Left"]
    ));
    assert_eq!(
        app::default_accels("win.show-hover"),
        Some(vec!["<Alt>k".to_owned()])
    );
}

/// Every (label, action) of `menu` and its sections.
fn menu_items(menu: &gio::MenuModel) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for i in 0..menu.n_items() {
        let label = menu
            .item_attribute_value(i, "label", Some(glib::VariantTy::STRING))
            .and_then(|v| v.get::<String>());
        let action = menu
            .item_attribute_value(i, "action", Some(glib::VariantTy::STRING))
            .and_then(|v| v.get::<String>());
        if let (Some(label), Some(action)) = (label, action) {
            out.push((label, action));
        }
        if let Some(section) = menu.item_link(i, "section") {
            out.extend(menu_items(&section));
        }
    }
    out
}

fn menu_entries() {
    let f = fixture("menu", &[]);
    let items = menu_items(f.state.header.menu.upcast_ref());
    let actions: Vec<&str> = items.iter().map(|(_, a)| a.as_str()).collect();
    for action in [
        "win.command-palette",
        "win.quick-open",
        "win.project-search",
        "win.pdf-detach",
        "win.preferences",
        "win.shortcuts",
        "app.quit",
    ] {
        assert!(actions.contains(&action), "{action} in {actions:?}");
    }
    // Command Palette, Go to File, Find in Project, and WP3.2's Unused Labels and Entries.
    assert_eq!(f.state.header.menu_go.n_items(), 4);
    // Preferences and Keyboard Shortcuts come right before Quit, as GNOME apps have them.
    let at = |a: &str| actions.iter().position(|x| *x == a).unwrap();
    assert!(at("win.preferences") < at("win.shortcuts"));
    assert_eq!(at("win.shortcuts") + 1, at("app.quit"));
}

fn sidebar_and_status() {
    let f = fixture("sidebar", &[]);
    let sidebar = &f.state.sidebar;
    let search = sidebar
        .stack
        .child_by_name(PAGE_SEARCH)
        .expect("a Search page");
    assert_eq!(&search, sidebar.search.upcast_ref::<gtk::Widget>());
    for (page, icon) in [
        (&sidebar.outline, "view-list-bullet-symbolic"),
        (&sidebar.changes, "document-edit-symbolic"),
        (&sidebar.problems, "dialog-warning-symbolic"),
        (&sidebar.search, "edit-find-symbolic"),
    ] {
        let page = sidebar.stack.page(page);
        assert_eq!(page.icon_name().as_deref(), Some(icon));
        assert!(page.title().is_some());
    }
    // Ctrl+Shift+F shows it (the stub shows the placeholder page).
    sidebar.show_page(PAGE_OUTLINE);
    f.activate("win.project-search");
    assert_eq!(
        sidebar.stack.visible_child_name().as_deref(),
        Some(PAGE_SEARCH)
    );
    assert!(sidebar.split.shows_sidebar());
    // The word-count slot sits in the status bar, hidden until WP3.7 shows it.
    let slot = &f.state.status.word_count;
    assert_eq!(
        slot.parent().as_ref(),
        Some(f.state.status.bar.upcast_ref::<gtk::Widget>())
    );
    assert!(!slot.is_visible());
    assert_eq!(
        slot.next_sibling().as_ref(),
        Some(f.state.status.position.upcast_ref::<gtk::Widget>())
    );
}

fn pdf_strip() {
    let f = fixture("pdf-strip", &[]);
    let strip = &f.state.pdf_sidebar;
    assert!(!strip.split.shows_sidebar(), "[pdf] thumbnails is off");
    assert!(
        strip.split.is_ancestor(&f.state.pdf_pane),
        "the strip is inside the PDF pane"
    );
    let content = strip.split.content().expect("the PDF view's scroller");
    let view = f.state.pdf.get().unwrap().view().clone();
    assert!(view.is_ancestor(&content));
    assert!(strip.slot.is_ancestor(&strip.split));
    // The toggle is the first button of the PDF toolbar.
    let toolbar = strip.toggle.parent().expect("in the toolbar");
    assert!(toolbar.has_css_class("lemma-pdf-toolbar"));
    assert_eq!(
        toolbar.first_child().as_ref(),
        Some(strip.toggle.upcast_ref::<gtk::Widget>())
    );
    f.activate("win.toggle-pdf-sidebar");
    assert!(strip.split.shows_sidebar());
    f.activate("win.toggle-pdf-sidebar");
    assert!(!strip.split.shows_sidebar());
    // `[pdf] thumbnails` decides at start and when it changes.
    let mut config = (*f.state.config.get()).clone();
    config.pdf.thumbnails = true;
    f.state.set_config(Rc::new(config.clone()));
    assert!(strip.split.shows_sidebar());
    strip.split.set_show_sidebar(false);
    config.editor.wrap = !config.editor.wrap;
    f.state.set_config(Rc::new(config));
    assert!(
        !strip.split.shows_sidebar(),
        "another change leaves the user's choice alone"
    );
    let g = fixture_with("pdf-strip-on", &[], |c| c.pdf.thumbnails = true);
    assert!(g.state.pdf_sidebar.split.shows_sidebar());
}

fn pdf_search_focus() {
    let f = fixture("pdf-search-focus", &[("main.tex", DOC)]);
    let pdf_file = f.dir.join("main.pdf");
    std::fs::copy(common::fixtures().join("proj/main.pdf"), &pdf_file).unwrap();
    let editor = f.open("main.tex");
    let enabled = || {
        f.state
            .window
            .lookup_action("pdf-search")
            .unwrap()
            .is_enabled()
    };
    editor.view().grab_focus();
    common::pump_for(Duration::from_millis(20));
    assert!(!enabled(), "Ctrl+F stays the editor's");
    let pdf = f.state.pdf.get().unwrap();
    pdf.open(&pdf_file);
    common::pump_until(TIMEOUT, || {
        pdf.pdf().is_some() && pdf.view().is_mapped() && pdf.view().height() > 0
    });
    assert!(pdf.view().grab_focus());
    common::pump_until(TIMEOUT, enabled);
    // A popover taking the focus (the command palette) leaves it as it was.
    let entry = gtk::Entry::new();
    let popover = gtk::Popover::builder().child(&entry).build();
    popover.set_parent(editor.view());
    popover.popup();
    entry.grab_focus();
    common::pump_for(Duration::from_millis(50));
    assert!(enabled(), "still the PDF's state behind the popover");
    popover.popdown();
    popover.unparent();
    editor.view().grab_focus();
    common::pump_until(TIMEOUT, || !enabled());
}

// ----- TextPoint -----

fn text_point() {
    let f = fixture("text-point", &[("main.tex", DOC)]);
    let editor = f.open("main.tex");
    let doc = editor.document().clone();
    common::pump_until(TIMEOUT, || doc.has_line_states());
    let at = |needle: &str, delta: usize| {
        TextPoint::new(&doc, offset_of(&editor, needle, delta)).expect("a point")
    };

    // A reference list: the label under the point, blanks trimmed.
    let p = at("eq:b", 2);
    assert_eq!(p.token_kind(), Some(TokenKind::RefArg));
    let (range, name) = p.item().expect("an item");
    assert_eq!(name, "eq:b");
    assert_eq!(&DOC[range.clone()], "eq:b");
    assert_eq!(p.anchor(), range);
    assert!(matches!(p.context, Context::Arg { ref cmd, .. } if &**cmd == "cref"));
    assert_eq!(at("eq:a", 0).item().unwrap().1, "eq:a");
    assert_eq!(at(", eq:b", 0).item(), None, "the comma");
    assert_eq!(at(", eq:b", 1).item(), None, "the blank");
    assert_eq!(at("knuth", 4).item().unwrap().1, "knuth");
    let file = at("chapters/a", 3);
    assert_eq!(file.token_kind(), Some(TokenKind::FileArg));
    assert_eq!(file.item().unwrap().1, "chapters/a");
    // Control words: on a letter or the backslash.
    let cref = at("\\cref", 2);
    let (range, name) = cref.control_word().unwrap();
    assert_eq!((name, &DOC[range]), ("cref", "\\cref"));
    assert_eq!(at("\\cref", 0).control_word().unwrap().1, "cref");
    let math = at("\\cF \\to", 0);
    assert_eq!(math.control_word().unwrap().1, "cF");
    assert!(math.context.is_math());
    assert_eq!(math.token_kind(), Some(TokenKind::MathCommand));
    // `\\word` is a line break and a word.
    assert_eq!(at("\\\\word", 3).control_word(), None);
    assert_eq!(at("See", 1).control_word(), None);
    assert_eq!(at("See", 1).item(), None);
    // Line and column.
    let p = at("See", 0);
    assert_eq!((p.line, p.column), (3, 0));
    assert_eq!(p.line_text, "See \\cref{eq:a, eq:b} and \\cite{knuth}.");
    assert_eq!(p.line_start(), offset_of(&editor, "See", 0));
    // Past the text, or inside a character: no point.
    assert!(TextPoint::new(&doc, DOC.len()).is_some());
    assert!(TextPoint::new(&doc, DOC.len() + 1).is_none());
    editor
        .buffer()
        .insert(&mut editor.buffer().start_iter(), "é");
    assert!(TextPoint::new(&doc, 1).is_none(), "inside é");
}

// ----- hover -----

/// A provider answering `markup` for the label `name` of a reference list, counting its calls.
fn label_provider(
    name: &'static str,
    markup: &'static str,
    calls: Rc<Cell<u32>>,
) -> impl Fn(&hover::HoverCtx) -> Option<HoverContent> + 'static {
    move |ctx| {
        calls.set(calls.get() + 1);
        (ctx.item()?.1 == name).then(|| HoverContent::Markup(markup.to_owned()))
    }
}

fn hover_priority() {
    let f = fixture("hover-priority", &[("main.tex", DOC)]);
    let editor = f.open("main.tex");
    let view = editor.view();
    // WP3.2's providers are off (`Fixture::open`); other modules' (the math preview) stay.
    let base = hover::provider_count(view);
    let order: Rc<RefCell<Vec<&str>>> = Rc::default();
    let log = |name: &'static str, answer: bool| {
        let order = order.clone();
        move |_: &hover::HoverCtx| {
            order.borrow_mut().push(name);
            answer.then(|| HoverContent::text(name))
        }
    };
    let low = hover::register(view, 10, log("low", true)).unwrap();
    let high = hover::register(view, 300, log("high", false)).unwrap();
    let mid = hover::register(view, 100, log("mid", true)).unwrap();
    let _mid2 = hover::register(view, 100, log("mid2", true)).unwrap();
    assert_eq!(hover::provider_count(view), base + 4);
    let offset = offset_of(&editor, "See", 0);
    let ctx = hover::HoverCtx::new(
        TextPoint::new(editor.document(), offset).unwrap(),
        Trigger::Pointer,
    );
    let content = hover::query(view, &ctx).unwrap();
    assert!(matches!(content, HoverContent::Markup(ref m) if m == "mid"));
    assert_eq!(*order.borrow(), ["high", "mid"], "the first answer wins");
    hover::unregister(view, mid);
    hover::unregister(view, high);
    order.borrow_mut().clear();
    assert!(matches!(hover::query(view, &ctx), Some(HoverContent::Markup(m)) if m == "mid2"));
    hover::unregister(view, low);
    assert_eq!(hover::provider_count(view), base + 1);
}

fn hover_markup() {
    let f = fixture("hover-markup", &[("main.tex", DOC)]);
    let editor = f.open("main.tex");
    let view = editor.view();
    let calls = Rc::new(Cell::new(0));
    hover::register(
        view,
        hover::PRIORITY_REFS,
        label_provider(
            "eq:b",
            "<b>Equation (2.3)</b>, page 4\n<tt>\\label{eq:b}</tt>",
            calls,
        ),
    )
    .unwrap();
    view.grab_focus();
    common::pump_until(TIMEOUT, || view.has_focus());
    let offset = offset_of(&editor, "eq:b", 1);
    assert!(hover::show_at(&editor, offset, Trigger::Pointer));
    let popover = hover::popover(view).expect("created on the first hover");
    common::pump_until(TIMEOUT, || popover.is_visible() && popover.is_mapped());
    assert!(popover.has_css_class(hover::CSS_CLASS));
    assert!(!popover.is_focusable() && !popover.can_focus());
    assert!(!popover.is_autohide());
    let label = hover::shown_widget(view).expect("the label");
    assert_eq!(label_text(&label), "Equation (2.3), page 4\n\\label{eq:b}");
    // WP3.10: the popover is as tall as the wrapped text. A wrapping label that the scroller
    // measured for no width asked for blank lines under the text (about 30 px for two lines).
    assert!(block_on(testmode::wait_for_frames(&f.state.window, 1)));
    let scroller = label
        .ancestor(gtk::ScrolledWindow::static_type())
        .expect("the hover's scroller");
    let (_, natural, _, _) = label.measure(gtk::Orientation::Vertical, label.width());
    assert!(
        scroller.height() <= natural + 2,
        "the hover is {} px tall for {natural} px of text",
        scroller.height()
    );
    let (range, trigger) = hover::shown_range(view).unwrap();
    assert_eq!(&DOC[range.clone()], "eq:b");
    assert_eq!(trigger, Trigger::Pointer);
    // It points at the label.
    let (pointing, rect) = popover.pointing_to();
    assert!(pointing, "the popover points at the label");
    let (x, y) = point_of(&editor, range.start);
    assert!(
        f64::from(rect.x()) <= x && f64::from(rect.y()) <= y,
        "{rect:?}"
    );
    assert!(f64::from(rect.y() + rect.height()) >= y);
    // The view keeps the keyboard.
    common::pump_for(Duration::from_millis(50));
    assert!(view.has_focus(), "the hover took the focus");
    assert_eq!(
        gtk::prelude::GtkWindowExt::focus(&f.state.window).as_ref(),
        Some(view.upcast_ref::<gtk::Widget>())
    );
    if let Ok(dir) = std::env::var("LEMMA_TEST_SNAPSHOTS") {
        for (scheme, name) in [
            (adw::ColorScheme::ForceLight, "m3-hover-light.png"),
            (adw::ColorScheme::ForceDark, "m3-hover-dark.png"),
        ] {
            adw::StyleManager::default().set_color_scheme(scheme);
            hover::hide(view);
            assert!(hover::show_at(&editor, offset, Trigger::Pointer));
            assert!(block_on(testmode::wait_for_frames(&f.state.window, 2)));
            let shot = Path::new(&dir).join(name);
            block_on(testmode::snapshot_next_frame(&f.state.window, &shot)).unwrap();
            println!("  saved {}", shot.display());
        }
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::Default);
    }
    hover::hide(view);
    assert!(!popover.is_visible());
    assert!(!hover::is_shown(view));
    assert!(!hover::show_at(
        &editor,
        offset_of(&editor, "See", 0),
        Trigger::Pointer
    ));
}

fn hover_pointer() {
    let f = fixture("hover-pointer", &[("main.tex", DOC)]);
    let editor = f.open("main.tex");
    let view = editor.view();
    let calls = Rc::new(Cell::new(0));
    hover::register(
        view,
        hover::PRIORITY_REFS,
        label_provider("eq:b", "Equation (2.3)", calls.clone()),
    )
    .unwrap();
    let triggers: Rc<RefCell<Vec<Trigger>>> = Rc::default();
    let seen = triggers.clone();
    hover::register(view, 500, move |ctx| {
        seen.borrow_mut().push(ctx.trigger);
        None
    })
    .unwrap();
    let label = offset_of(&editor, "eq:b", 0);
    let (x, y) = point_of(&editor, label + 1);
    for offset in label..label + 4 {
        assert_character_columns(&editor, offset);
    }
    // Past the end of a line, and over the gutter: no character.
    let end = offset_of(&editor, "{knuth}.", 8);
    let end_rect = editor.view().iter_location(&editor.iter_near(end).unwrap());
    let (ex, ey) = editor.view().buffer_to_window_coords(
        gtk::TextWindowType::Widget,
        end_rect.x() + 40,
        end_rect.y() + 2,
    );
    assert_eq!(editor.offset_at_point(f64::from(ex), f64::from(ey)), None);
    assert_eq!(editor.offset_at_point(1.0, y), None, "the gutter");

    // Resting on the label shows it after the delay, not before.
    hover::pointer_moved(view, x, y);
    common::pump_for(Duration::from_millis(20));
    assert!(!hover::is_shown(view), "before the delay");
    common::pump_until(TIMEOUT, || hover::is_shown(view));
    assert_eq!(*triggers.borrow(), [Trigger::Pointer]);
    let popover = hover::popover(view).unwrap();
    common::pump_until(TIMEOUT, || popover.is_visible());
    assert_eq!(calls.get(), 1);

    // Moving inside the label keeps it, without asking again.
    let (x2, y2) = point_of(&editor, label + 3);
    hover::pointer_moved(view, x2, y2);
    common::pump_for(hover::LEAVE_GRACE + Duration::from_millis(150));
    assert!(popover.is_visible());
    assert_eq!(calls.get(), 1);

    // Onto the popover: it stays (grace) even though the pointer left the range.
    let (ox, oy) = point_of(&editor, offset_of(&editor, "See", 1));
    hover::pointer_moved(view, ox, oy);
    common::pump_for(hover::LEAVE_GRACE / 3);
    assert!(popover.is_visible(), "within the grace");
    // Leaving for plain text hides it.
    common::pump_until(TIMEOUT, || !popover.is_visible());
    assert!(!hover::is_shown(view));

    // Back on the label, then out of the view.
    hover::pointer_moved(view, x, y);
    common::pump_until(TIMEOUT, || popover.is_visible());
    hover::pointer_left(view);
    common::pump_until(TIMEOUT, || !popover.is_visible());

    // `[editor] hover = false`: no pointer hovers.
    let mut config = (*f.state.config.get()).clone();
    config.editor.hover = false;
    f.state.set_config(Rc::new(config));
    hover::pointer_moved(view, x2, y2);
    common::pump_for(Duration::from_millis(300));
    assert!(!hover::is_shown(view));
    // The keyboard still works.
    assert!(hover::show_at(&editor, label, Trigger::Keyboard));
}

fn hover_hiding() {
    let long: String = DOC.replace(
        "\\end{document}\n",
        &format!("{}\\end{{document}}\n", "filler line\n".repeat(200)),
    );
    let f = fixture("hover-hiding", &[("main.tex", &long)]);
    let editor = f.open("main.tex");
    let view = editor.view();
    let calls = Rc::new(Cell::new(0));
    hover::register(
        view,
        hover::PRIORITY_REFS,
        label_provider("eq:b", "Equation (2.3)", calls.clone()),
    )
    .unwrap();
    let label = offset_of(&editor, "eq:b", 1);
    let (x, y) = point_of(&editor, label);
    let shown = || hover::popover(view).is_some_and(|p| p.is_visible());

    // Typing (a key in the view) hides it, and it does not come back by itself.
    hover::pointer_moved(view, x, y);
    common::pump_until(TIMEOUT, &shown);
    let event = keys::event_for(&editor, gdk::Key::a, gdk::ModifierType::empty());
    keys::dispatch(view, &event);
    assert!(!hover::is_shown(view));
    common::pump_for(Duration::from_millis(250));
    assert!(!shown(), "the pointer has to move again");
    // A modifier alone does not hide it.
    hover::pointer_moved(view, x + 1.0, y);
    common::pump_until(TIMEOUT, &shown);
    keys::dispatch(
        view,
        &keys::event_for(&editor, gdk::Key::Control_L, gdk::ModifierType::empty()),
    );
    assert!(shown());

    // A change of the text hides it.
    editor.buffer().insert(&mut editor.buffer().end_iter(), "%");
    assert!(!hover::is_shown(view));
    hover::pointer_moved(view, x, y);
    common::pump_until(TIMEOUT, &shown);

    // Scrolling hides it.
    let adjustment = view.vadjustment().unwrap();
    common::pump_until(TIMEOUT, || {
        adjustment.upper() > adjustment.page_size() + 50.0
    });
    adjustment.set_value(adjustment.value() + 40.0);
    assert!(!hover::is_shown(view));
    common::pump_for(Duration::from_millis(250));
    assert!(!shown());

    // A place scrolled out of the view gets no popover (it would point outside the window).
    adjustment.set_value(adjustment.upper() - adjustment.page_size());
    common::pump_for(Duration::from_millis(50));
    let before = common::logged_problems();
    assert!(
        hover::show_at(&editor, label, Trigger::Pointer),
        "the provider answered"
    );
    common::pump_for(Duration::from_millis(50));
    assert!(!shown() && !hover::is_shown(view));
    common::assert_no_new_problems(before);
    // The keyboard brings the cursor into view first.
    set_cursor(&editor, label);
    assert!(hover::show_at_cursor(&f.state));
    common::pump_until(TIMEOUT, shown);
    common::assert_no_new_problems(before);
}

fn hover_pending() {
    let f = fixture("hover-pending", &[("main.tex", DOC)]);
    let editor = f.open("main.tex");
    let view = editor.view();
    type Senders = Rc<RefCell<Vec<async_channel::Sender<Option<HoverContent>>>>>;
    let senders: Senders = Rc::default();
    let keep = senders.clone();
    hover::register(view, hover::PRIORITY_MATH, move |ctx| {
        if !ctx.context.is_math() {
            return None;
        }
        // The whole formula.
        let start = ctx.line_start() + ctx.line_text.find('$')?;
        let end = ctx.line_start() + ctx.line_text.rfind('$')? + 1;
        ctx.set_range(start..end);
        let (tx, rx) = async_channel::bounded(1);
        keep.borrow_mut().push(tx);
        Some(HoverContent::pending(async move {
            rx.recv().await.ok().flatten()
        }))
    })
    .unwrap();
    let math = offset_of(&editor, "\\cF \\to", 0);
    assert!(hover::show_at(&editor, math, Trigger::Pointer));
    assert!(hover::is_shown(view));
    let (range, _) = hover::shown_range(view).unwrap();
    assert_eq!(&DOC[range], "$\\cF \\to \\Hom$");
    assert!(hover::popover(view).is_none_or(|p| !p.is_visible()));

    // A newer hover wins: the older answer is dropped.
    let to = offset_of(&editor, " \\to", 1);
    assert!(hover::show_at(&editor, to, Trigger::Pointer));
    assert_eq!(senders.borrow().len(), 2);
    let first = senders.borrow()[0].clone();
    let _ = first.try_send(Some(HoverContent::text("old")));
    common::pump_for(Duration::from_millis(50));
    assert!(hover::popover(view).is_none_or(|p| !p.is_visible()));

    // Slow: a spinner first, then the answer.
    common::pump_until(TIMEOUT, || {
        hover::shown_widget(view).is_some_and(|w| w.is::<adw::Spinner>())
    });
    let rendered = gtk::Label::new(Some("rendered formula"));
    senders.borrow()[1]
        .try_send(Some(HoverContent::Widget(rendered.clone().upcast())))
        .unwrap();
    common::pump_until(TIMEOUT, || {
        hover::shown_widget(view).as_ref() == Some(rendered.upcast_ref())
    });
    // Nothing after all: the popover goes.
    assert!(hover::show_at(&editor, math, Trigger::Pointer));
    let last = senders.borrow().last().unwrap().clone();
    last.try_send(None).unwrap();
    common::pump_until(TIMEOUT, || !hover::is_shown(view));
    common::pump_until(TIMEOUT, || {
        hover::popover(view).is_some_and(|p| !p.is_visible())
    });
}

fn hover_keyboard() {
    let f = fixture_with("hover-keyboard", &[("main.tex", DOC)], |c| {
        c.editor.vim = true
    });
    let editor = f.open("main.tex");
    let view = editor.view();
    let triggers: Rc<RefCell<Vec<(Trigger, usize)>>> = Rc::default();
    let seen = triggers.clone();
    hover::register(view, hover::PRIORITY_REFS, move |ctx| {
        let (range, name) = ctx.item()?;
        seen.borrow_mut().push((ctx.trigger, range.start));
        Some(HoverContent::text(name))
    })
    .unwrap();
    view.grab_focus();
    let label = offset_of(&editor, "eq:a", 0);

    // Alt+K (win.show-hover) at the cursor.
    set_cursor(&editor, label + 2);
    f.activate("win.show-hover");
    assert_eq!(*triggers.borrow(), [(Trigger::Keyboard, label)]);
    assert_eq!(hover::shown_range(view).unwrap().1, Trigger::Keyboard);
    let popover = hover::popover(view).unwrap();
    common::pump_until(TIMEOUT, || popover.is_visible());
    // The pointer moving elsewhere leaves a keyboard hover alone.
    let (x, y) = point_of(&editor, offset_of(&editor, "See", 0));
    hover::pointer_moved(view, x, y);
    common::pump_for(hover::LEAVE_GRACE + Duration::from_millis(100));
    assert!(popover.is_visible());

    // Right after a name (insert mode, plain editing): the character before the cursor.
    hover::hide(view);
    triggers.borrow_mut().clear();
    set_cursor(&editor, label + "eq:a".len());
    assert!(hover::show_at_cursor(&f.state));
    assert_eq!(triggers.borrow().last(), Some(&(Trigger::Keyboard, label)));
    // Nothing there: false.
    hover::hide(view);
    set_cursor(&editor, offset_of(&editor, "See", 1));
    assert!(!hover::show_at_cursor(&f.state));
    assert!(!hover::is_shown(view));

    // `K` in Vim normal mode (a [vim.normal] binding of win.show-hover).
    assert_eq!(editor.vim_status().unwrap().mode, VimMode::Normal);
    set_cursor(&editor, label + 1);
    triggers.borrow_mut().clear();
    let k = keys::event_for(&editor, gdk::Key::K, gdk::ModifierType::SHIFT_MASK);
    assert_eq!(keys::dispatch(view, &k), glib::Propagation::Stop);
    common::pump_until(TIMEOUT, || hover::is_shown(view));
    assert_eq!(*triggers.borrow(), [(Trigger::Keyboard, label)]);
    assert_eq!(editor.document().text(), DOC, "K changed nothing");
    // Any other key hides it and goes on to Vim.
    let j = keys::event_for(&editor, gdk::Key::j, gdk::ModifierType::empty());
    assert_eq!(keys::dispatch(view, &j), glib::Propagation::Proceed);
    assert!(!hover::is_shown(view));
}

fn hover_invalid_markup() {
    let f = fixture("hover-invalid", &[("main.tex", DOC)]);
    let editor = f.open("main.tex");
    let view = editor.view();
    hover::register(view, 1, |_| {
        Some(HoverContent::Markup("a < b & <i>c".into()))
    })
    .unwrap();
    let before = common::logged_problems();
    assert!(hover::show_at(&editor, 0, Trigger::Keyboard));
    common::pump_for(Duration::from_millis(50));
    let label = hover::shown_widget(view).unwrap();
    assert_eq!(label_text(&label), "a < b & <i>c");
    common::assert_no_new_problems(before);
}

fn registries_detach() {
    let f = fixture("detach", &[("main.tex", DOC), ("b.tex", "B\n")]);
    let editor = f.open("main.tex");
    f.open("b.tex");
    let view = editor.view().clone();
    hover::register(&view, 1, |_| Some(HoverContent::text("x"))).unwrap();
    goto::register(&view, 1, |_| None).unwrap();
    assert!(hover::show_at(&editor, 0, Trigger::Keyboard));
    let popover = hover::popover(&view).unwrap();
    assert!(popover.parent().is_some());
    let weak_view = view.downgrade();
    drop(view);
    let page = f.state.tab_view.page(editor.widget());
    drop(editor);
    f.state.tab_view.close_page(&page);
    common::pump_for(Duration::from_millis(50));
    assert!(popover.parent().is_none(), "the popover left the view");
    assert!(!popover.is_visible());
    // The view went with its tab (nothing of the registries kept it).
    common::pump_until(TIMEOUT, || weak_view.upgrade().is_none());
}

// ----- goto -----

fn goto_files() -> Vec<(&'static str, &'static str)> {
    vec![("main.tex", DOC), ("chapters/a.tex", CHAPTER)]
}

/// The resolvers WP3.2 will have, in miniature: `\input{chapters/a}` → the file, `eq:b` → the
/// chapter's label line.
fn register_test_resolvers(f: &Fixture, editor: &Editor) {
    let (file, chapter) = (f.path("chapters/a.tex"), f.path("chapters/a.tex"));
    goto::register(editor.view(), goto::PRIORITY_REFS, move |ctx| {
        let (_, name) = ctx.item()?;
        match name {
            "chapters/a" => Some(GotoTarget::File {
                path: file.clone(),
                offset: 0,
            }),
            "eq:b" => Some(GotoTarget::Line {
                path: chapter.clone(),
                line: 1,
                find: Some("\\label{sec:a}".into()),
            }),
            _ => None,
        }
    })
    .unwrap();
}

fn goto_priority() {
    let f = fixture("goto-priority", &goto_files());
    let editor = f.open("main.tex");
    let view = editor.view();
    assert_eq!(goto::resolver_count(view), 0, "WP3.2's resolvers are stubs");
    let order: Rc<RefCell<Vec<&str>>> = Rc::default();
    let log = |name: &'static str, offset: Option<usize>| {
        let order = order.clone();
        let path = f.path("main.tex");
        move |_: &goto::GotoCtx| {
            order.borrow_mut().push(name);
            offset.map(|offset| GotoTarget::File {
                path: path.clone(),
                offset,
            })
        }
    };
    goto::register(view, 1, log("low", Some(1))).unwrap();
    let high = goto::register(view, 9, log("high", None)).unwrap();
    goto::register(view, 5, log("mid", Some(5))).unwrap();
    let target = goto::resolve_at(&editor, 0, Trigger::Keyboard).unwrap();
    assert_eq!(
        target,
        GotoTarget::File {
            path: f.path("main.tex"),
            offset: 5
        }
    );
    assert_eq!(*order.borrow(), ["high", "mid"]);
    goto::unregister(view, high);
    assert_eq!(goto::resolver_count(view), 2);
}

fn wait_cursor(f: &Fixture, file: &str, offset: usize) {
    let path = f.path(file);
    common::pump_until(TIMEOUT, || {
        f.active_path().as_deref() == Some(path.as_path())
            && f.state.active_editor().unwrap().cursor_offset() == offset
    });
}

fn goto_jumps() {
    let f = fixture("goto-jumps", &goto_files());
    let editor = f.open("main.tex");
    register_test_resolvers(&f, &editor);
    let start = offset_of(&editor, "eq:b", 2);
    set_cursor(&editor, start);
    assert!(goto::goto_definition(&f.state));
    // The chapter, on its label.
    let label = CHAPTER.find("\\label{sec:a}").unwrap();
    wait_cursor(&f, "chapters/a.tex", label);
    let chapter = f.state.active_editor().unwrap();
    register_test_resolvers(&f, &chapter);
    assert_eq!(
        goto::jumps(&f.state),
        (vec![(f.path("main.tex"), start)], vec![])
    );
    assert!(chapter.view().has_focus());
    // Back to where the cursor was, then forward again.
    assert!(goto::back(&f.state));
    wait_cursor(&f, "main.tex", start);
    assert_eq!(
        goto::jumps(&f.state),
        (vec![], vec![(f.path("chapters/a.tex"), label)])
    );
    assert!(goto::can_go_forward(&f.state) && !goto::can_go_back(&f.state));
    f.activate("win.goto-forward");
    wait_cursor(&f, "chapters/a.tex", label);
    f.activate("win.goto-back");
    wait_cursor(&f, "main.tex", start);
    // Nowhere further back.
    assert!(!goto::back(&f.state));
    // A new jump drops the forward list; `\input` goes to the file's start.
    set_cursor(&editor, offset_of(&editor, "chapters/a", 1));
    f.activate("win.goto-definition");
    wait_cursor(&f, "chapters/a.tex", 0);
    let (back, forward) = goto::jumps(&f.state);
    assert_eq!(back.len(), 1);
    assert!(forward.is_empty());
    // Nothing at the cursor: false (a toast), nothing recorded.
    f.state.select_editor(&editor);
    set_cursor(&editor, offset_of(&editor, "See", 0));
    assert!(!goto::goto_definition(&f.state));
    assert_eq!(goto::jumps(&f.state).0.len(), 1);
}

fn goto_marks_and_cap() {
    let f = fixture("goto-marks", &goto_files());
    let editor = f.open("main.tex");
    register_test_resolvers(&f, &editor);
    let start = offset_of(&editor, "eq:b", 0);
    set_cursor(&editor, start);
    assert!(goto::goto_definition(&f.state));
    wait_cursor(&f, "chapters/a.tex", CHAPTER.find("\\label").unwrap());
    // An edit before the recorded place moves it.
    let buffer = editor.buffer();
    buffer.insert(&mut buffer.start_iter(), "% new first line\n");
    assert_eq!(
        goto::jumps(&f.state).0,
        vec![(f.path("main.tex"), start + 17)]
    );
    assert!(goto::back(&f.state));
    wait_cursor(&f, "main.tex", start + 17);

    // At most MAX_JUMPS entries: the oldest go.
    let text_len = editor.document().text().len();
    for i in 0..goto::MAX_JUMPS + 5 {
        set_cursor(&editor, i % text_len);
        let target = GotoTarget::File {
            path: f.path("main.tex"),
            offset: (i + 7) % text_len,
        };
        block_on(goto::navigate(&f.state, target)).unwrap();
    }
    assert_eq!(goto::jumps(&f.state).0.len(), goto::MAX_JUMPS);
    // A jump to where the cursor already is records nothing.
    let here = editor.cursor_offset();
    let before = goto::jumps(&f.state).0.len();
    block_on(goto::navigate(
        &f.state,
        GotoTarget::File {
            path: f.path("main.tex"),
            offset: here,
        },
    ))
    .unwrap();
    assert_eq!(goto::jumps(&f.state).0.len(), before);
}

fn goto_vim() {
    let f = fixture_with("goto-vim", &goto_files(), |c| c.editor.vim = true);
    let editor = f.open("main.tex");
    register_test_resolvers(&f, &editor);
    let view = editor.view();
    view.grab_focus();
    assert_eq!(editor.vim_status().unwrap().mode, VimMode::Normal);
    let key = |editor: &Editor, keyval: gdk::Key, state: gdk::ModifierType| {
        keys::dispatch(editor.view(), &keys::event_for(editor, keyval, state))
    };
    let none = gdk::ModifierType::empty();

    // Ctrl+O with an empty jump list is Vim's.
    assert_eq!(
        key(&editor, gdk::Key::o, gdk::ModifierType::CONTROL_MASK),
        glib::Propagation::Proceed
    );

    // `gd`: g is held (it starts bindings), d completes gd.
    let start = offset_of(&editor, "eq:b", 1);
    set_cursor(&editor, start);
    assert_eq!(key(&editor, gdk::Key::g, none), glib::Propagation::Stop);
    assert_eq!(key(&editor, gdk::Key::d, none), glib::Propagation::Stop);
    let label = CHAPTER.find("\\label{sec:a}").unwrap();
    wait_cursor(&f, "chapters/a.tex", label);
    assert_eq!(editor.document().text(), DOC, "gd typed nothing");

    // Ctrl+O in normal mode goes back now.
    let chapter = f.state.active_editor().unwrap();
    assert_eq!(chapter.vim_status().unwrap().mode, VimMode::Normal);
    assert_eq!(
        key(&chapter, gdk::Key::o, gdk::ModifierType::CONTROL_MASK),
        glib::Propagation::Stop
    );
    wait_cursor(&f, "main.tex", start);
    // Not in insert mode (Vim's Ctrl+O there), nor with something pending.
    block_on(goto::navigate(
        &f.state,
        GotoTarget::File {
            path: f.path("main.tex"),
            offset: 0,
        },
    ))
    .unwrap();
    assert!(goto::can_go_back(&f.state));
    let im = editor.vim().unwrap();
    let feed = |keyval: gdk::Key| {
        assert_eq!(key(&editor, keyval, none), glib::Propagation::Proceed);
        common::feed_vim_key(&im, editor.view(), keyval, none);
    };
    feed(gdk::Key::_2);
    common::pump_until(TIMEOUT, || {
        editor.vim_status().is_some_and(|s| s.command == "2")
    });
    assert_eq!(
        key(&editor, gdk::Key::o, gdk::ModifierType::CONTROL_MASK),
        glib::Propagation::Proceed,
        "2<C-o> is Vim's"
    );
    lemma_app::editor::vim::cancel_pending(&im, editor.view());
    feed(gdk::Key::i);
    common::pump_until(TIMEOUT, || {
        editor
            .vim_status()
            .is_some_and(|s| s.mode == VimMode::Insert)
    });
    assert_eq!(
        key(&editor, gdk::Key::o, gdk::ModifierType::CONTROL_MASK),
        glib::Propagation::Proceed
    );
}

fn goto_pointer() {
    let f = fixture("goto-pointer", &goto_files());
    let editor = f.open("main.tex");
    register_test_resolvers(&f, &editor);
    let file = offset_of(&editor, "chapters/a", 0);
    let (x, y) = point_of(&editor, file + 3);

    // Ctrl held over a name with a target: underlined, a hand.
    goto::pointer_moved(&editor, x, y, true);
    let link = goto::link_range(editor.view()).expect("a link");
    assert_eq!(&DOC[link.clone()], "chapters/a");
    let tag = editor
        .buffer()
        .tag_table()
        .lookup(goto::LINK_TAG)
        .expect("the link tag");
    let iter = editor.iter_near(file + 1).unwrap();
    assert!(iter.has_tag(&tag));
    let cursor = |editor: &Editor| {
        editor
            .view()
            .cursor()
            .and_then(|c| c.name())
            .map(|n| n.to_string())
    };
    assert_eq!(cursor(&editor).as_deref(), Some("pointer"));
    // Without Ctrl, or over plain text, it goes.
    goto::pointer_moved(&editor, x, y, false);
    assert_eq!(goto::link_range(editor.view()), None);
    assert!(!editor.iter_near(file + 1).unwrap().has_tag(&tag));
    let (px, py) = point_of(&editor, offset_of(&editor, "See", 1));
    goto::pointer_moved(&editor, px, py, true);
    assert_eq!(goto::link_range(editor.view()), None);
    assert_eq!(cursor(&editor).as_deref(), Some("text"));
    assert!(!editor.document().is_dirty(), "underlining is not an edit");
    // Text that moves the underlined name while Ctrl is held (Ctrl+V or Ctrl+Z at a cursor
    // before it on its line): once the pointer moves on, no character keeps the underline.
    goto::pointer_moved(&editor, x, y, true);
    assert!(goto::link_range(editor.view()).is_some());
    let buffer = editor.buffer();
    let line = DOC[..file].rfind('\n').map_or(0, |i| i + 1);
    buffer.insert(&mut editor.iter_near(line).unwrap(), "xy");
    goto::pointer_moved(&editor, x, y, false);
    let mut at = buffer.start_iter();
    assert!(
        !at.starts_tag(Some(&tag)) && !at.forward_to_tag_toggle(Some(&tag)),
        "the underline went entirely"
    );
    // Over the name again after the change: the name where it is now.
    let (nx, ny) = point_of(&editor, file + 2 + 3);
    goto::pointer_moved(&editor, nx, ny, true);
    assert_eq!(
        goto::link_range(editor.view()),
        Some(file + 2..file + 2 + "chapters/a".len())
    );
    goto::pointer_moved(&editor, nx, ny, false);
    buffer.delete(
        &mut editor.iter_near(line).unwrap(),
        &mut editor.iter_near(line + 2).unwrap(),
    );
    // Underlined text copied (Ctrl+C while the pointer rests on a name) and pasted into the
    // same document later does not bring the underline along.
    goto::pointer_moved(&editor, x, y, true);
    assert!(goto::link_range(editor.view()).is_some());
    buffer.select_range(
        &editor.iter_near(line).unwrap(),
        &editor.iter_near(file + "chapters/a".len() + 1).unwrap(),
    );
    buffer.copy_clipboard(&editor.view().clipboard());
    goto::pointer_moved(&editor, x, y, false);
    let len = DOC.len();
    buffer.place_cursor(&buffer.end_iter());
    editor.view().emit_paste_clipboard();
    common::pump_until(TIMEOUT, || editor.document().text().len() > len);
    let mut at = buffer.start_iter();
    assert!(
        !at.starts_tag(Some(&tag)) && !at.forward_to_tag_toggle(Some(&tag)),
        "a pasted copy is not underlined"
    );
    buffer.delete(&mut editor.iter_near(len).unwrap(), &mut buffer.end_iter());
    assert_eq!(editor.document().text(), DOC);

    // Ctrl+click.
    assert!(!goto::ctrl_click(
        &f.state,
        &editor,
        offset_of(&editor, "See", 0)
    ));
    assert!(goto::ctrl_click(&f.state, &editor, file + 2));
    wait_cursor(&f, "chapters/a.tex", 0);
}

fn goto_targets() {
    let f = fixture(
        "goto-targets",
        &[
            ("main.tex", DOC),
            ("chapters/a.tex", CHAPTER),
            ("fig.png", "not really a png"),
            ("tabs.tex", "x\ty\n\tz\n"),
            ("crlf.tex", "a\r\n\r\n  \r\n  b\r\n"),
        ],
    );
    f.open("main.tex");
    // A line: the first non-blank character, or the text to find; past the end: the last line.
    block_on(goto::navigate(
        &f.state,
        GotoTarget::Line {
            path: f.path("chapters/a.tex"),
            line: 2,
            find: None,
        },
    ))
    .unwrap();
    wait_cursor(&f, "chapters/a.tex", CHAPTER.find("Text").unwrap());
    block_on(goto::navigate(
        &f.state,
        GotoTarget::Line {
            path: f.path("chapters/a.tex"),
            line: 0,
            find: Some("{A}".into()),
        },
    ))
    .unwrap();
    wait_cursor(&f, "chapters/a.tex", "\\section".len());
    block_on(goto::navigate(
        &f.state,
        GotoTarget::File {
            path: f.path("chapters/a.tex"),
            offset: 10_000,
        },
    ))
    .unwrap();
    wait_cursor(&f, "chapters/a.tex", CHAPTER.len());

    // A line and column (Go to Line): the column as the status bar counts it (a tab reaches the
    // next tab stop), clamped to the line's end; a line past the end is the last line with text
    // (the empty one after the final line break is none, as in Vim); without a column, the
    // line's first non-blank character.
    let tabs = f.open("tabs.tex");
    let tab = sourceview5::prelude::ViewExt::tab_width(tabs.view());
    let go = |line, column| {
        block_on(goto::navigate(
            &f.state,
            GotoTarget::LineColumn {
                path: f.path("tabs.tex"),
                line,
                column,
            },
        ))
        .unwrap();
    };
    go(0, Some(tab));
    wait_cursor(&f, "tabs.tex", 2);
    assert_eq!(
        tabs.cursor_position(),
        (1, tab + 1),
        "the status bar's column"
    );
    go(0, Some(1));
    wait_cursor(&f, "tabs.tex", 1);
    go(0, Some(99));
    wait_cursor(&f, "tabs.tex", 3);
    go(1, None);
    wait_cursor(&f, "tabs.tex", 5);
    go(99, None);
    wait_cursor(&f, "tabs.tex", 5);
    go(99, Some(0));
    wait_cursor(&f, "tabs.tex", 4);
    // With Windows line breaks, a blank line's first non-blank character is its line break:
    // the cursor goes before its `\r`, never between the `\r` and the `\n`.
    f.open("crlf.tex");
    for (line, offset) in [(1, 3), (2, 7), (3, 11)] {
        block_on(goto::navigate(
            &f.state,
            GotoTarget::LineColumn {
                path: f.path("crlf.tex"),
                line,
                column: None,
            },
        ))
        .unwrap();
        wait_cursor(&f, "crlf.tex", offset);
    }

    // The PDF: an error until there is one.
    let e = block_on(goto::navigate(
        &f.state,
        GotoTarget::Pdf {
            page: 0,
            rect: (72.0, 100.0, 50.0, 12.0),
        },
    ))
    .unwrap_err();
    assert!(e.contains("build the document first"), "{e}");
    let pdf_file = f.dir.join("main.pdf");
    std::fs::copy(common::fixtures().join("proj/main.pdf"), &pdf_file).unwrap();
    let pdf = f.state.pdf.get().unwrap();
    pdf.open(&pdf_file);
    common::pump_until(TIMEOUT, || {
        pdf.pdf().is_some() && pdf.view().page_count() > 0
    });
    f.state.pdf_pane.set_visible(false);
    block_on(goto::navigate(
        &f.state,
        GotoTarget::Pdf {
            page: 1,
            rect: (72.0, 100.0, 50.0, 12.0),
        },
    ))
    .unwrap();
    assert!(f.state.pdf_pane.is_visible());
    assert_eq!(
        pdf.view().highlight().map(|(page, _)| page),
        Some(1),
        "the place is flashed"
    );

    // An image: the launcher (here the test hook), never an editor tab.
    let launched: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
    let log = launched.clone();
    goto::set_launch_hook(
        &f.state,
        Some(Box::new(move |path: &Path| {
            log.borrow_mut().push(path.to_path_buf());
            true
        })),
    );
    let tabs = f.state.editors().len();
    block_on(goto::navigate(
        &f.state,
        GotoTarget::External {
            path: f.path("fig.png"),
        },
    ))
    .unwrap();
    assert_eq!(*launched.borrow(), [f.path("fig.png")]);
    assert_eq!(f.state.editors().len(), tabs);
    // Without the hook a scripted run refuses to start other applications.
    goto::set_launch_hook(&f.state, None);
    let e = block_on(goto::navigate(
        &f.state,
        GotoTarget::External {
            path: f.path("fig.png"),
        },
    ))
    .unwrap_err();
    assert!(e.contains("scripted"), "{e}");
}

fn goto_back_handlers() {
    let f = fixture("goto-back-handlers", &goto_files());
    let editor = f.open("main.tex");
    register_test_resolvers(&f, &editor);
    set_cursor(&editor, offset_of(&editor, "eq:b", 0));
    assert!(goto::goto_definition(&f.state));
    wait_cursor(&f, "chapters/a.tex", CHAPTER.find("\\label").unwrap());
    let calls = Rc::new(Cell::new(0));
    let handled = Rc::new(Cell::new(true));
    let (c, h) = (calls.clone(), handled.clone());
    let id = goto::add_back_handler(&f.state, move |_| {
        c.set(c.get() + 1);
        h.get()
    })
    .unwrap();
    // The handler went back itself: the jump list stays.
    f.activate("win.goto-back");
    assert_eq!(calls.get(), 1);
    assert_eq!(goto::jumps(&f.state).0.len(), 1);
    // It declines: the jump list goes back.
    handled.set(false);
    f.activate("win.goto-back");
    assert_eq!(calls.get(), 2);
    assert_eq!(goto::jumps(&f.state).0.len(), 0);
    goto::remove_back_handler(&f.state, id);
    f.activate("win.goto-back");
    assert_eq!(calls.get(), 2);
}

// ----- session, configuration, stubs -----

fn session_hooks() {
    let f = fixture("session", &[("main.tex", DOC), ("b.tex", "B\n")]);
    // A window that quits by itself (tests, snapshots) saves no session by default.
    assert!(!f.state.session_saves_enabled());
    f.state.session_changed();
    assert!(!f.state.session_save_pending());

    f.state.set_session_autosave(Some(true));
    f.state.set_session_debounce(Duration::from_millis(250));
    assert!(f.state.session_saves_enabled());
    let editor = block_on(f.state.open_file(&f.dir.join("main.tex"))).unwrap();
    assert!(f.state.session_save_pending(), "a tab opened");
    common::pump_until(TIMEOUT, || !f.state.session_save_pending());
    // Debounced: a burst of changes keeps postponing one save.
    for i in 0..6 {
        set_cursor(&editor, i * 3);
        assert!(f.state.session_save_pending(), "cursor move {i}");
        common::pump_for(Duration::from_millis(60));
        assert!(
            f.state.session_save_pending(),
            "still waiting after move {i}"
        );
    }
    common::pump_until(TIMEOUT, || !f.state.session_save_pending());
    let expect_save = |what: &str, change: &dyn Fn()| {
        common::pump_until(TIMEOUT, || !f.state.session_save_pending());
        change();
        assert!(f.state.session_save_pending(), "{what}");
    };
    expect_save("the sidebar page", &|| {
        f.state.sidebar.show_page(PAGE_SEARCH)
    });
    expect_save("the PDF pane", &|| {
        f.state.pdf_pane.set_visible(!f.state.pdf_pane.is_visible());
    });
    expect_save("the PDF strip", &|| {
        let split = &f.state.pdf_sidebar.split;
        split.set_show_sidebar(!split.shows_sidebar());
    });
    expect_save("a new tab", &|| {
        block_on(f.state.open_file(&f.dir.join("b.tex"))).unwrap();
    });
    expect_save("another tab selected", &|| f.state.select_editor(&editor));
    expect_save("the split", &|| {
        f.state.paned.set_position(f.state.paned.position() - 20);
    });
    // Closing saves at once.
    f.state.save_session_now();
    assert!(!f.state.session_save_pending());
    // `[session] restore = false`: nothing is saved.
    let mut config = (*f.state.config.get()).clone();
    config.session.restore = false;
    f.state.set_config(Rc::new(config));
    assert!(!f.state.session_saves_enabled());
    set_cursor(&editor, 1);
    assert!(!f.state.session_save_pending());
}

fn edit_config() {
    let f = fixture("edit-config", &[]);
    assert!(
        f.state.edit_config_file(|t| Ok(t.to_owned())).is_err(),
        "no file"
    );
    let dotfiles = f.dir.join("dotfiles");
    std::fs::create_dir_all(&dotfiles).unwrap();
    let target = dotfiles.join("lemma.toml");
    let original = "# my settings\n[editor]\nwrap = false # long lines\n";
    std::fs::write(&target, original).unwrap();
    let config = f.dir.join("config/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    common::require_symlinks();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &config).unwrap();
    f.state
        .set_settings_files(Some(SettingsFiles::next_to(config.clone())));
    assert_eq!(f.state.config_file(), Some(config.clone()));

    // Written where the link points, comments kept, applied at once.
    let configs: Rc<Cell<u32>> = Rc::default();
    let count = configs.clone();
    f.state
        .connect_config_changed(move |_, _| count.set(count.get() + 1));
    f.state
        .edit_config_file(|text| {
            lemma_config::set_value(text, "pdf", "thumbnails", ConfigValue::Bool(true))
        })
        .unwrap();
    assert!(std::fs::symlink_metadata(&config).unwrap().is_symlink());
    let written = std::fs::read_to_string(&target).unwrap();
    assert!(written.starts_with(original), "{written}");
    assert!(written.contains("[pdf]\nthumbnails = true\n"), "{written}");
    assert!(f.state.config.pdf.thumbnails);
    assert!(!f.state.config.editor.wrap);
    assert!(f.state.pdf_sidebar.split.shows_sidebar(), "applied live");
    assert_eq!(configs.get(), 1);
    // Back to the default.
    f.state
        .edit_config_file(|text| lemma_config::remove_key(text, "editor", "wrap"))
        .unwrap();
    assert!(f.state.config.editor.wrap);
    assert!(
        std::fs::read_to_string(&target)
            .unwrap()
            .starts_with("# my settings\n[editor]\n")
    );

    // An invalid result is refused and nothing is written.
    let before = std::fs::read_to_string(&target).unwrap();
    let e = f
        .state
        .edit_config_file(|text| Ok(format!("{text}[pdf2]\nx = 1\n")))
        .unwrap_err();
    assert!(e.contains("pdf2"), "{e}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
    let e = f
        .state
        .edit_config_file(|_| Err("refused".into()))
        .unwrap_err();
    assert_eq!(e, "refused");

    // A missing file is created; /dev/null is never written.
    let fresh = f.dir.join("fresh/config.toml");
    f.state
        .set_settings_files(Some(SettingsFiles::next_to(fresh.clone())));
    f.state
        .edit_config_file(|t| {
            lemma_config::set_value(t, "outline", "follow_cursor", ConfigValue::Bool(false))
        })
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&fresh).unwrap(),
        "[outline]\nfollow_cursor = false\n"
    );
    assert!(!f.state.config.outline.follow_cursor);
    f.state
        .set_settings_files(Some(SettingsFiles::next_to("/dev/null".into())));
    let e = f
        .state
        .edit_config_file(|t| lemma_config::set_value(t, "editor", "vim", ConfigValue::Bool(false)))
        .unwrap_err();
    assert!(e.contains("not a file"), "{e}");
}

fn stubs_wired() {
    let f = fixture("stubs", &[("main.tex", DOC)]);
    let editor = f.open("main.tex");
    editor.view().grab_focus();
    // Every M3 action runs (the work packages filled the stubs: dialogs, popovers, the Search
    // page, toasts where nothing is under the cursor) and none changes the text.
    for action in [
        "win.command-palette",
        "win.quick-open",
        "win.shortcuts",
        "win.preferences",
        "win.find-references",
        "win.rename-label",
        "win.jump-pair",
        "win.history",
        "win.word-count",
        "win.goto-definition",
        "win.goto-back",
        "win.goto-forward",
        "win.show-hover",
        "win.project-search",
    ] {
        f.activate(action);
    }
    common::pump_for(Duration::from_millis(30));
    assert_eq!(editor.document().text(), DOC);
    // Detaching the PDF (WP3.4) moves it into a window of its own; again brings it back.
    let detached = || {
        let state = f.state.window.lookup_action("pdf-detach").unwrap().state();
        state.and_then(|s| s.get::<bool>())
    };
    f.activate("win.pdf-detach");
    assert_eq!(detached(), Some(true));
    assert!(lemma_app::pdf::detach::is_detached(&f.state));
    f.activate("win.pdf-detach");
    assert_eq!(detached(), Some(false));
    assert!(!lemma_app::pdf::detach::is_detached(&f.state));
    // The session stubs: restore resolves.
    block_on(lemma_app::session::restore(&f.state)).unwrap();
    lemma_app::session::save(&f.state);
}

// ----- real key events -----

mod real_keys {
    //! The accelerators and keys of M3 on real key events (a private Broadway daemon, see
    //! `tests/broadway_input`): they keep clear of Vim and the M2 key layer.

    use super::*;
    use broadway_input::{ALT, Browser, CONTROL, SHIFT};

    /// Prints a progress line with the time (the child's stdout is shown when it fails).
    macro_rules! step {
        ($($arg:tt)*) => {
            println!(
                "child {}: {}",
                glib::DateTime::now_local()
                    .and_then(|t| t.format("%H:%M:%S.%f"))
                    .map(|t| t.to_string())
                    .unwrap_or_default(),
                format!($($arg)*)
            )
        };
    }

    pub fn parent() {
        broadway_input::run_child("m3_real_keys_child", 31);
    }

    /// The window actions activated, in order.
    type Activated = Rc<RefCell<Vec<String>>>;

    pub fn child() {
        let long = DOC.replace(
            "\\end{document}\n",
            &format!("{}\\end{{document}}\n", "filler line\n".repeat(150)),
        );
        let f = fixture_with(
            "real-keys",
            &[("main.tex", long.as_str()), ("chapters/a.tex", CHAPTER)],
            |c| c.editor.vim = true,
        );
        step!("fixture");
        let editor = f.open("main.tex");
        register_test_resolvers(&f, &editor);
        app::set_accels(&f.state.app, &f.state.config.keys);
        let activated: Activated = Rc::default();
        for name in [
            "command-palette",
            "quick-open",
            "project-search",
            "shortcuts",
            "preferences",
            "pdf-search",
            "goto-definition",
            "find-references",
            "rename-label",
            "jump-pair",
            "goto-back",
            "goto-forward",
            "show-hover",
            "agent-inline-edit",
            "problem-next",
            "problem-prev",
            "toggle-comment",
            "bold",
            "italic",
            "find",
            "find-replace",
            "find-next",
            "find-prev",
            "goto-line",
            "new-file",
            "save-as",
        ] {
            let log = activated.clone();
            let action = f.state.window.lookup_action(name).unwrap();
            let action = action.downcast::<gio::SimpleAction>().unwrap();
            action.connect_activate(move |_, _| log.borrow_mut().push(name.to_owned()));
        }
        // Which keys reach the editor's key layer (and so Vim).
        let reached: Rc<RefCell<Vec<(gdk::Key, gdk::ModifierType)>>> = Rc::default();
        let log = reached.clone();
        keys::register(editor.view(), i32::MAX, move |event: &KeyEvent, _| {
            log.borrow_mut().push((event.keyval, event.state));
            glib::Propagation::Proceed
        })
        .unwrap();
        let view = editor.view().clone();
        let focus_view = || {
            f.state.sidebar.split.set_show_sidebar(false);
            view.grab_focus();
            common::pump_until(TIMEOUT, || view.has_focus());
        };
        step!("window up");
        common::pump_until(TIMEOUT, || f.state.window.is_active());
        step!("window active");
        focus_view();
        step!("view focused");
        // Frames at full speed: the PDF view needs layout.
        let mut browser = Browser::connect_drawing();
        browser.settle = Duration::from_millis(30);
        let take = |log: &Activated| std::mem::take(&mut *log.borrow_mut());

        // Accelerators in Vim normal mode: each runs its action, Vim never sees the key.
        for (key, mods, action) in [
            (gdk::Key::p, CONTROL, "quick-open"),
            (gdk::Key::P, CONTROL | SHIFT, "command-palette"),
            // Broadway's keymap consumes no modifier: a keyboard that types `?` and `%` with
            // Shift gives these without it, as GDK does on Wayland.
            (gdk::Key::question, CONTROL, "shortcuts"),
            (gdk::Key::comma, CONTROL, "preferences"),
            (gdk::Key::F12, 0, "goto-definition"),
            (gdk::Key::F12, SHIFT, "find-references"),
            (gdk::Key::F2, 0, "rename-label"),
            (gdk::Key::F4, 0, "problem-next"),
            (gdk::Key::F4, SHIFT, "problem-prev"),
            (gdk::Key::percent, CONTROL, "jump-pair"),
            (gdk::Key::Right, ALT, "goto-forward"),
            (gdk::Key::Left, ALT, "goto-back"),
            (gdk::Key::k, ALT, "show-hover"),
            (gdk::Key::k, CONTROL, "agent-inline-edit"),
            (gdk::Key::F, CONTROL | SHIFT, "project-search"),
            // No Vim key: Save As (a scripted window shows no file dialog).
            (gdk::Key::S, CONTROL | SHIFT, "save-as"),
        ] {
            focus_view();
            hover::hide(&view);
            reached.borrow_mut().clear();
            step!("{key:?} {mods} for {action}");
            browser.key(key, mods);
            common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
            assert_eq!(take(&activated), [action], "{key:?} {mods}");
            assert!(
                reached.borrow().iter().all(|(k, _)| *k != key),
                "{action}'s key reached the editor"
            );
            assert_eq!(
                editor.vim_status().unwrap().mode,
                VimMode::Normal,
                "{action}"
            );
            if action == "agent-inline-edit" {
                lemma_app::agent::inline::cancel(&f.state);
            }
            // The palette, quick open, the shortcuts window and Preferences are dialogs (WP3.5).
            if let Some(dialog) = f.state.window.visible_dialog() {
                dialog.force_close();
            }
        }
        assert_eq!(editor.document().text(), long, "no key was typed");

        step!("Ctrl+F in the editor");
        // Ctrl+F in the editor is Vim's (page down): win.pdf-search is not run.
        focus_view();
        reached.borrow_mut().clear();
        browser.key(gdk::Key::f, CONTROL);
        common::pump_until(TIMEOUT, || {
            reached
                .borrow()
                .iter()
                .any(|(k, s)| *k == gdk::Key::f && s.contains(gdk::ModifierType::CONTROL_MASK))
        });
        common::pump_for(Duration::from_millis(50));
        assert!(take(&activated).is_empty(), "Ctrl+F ran an action");
        // So are Ctrl+H (left) and F3: the find bar's keys are off while Vim is on; Ctrl+G (file
        // info) too, Go to Line being off; and Ctrl+N (next line), which the key layer gives to
        // Vim before New File's accelerator.
        for (key, mods) in [
            (gdk::Key::h, CONTROL),
            (gdk::Key::F3, 0),
            (gdk::Key::g, CONTROL),
            (gdk::Key::n, CONTROL),
        ] {
            reached.borrow_mut().clear();
            browser.key(key, mods);
            common::pump_until(TIMEOUT, || reached.borrow().iter().any(|(k, _)| *k == key));
            common::pump_for(Duration::from_millis(50));
            assert!(take(&activated).is_empty(), "{key:?} ran an action");
        }
        assert_eq!(editor.document().text(), long, "no key was typed");

        step!("K, gd, Ctrl+O");
        // `K` and `gd` in normal mode: the [vim.normal] bindings.
        let label = offset_of(&editor, "eq:b", 1);
        set_cursor(&editor, label);
        hover::register(&view, 1, |ctx| Some(HoverContent::text(ctx.item()?.1))).unwrap();
        browser.key(gdk::Key::K, SHIFT);
        common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
        assert_eq!(take(&activated), ["show-hover"]);
        common::pump_until(TIMEOUT, || hover::is_shown(&view));
        browser.text("gd");
        common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
        assert_eq!(take(&activated), ["goto-definition"]);
        let label_line = CHAPTER.find("\\label{sec:a}").unwrap();
        wait_cursor(&f, "chapters/a.tex", label_line);
        // Ctrl+O there goes back (the jump list has an entry).
        let chapter = f.state.active_editor().unwrap();
        common::pump_until(TIMEOUT, || chapter.view().has_focus());
        browser.key(gdk::Key::o, CONTROL);
        wait_cursor(&f, "main.tex", label);
        assert_eq!(editor.document().text(), long);

        step!("Ctrl+B, Ctrl+I and Ctrl+/ with Vim on");
        // With Vim on, Ctrl+B and Ctrl+I are Vim's (page up, jump forward): Bold and Italic are
        // disabled, so the keys reach the editor.
        focus_view();
        let ctrl = |key: gdk::Key| {
            move |(k, s): &(gdk::Key, gdk::ModifierType)| {
                *k == key && s.contains(gdk::ModifierType::CONTROL_MASK)
            }
        };
        for key in [gdk::Key::b, gdk::Key::i] {
            reached.borrow_mut().clear();
            browser.key(key, CONTROL);
            common::pump_until(TIMEOUT, || reached.borrow().iter().any(ctrl(key)));
            common::pump_for(Duration::from_millis(50));
            assert!(take(&activated).is_empty(), "Ctrl+{key:?} ran an action");
        }
        assert_eq!(
            editor.document().text(),
            long,
            "Ctrl+B and Ctrl+I typed nothing"
        );
        // Ctrl+/ is no Vim key: it toggles the comment in Vim mode too, as one undo step.
        set_cursor(&editor, label);
        browser.key(gdk::Key::slash, CONTROL);
        common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
        assert_eq!(take(&activated), ["toggle-comment"]);
        assert_eq!(editor.vim_status().unwrap().mode, VimMode::Normal);
        assert_eq!(
            editor.document().text(),
            long.replacen("See \\cref", "% See \\cref", 1)
        );
        editor.buffer().undo();
        assert_eq!(editor.document().text(), long);

        step!("Ctrl+B and Ctrl+I with Vim off");
        // With Vim off they are Bold and Italic. (On a filler line: on the `\cref` line, which
        // does not wrap, GTK warns that it snapshots the editor's overlay scrollbar before
        // allocating it when the edit comes from an accelerator, a frame-ordering quirk of its
        // own; typing there, or running `editing::style_in` directly, does not.)
        f.state.set_vim_enabled(false);
        focus_view();
        set_cursor(&editor, offset_of(&editor, "filler line", 0));
        for (key, action, command) in [
            (gdk::Key::b, "bold", "\\textbf{"),
            (gdk::Key::i, "italic", "\\textit{"),
        ] {
            reached.borrow_mut().clear();
            browser.key(key, CONTROL);
            common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
            assert_eq!(take(&activated), [action]);
            assert!(
                !reached.borrow().iter().any(ctrl(key)),
                "{action}'s key reached the editor"
            );
            assert!(editor.document().text().contains(command), "{action}");
        }
        // Each is one undo step; the find bar's steps below count on the text as it was.
        editor.buffer().undo();
        editor.buffer().undo();
        assert_eq!(editor.document().text(), long);

        step!("Ctrl+B, Ctrl+I and Ctrl+/ in the agent's prompt");
        // In another text field the keys are the field's: they do not change the document out
        // of sight, and Ctrl+/ is GtkTextView's Select All again.
        let text = editor.document().text();
        let prompt = lemma_app::agent::panel::get(&f.state)
            .expect("the agent panel")
            .prompt_view();
        f.state.agent.split.set_show_sidebar(true);
        prompt.buffer().set_text("Shorter");
        common::pump_until(TIMEOUT, || prompt.is_mapped());
        prompt.grab_focus();
        common::pump_until(TIMEOUT, || prompt.has_focus());
        for key in [gdk::Key::b, gdk::Key::i, gdk::Key::slash] {
            browser.key(key, CONTROL);
        }
        common::pump_until(TIMEOUT, || prompt.buffer().has_selection());
        common::pump_for(Duration::from_millis(50));
        assert!(take(&activated).is_empty(), "a command ran in the prompt");
        assert_eq!(editor.document().text(), text);
        let buffer = prompt.buffer();
        assert_eq!(
            buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
            "Shorter"
        );
        buffer.set_text("");
        f.state.agent.split.set_show_sidebar(false);

        step!("Ctrl+G and Ctrl+N with Vim off");
        // Go to Line (quick open with `:`) and New File (no file dialog in a scripted window).
        for (key, action) in [(gdk::Key::g, "goto-line"), (gdk::Key::n, "new-file")] {
            focus_view();
            reached.borrow_mut().clear();
            browser.key(key, CONTROL);
            common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
            assert_eq!(take(&activated), [action]);
            assert!(
                !reached.borrow().iter().any(ctrl(key)),
                "{action}'s key reached the editor"
            );
            if let Some(dialog) = f.state.window.visible_dialog() {
                dialog.force_close();
            }
        }

        step!("Ctrl+F in the PDF");
        // With the PDF focused, Ctrl+F searches it.
        let pdf_file = f.dir.join("main.pdf");
        std::fs::copy(common::fixtures().join("proj/main.pdf"), &pdf_file).unwrap();
        let pdf = f.state.pdf.get().unwrap();
        f.state.pdf_pane.set_visible(true);
        pdf.open(&pdf_file);
        common::pump_until(TIMEOUT, || {
            pdf.pdf().is_some() && pdf.view().is_mapped() && pdf.view().height() > 0
        });
        pdf.view().grab_focus();
        common::pump_until(TIMEOUT, || pdf.view().has_focus());
        browser.key(gdk::Key::f, CONTROL);
        common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
        assert_eq!(take(&activated), ["pdf-search"]);
        // The bar opens (and takes the focus) once the key is handled.
        let pdf_search_open =
            || lemma_app::pdf::search::status(&f.state).is_some_and(|status| status.open);
        common::pump_until(TIMEOUT, pdf_search_open);
        // In its entry Ctrl+G is the next match, not Go to Line.
        let pdf_entry = lemma_app::pdf::search::entry(&f.state).unwrap();
        common::pump_until(TIMEOUT, || {
            pdf_entry
                .state_flags()
                .contains(gtk::StateFlags::FOCUS_WITHIN)
        });
        browser.text("sheaf");
        let pdf_status = || lemma_app::pdf::search::status(&f.state).unwrap();
        common::pump_until(TIMEOUT, || {
            let status = pdf_status();
            status.done && status.total == 4 && status.current == Some(1)
        });
        browser.key(gdk::Key::g, CONTROL);
        common::pump_until(TIMEOUT, || pdf_status().current == Some(2));
        assert!(take(&activated).is_empty(), "Ctrl+G ran an action");
        lemma_app::pdf::search::close(&f.state);

        step!("the find bar with Vim off");
        f.state.set_vim_enabled(false);
        // Ctrl+F in the PDF is still the PDF's search (`win.find` shares the key, but is off).
        pdf.view().grab_focus();
        common::pump_until(TIMEOUT, || pdf.view().has_focus());
        browser.key(gdk::Key::f, CONTROL);
        common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
        assert_eq!(take(&activated), ["pdf-search"]);
        common::pump_until(TIMEOUT, pdf_search_open);
        lemma_app::pdf::search::close(&f.state);

        step!("Ctrl+F in the editor, Vim off");
        // In the editor it opens the find bar with the focus in its entry.
        let find = lemma_app::find_bar::bar(&f.state).unwrap();
        let focused = |w: &gtk::Widget| w.state_flags().contains(gtk::StateFlags::FOCUS_WITHIN);
        focus_view();
        set_cursor(&editor, 0);
        browser.key(gdk::Key::f, CONTROL);
        common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
        assert_eq!(take(&activated), ["find"]);
        common::pump_until(TIMEOUT, || focused(find.entry().upcast_ref()));
        browser.text("filler");
        common::pump_until(TIMEOUT, || {
            let status = find.status();
            status.total == Some(150) && status.current == Some(1)
        });

        step!("Enter, Shift+Enter, F3, Shift+F3");
        // Enter and Shift+Enter in the entry, F3 and Shift+F3 (actions) go on, wrapping around.
        browser.key(gdk::Key::Return, 0);
        common::pump_until(TIMEOUT, || find.status().current == Some(2));
        browser.key(gdk::Key::Return, SHIFT);
        common::pump_until(TIMEOUT, || find.status().current == Some(1));
        browser.key(gdk::Key::F3, SHIFT);
        common::pump_until(TIMEOUT, || find.status().current == Some(150));
        assert_eq!(take(&activated), ["find-prev"]);
        browser.key(gdk::Key::F3, 0);
        common::pump_until(TIMEOUT, || find.status().current == Some(1));
        assert_eq!(take(&activated), ["find-next"]);
        // Alt+C, Alt+W and Alt+R are the bar's toggles.
        browser.key(gdk::Key::c, ALT);
        common::pump_until(TIMEOUT, || find.options() == (true, false, false));
        browser.key(gdk::Key::c, ALT);
        common::pump_until(TIMEOUT, || find.options() == (false, false, false));

        step!("Escape, Ctrl+H");
        // Escape closes the bar and gives the focus back to the editor.
        browser.key(gdk::Key::Escape, 0);
        common::pump_until(TIMEOUT, || !find.status().open && view.has_focus());
        // Ctrl+H opens it with the replace row, the focus in the replace entry (the query is
        // kept); Escape there closes it too.
        browser.key(gdk::Key::h, CONTROL);
        common::pump_until(TIMEOUT, || !activated.borrow().is_empty());
        assert_eq!(take(&activated), ["find-replace"]);
        common::pump_until(TIMEOUT, || focused(find.replace_entry().upcast_ref()));
        assert!(find.status().replace_shown);
        browser.key(gdk::Key::Escape, 0);
        common::pump_until(TIMEOUT, || !find.status().open && view.has_focus());

        step!("Ctrl+H on the Search page");
        // On the Search page Ctrl+H is the page's own Replace toggle.
        let panel = lemma_app::search_panel::ensure(&f.state);
        f.state.sidebar.show_page(PAGE_SEARCH);
        panel.query_entry().grab_focus();
        common::pump_until(TIMEOUT, || focused(panel.query_entry().upcast_ref()));
        browser.key(gdk::Key::h, CONTROL);
        common::pump_until(TIMEOUT, || focused(panel.replace_entry().upcast_ref()));
        assert!(take(&activated).is_empty(), "Ctrl+H ran an action");
        assert!(!find.status().open);
        assert_eq!(editor.document().text(), long, "no key was typed");
    }
}

mod shell_m2 {
    //! The M2 shell hooks (WP2.0): the agent controller, the key layer, editor menus, live settings,
    //! `saver::connect_saved`, "Ask agent to fix", notifications, root changes, and the two M1
    //! review leftovers (a stale closed document read again on open; Overwrite offered by a build
    //! whose save was refused).
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_shell_m2`.

    use super::common;

    use common::Canonical as _;

    use adw::prelude::*;
    use gtk::gdk;
    use lemma_agent::{AgentEvent, EditorRequest, PromptBlock, StopReason, ToolReply};
    use lemma_app::agent::{AgentState, PromptOrigin, SentPrompt};
    use lemma_app::build_ui::Reason;
    use lemma_app::diagnostics_panel::Problem;
    use lemma_app::editor::keys::{self, KeyEvent};
    use lemma_app::editor::{Editor, VimMode};
    use lemma_app::review_ui::{self, Decision};
    use lemma_app::saver::{self, SaveError};
    use lemma_app::settings::{self, ConfigFile, SettingsFiles};
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_app::{agent_edits, testmode};
    use lemma_config::Config;
    use lemma_core::{DiagSource, ProjectRoot, Severity};
    use std::cell::RefCell;
    use std::future::Future;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Duration;

    pub(super) const TESTS: &[common::Test] = &[
        (
            "agent_controller_state_turns_and_callbacks",
            agent_controller,
        ),
        ("key_layer_runs_handlers_by_priority", key_layer),
        ("editor_context_menu_sections", editor_menus),
        ("after_first_frame_runs_once", after_first_frame),
        ("config_reload_applies_and_notifies", config_reload),
        ("settings_files_are_watched_and_debounced", settings_watcher),
        ("saves_are_announced", saves_are_announced),
        ("problems_ask_agent_to_fix", ask_agent_to_fix),
        ("notifications_and_focus", notifications_and_focus),
        ("root_changes_are_announced", root_changes),
        ("tool_calls_for_file_tools_reply_once", tool_dispatch),
        ("helper_binaries_next_to_the_executable", sibling_binaries),
        ("agent_scenario_option", agent_scenario_option),
        (
            "regress_open_reads_a_stale_closed_document_again",
            stale_closed_document_reloads,
        ),
        (
            "regress_open_keeps_a_closed_document_with_pending_hunks",
            stale_closed_document_with_hunks,
        ),
        (
            "regress_build_offers_overwrite_when_its_save_is_refused",
            build_offers_overwrite,
        ),
    ];

    const TIMEOUT: Duration = Duration::from_secs(20);

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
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
        configure(&mut config);
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let state = WindowState::new(&common::application(), Rc::new(config), None, ws, true);
        state.window.set_default_size(900, 700);
        state.pdf_pane.set_visible(false);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        Fixture { state, dir }
    }

    impl Fixture {
        fn open(&self, file: &str) -> Rc<Editor> {
            block_on(self.state.open_file(&self.dir.join(file))).expect("open")
        }

        fn path(&self, file: &str) -> PathBuf {
            self.dir.join(file)
        }

        fn disk(&self, file: &str) -> String {
            std::fs::read_to_string(self.path(file)).unwrap()
        }

        fn agent(&self, call: u64, req: EditorRequest) -> ToolReply {
            block_on(agent_edits::apply(&self.state.workspace, call, req))
        }

        fn edit(&self, file: &str, old: &str, new: &str) {
            let reply = self.agent(
                1,
                EditorRequest::Edit {
                    path: file.into(),
                    old_string: old.into(),
                    new_string: new.into(),
                    replace_all: false,
                },
            );
            assert!(!reply.is_error, "edit failed: {reply:?}");
        }

        /// Writes `text` to `file` as another program would, dated in the future (GtkSourceView
        /// compares modification times in whole seconds).
        fn external_write(&self, file: &str, text: &str) {
            std::fs::write(self.path(file), text).unwrap();
            std::fs::File::options()
                .write(true)
                .open(self.path(file))
                .unwrap()
                .set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
                .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.state.window.destroy();
            common::pump_for(Duration::from_millis(20));
        }
    }

    fn descendants(widget: &impl IsA<gtk::Widget>) -> Vec<gtk::Widget> {
        let mut out = Vec::new();
        let mut child = widget.first_child();
        while let Some(c) = child {
            out.extend(descendants(&c));
            child = c.next_sibling();
            out.push(c);
        }
        out
    }

    fn toast_buttons(state: &WindowState) -> Vec<gtk::Button> {
        descendants(&state.toasts)
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Button>().ok())
            .filter(|b| b.label().is_some_and(|l| l.contains("Overwrite")))
            .collect()
    }

    // ----- the agent controller -----

    fn agent_controller() {
        let f = fixture("agent-controller", &[("main.tex", "x\n")]);
        let agent = f.state.agent_controller().expect("installed").clone();
        assert_eq!(agent.state(), AgentState::Stopped);
        assert_eq!(agent.turn_id(), 0);
        assert!(!agent.is_running());

        let events: Rc<RefCell<Vec<AgentEvent>>> = Rc::default();
        let states: Rc<RefCell<Vec<AgentState>>> = Rc::default();
        let prompts: Rc<RefCell<Vec<SentPrompt>>> = Rc::default();
        let sink = events.clone();
        let event_id = agent.connect_event(move |e| sink.borrow_mut().push(e.clone()));
        let sink = states.clone();
        agent.connect_state_changed(move |s| sink.borrow_mut().push(s.clone()));
        let sink = prompts.clone();
        agent.connect_prompt(move |p| sink.borrow_mut().push(p.clone()));

        agent.set_state(AgentState::Starting);
        agent.set_state(AgentState::Starting);
        agent.set_state(AgentState::Idle);
        let turn = agent.begin_turn();
        assert_eq!((turn, agent.turn_id()), (1, 1));
        agent.set_state(AgentState::Running { turn });
        assert!(agent.is_running());
        let sent = SentPrompt {
            turn,
            origin: PromptOrigin::Inline {
                path: f.path("main.tex"),
                range: 0..1,
            },
            blocks: vec![PromptBlock::Text("tighten this".into())],
        };
        agent.emit_prompt(&sent);
        for chunk in ["a", "b", "c"] {
            agent.emit_event(&AgentEvent::MessageChunk(chunk.into()));
        }
        agent.emit_event(&AgentEvent::Usage {
            used: 10,
            size: 200,
        });
        agent.emit_event(&AgentEvent::TurnEnded(StopReason::EndTurn));
        agent.set_state(AgentState::Idle);
        assert_eq!(agent.turn_id(), 1, "the last turn after it ended");

        assert_eq!(
            *states.borrow(),
            [
                AgentState::Starting,
                AgentState::Idle,
                AgentState::Running { turn: 1 },
                AgentState::Idle
            ],
            "only changes are announced"
        );
        assert_eq!(*prompts.borrow(), [sent]);
        let seen = events.borrow().clone();
        assert_eq!(seen.len(), 5);
        assert_eq!(
            seen[..3],
            [
                AgentEvent::MessageChunk("a".into()),
                AgentEvent::MessageChunk("b".into()),
                AgentEvent::MessageChunk("c".into())
            ]
        );
        agent.disconnect(event_id);
        agent.emit_event(&AgentEvent::Notice("after".into()));
        assert_eq!(events.borrow().len(), 5, "disconnected");
        assert_eq!(agent.begin_turn(), 2);

        agent.set_scenario(Some(f.path("basic.json")));
        assert_eq!(agent.scenario(), Some(f.path("basic.json")));

        // The window going stops the agent.
        agent.set_state(AgentState::Idle);
        f.state.window.destroy();
        common::pump_for(Duration::from_millis(20));
        assert_eq!(agent.state(), AgentState::Stopped);
    }

    // ----- the key layer -----

    fn key_layer() {
        let f = fixture("key-layer", &[("main.tex", "x\n")]);
        let editor = f.open("main.tex");
        let view = editor.view();
        // The registry's own mechanics, without the handlers completion (WP2.9a), the typing
        // helpers (WP2.9b), the M3 hover and goto registries (WP3.0) and the `%` of delimiter
        // pairs (WP3.9) register.
        lemma_app::editor::completion::detach(&f.state, &editor);
        lemma_app::editor::typing::detach(&f.state, &editor);
        lemma_app::editor::hover::detach(&f.state, &editor);
        lemma_app::editor::goto::detach(&f.state, &editor);
        lemma_app::editor::pairs::detach(&f.state, &editor);
        let layer = view
            .key_layer()
            .expect("Editor::new installs the key layer");
        assert!(layer.is_empty());
        let host = editor.widget().clone().upcast::<gtk::Widget>();
        let controllers = host.observe_controllers();
        let installed = (0..controllers.n_items())
            .filter_map(|i| controllers.item(i))
            .filter_map(|o| o.downcast::<gtk::EventControllerKey>().ok())
            .any(|c| {
                c.name().as_deref() == Some("lemma-key-layer")
                    && c.propagation_phase() == gtk::PropagationPhase::Capture
            });
        assert!(installed, "a capture-phase controller on the view's parent");

        type Log = Rc<RefCell<Vec<(&'static str, VimMode, bool)>>>;
        let log: Log = Rc::default();
        let handler = |name: &'static str, stop: bool| {
            let log = log.clone();
            move |event: &KeyEvent, mode: VimMode| {
                log.borrow_mut().push((name, mode, event.vim));
                if stop && event.keyval == gdk::Key::Tab {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        };
        keys::register(view, keys::PRIORITY_VIM_BINDINGS, handler("vim", false)).unwrap();
        let typing = keys::register(view, keys::PRIORITY_TYPING, handler("typing", false)).unwrap();
        keys::register(view, keys::PRIORITY_SNIPPETS, handler("snippets", true)).unwrap();
        keys::register(view, keys::PRIORITY_TYPING, handler("typing-2", false)).unwrap();
        assert_eq!(layer.len(), 4);

        let event = keys::event_for(&editor, gdk::Key::a, gdk::ModifierType::empty());
        assert!(!event.vim);
        assert_eq!(keys::dispatch(view, &event), glib::Propagation::Proceed);
        assert_eq!(
            *log.borrow(),
            [
                ("snippets", VimMode::Insert, false),
                ("typing", VimMode::Insert, false),
                ("typing-2", VimMode::Insert, false),
                ("vim", VimMode::Insert, false)
            ],
            "highest priority first, equal priorities in order; plain editing reports Insert"
        );
        log.borrow_mut().clear();
        let tab = keys::event_for(&editor, gdk::Key::Tab, gdk::ModifierType::empty());
        assert_eq!(keys::dispatch(view, &tab), glib::Propagation::Stop);
        assert_eq!(log.borrow().len(), 1, "Stop ends the dispatch");

        keys::unregister(view, typing);
        assert_eq!(layer.len(), 3);
        f.state.set_vim_enabled(true);
        log.borrow_mut().clear();
        let event = keys::event_for(&editor, gdk::Key::a, gdk::ModifierType::empty());
        assert!(event.vim);
        keys::dispatch(view, &event);
        assert_eq!(log.borrow()[0], ("snippets", VimMode::Normal, true));

        // Closing the tab takes the layer with it, without warnings.
        let before = common::logged_problems();
        f.state.close_editor(&editor, true);
        drop(editor);
        common::pump_for(Duration::from_millis(50));
        common::assert_no_new_problems(before);
    }

    fn editor_menus() {
        // Without spell checking: its own section comes with the first frame, where there is a
        // dictionary (the test puts a stand-in for it below).
        let f = fixture_with("editor-menus", &[("main.tex", "x\n")], |c| {
            c.spell.enabled = false;
        });
        // WP2.5's quick actions already fill the section (a "Claude" submenu).
        let before = f.state.editor_menu.n_items();
        f.state
            .editor_menu
            .append(Some("Quick Thing"), Some("win.quick-thing"));
        let editor = f.open("main.tex");
        let model = editor.view().extra_menu().expect("an extra menu");
        assert_eq!(
            model.downcast_ref::<gio::Menu>(),
            Some(editor.extra_menu()),
            "the editor's model is the view's"
        );
        // Show in PDF first, then the window's section.
        assert_eq!(
            editor.extra_menu().n_items(),
            2,
            "Show in PDF and the window's section"
        );
        let section = |i| {
            editor
                .extra_menu()
                .item_link(i, gio::MENU_LINK_SECTION)
                .expect("a section")
        };
        let action = section(0)
            .item_attribute_value(0, gio::MENU_ATTRIBUTE_ACTION, None)
            .and_then(|v| v.get::<String>());
        assert_eq!(action.as_deref(), Some("win.sync-forward"));
        assert_eq!(section(1).n_items(), before + 1);
        // Spell checking inserts its section first.
        let spelling = gio::Menu::new();
        spelling.append(Some("Add to Dictionary"), Some("spelling.add"));
        editor.extra_menu().insert_section(0, None, &spelling);
        assert_eq!(editor.extra_menu().n_items(), 3);

        for (section, item) in [
            (&f.state.header.menu_files, "win.new-file"),
            (&f.state.header.menu_view, "win.toggle-vim"),
        ] {
            let action = section
                .item_attribute_value(0, gio::MENU_ATTRIBUTE_ACTION, None)
                .and_then(|v| v.get::<String>());
            assert_eq!(action.as_deref(), Some(item));
        }
        assert_eq!(f.state.header.menu.n_items(), 4, "files, go, view, app");
    }

    fn after_first_frame() {
        let f = fixture("first-frame", &[("main.tex", "x\n"), ("b.tex", "y\n")]);
        let editor = f.open("main.tex");
        let runs = Rc::new(std::cell::Cell::new(0));
        let count = runs.clone();
        editor.after_first_frame(move |_| count.set(count.get() + 1));
        common::pump_until(TIMEOUT, || runs.get() == 1);
        common::pump_for(Duration::from_millis(100));
        assert_eq!(runs.get(), 1, "once");

        // An editor that is not on screen yet runs it once it is.
        let b = f.open("b.tex");
        f.state.select_editor(&editor);
        common::pump_for(Duration::from_millis(50));
        let count = runs.clone();
        b.after_first_frame(move |_| count.set(count.get() + 10));
        if !b.view().is_mapped() {
            common::pump_for(Duration::from_millis(100));
            assert_eq!(runs.get(), 1, "not before it is shown");
            f.state.select_editor(&b);
        }
        common::pump_until(TIMEOUT, || runs.get() == 11);
    }

    // ----- live settings -----

    fn config_reload() {
        let f = fixture(
            "config-reload",
            &[("main.tex", "\\begin{mathpar}\nx\n\\end{mathpar}\n")],
        );
        let editor = f.open("main.tex");
        let app = f.state.app.clone();
        lemma_app::app::set_accels(&app, &f.state.config.keys);
        let changes: Rc<RefCell<Vec<ConfigFile>>> = Rc::default();
        let sink = changes.clone();
        f.state.connect_config_changed(move |state, file| {
            assert!(Rc::strong_count(state) > 0);
            sink.borrow_mut().push(file);
        });

        let mut next = (*f.state.config.get()).clone();
        next.keys
            .bindings
            .insert("win.build".into(), "<Control>b".into());
        next.keys
            .bindings
            .insert("win.review-accept".into(), String::new());
        next.editor.wrap = false;
        next.editor.math_envs = vec!["mathpar".into()];
        next.editor.font = "Monospace 13".into();
        next.typing.autopair = false;
        f.state.set_config(Rc::new(next.clone()));
        assert_eq!(*changes.borrow(), [ConfigFile::Config]);
        assert!(
            !f.state.config.typing.autopair,
            "state.config reads the new values"
        );
        assert!(!f.state.config.editor.wrap);
        assert_eq!(app.accels_for_action("win.build"), ["<Control>b"]);
        assert!(app.accels_for_action("win.review-accept").is_empty());
        assert_eq!(editor.view().wrap_mode(), gtk::WrapMode::None);
        let doc = editor.document();
        assert!(doc.scan_config().math_envs.iter().any(|e| e == "mathpar"));
        let inside = doc.buffer().unwrap().iter_at_line(1).unwrap();
        assert!(
            doc.context_at(&inside).is_math(),
            "the new rules apply at once"
        );

        // The same configuration again changes nothing.
        f.state.set_config(Rc::new(next.clone()));
        assert_eq!(changes.borrow().len(), 1);

        // Removing the overrides brings back the defaults.
        let mut back = next;
        back.keys.bindings.clear();
        back.editor.wrap = true;
        f.state.set_config(Rc::new(back));
        assert_eq!(app.accels_for_action("win.build"), ["F5"]);
        assert_eq!(app.accels_for_action("win.review-accept"), ["<Alt>y"]);
        assert_eq!(editor.view().wrap_mode(), gtk::WrapMode::WordChar);

        // Snippets and prompts.
        assert_eq!(f.state.prompts().len(), 6, "the defaults");
        let defaults = f.state.snippets().len();
        let user = lemma_snippets::SnippetSet::from_toml(
            "[[snippet]]\ntrigger = \"zz\"\nbody = 'zeta'\nauto = true\n",
        )
        .unwrap();
        f.state
            .set_snippets(Rc::new(lemma_snippets::SnippetSet::merged(
                lemma_snippets::SnippetSet::defaults(),
                user,
            )));
        assert_eq!(f.state.snippets().len(), defaults + 1);
        let mut prompts = lemma_config::default_prompts();
        prompts.truncate(2);
        f.state.set_prompts(Rc::new(prompts.clone()));
        f.state.set_prompts(Rc::new(prompts));
        assert_eq!(f.state.prompts().len(), 2);
        assert_eq!(
            *changes.borrow(),
            [
                ConfigFile::Config,
                ConfigFile::Config,
                ConfigFile::Snippets,
                ConfigFile::Prompts
            ]
        );
        lemma_app::app::set_accels(&app, &Config::default().keys);
    }

    fn settings_watcher() {
        let dir = common::temp_dir("settings-watch");
        let files = SettingsFiles::next_to(dir.join("config.toml"));
        let seen: Rc<RefCell<Vec<ConfigFile>>> = Rc::default();
        let sink = seen.clone();
        let watcher = settings::Watcher::start(&files, move |file| sink.borrow_mut().push(file));
        assert_eq!(watcher.len(), 3);
        common::pump_for(Duration::from_millis(100));

        // Several writes in a row are one reload, 300 ms after the last.
        std::fs::write(&files.config, "[editor]\nvim = false\n").unwrap();
        common::pump_for(Duration::from_millis(100));
        std::fs::write(&files.config, "[editor]\nvim = false\nwrap = false\n").unwrap();
        common::pump_for(Duration::from_millis(100));
        assert!(seen.borrow().is_empty(), "debounced");
        common::pump_until(TIMEOUT, || !seen.borrow().is_empty());
        common::pump_for(Duration::from_millis(400));
        // One reload for the burst (GIO may still report a late change of the same burst).
        assert!(
            seen.borrow().len() <= 2 && seen.borrow().iter().all(|f| *f == ConfigFile::Config),
            "{:?}",
            seen.borrow()
        );
        match block_on(settings::reload(&files, ConfigFile::Config)) {
            Ok(settings::Reloaded::Config(c)) => assert!(!c.editor.vim && !c.editor.wrap),
            _ => panic!("the config reloads"),
        }

        // Replacing a file atomically (as editors do) is a change too.
        seen.borrow_mut().clear();
        let tmp = dir.join(".prompts.toml.tmp");
        std::fs::write(
            &tmp,
            "[[prompt]]\nname = \"Shorten\"\nprompt = \"p {selection}\"\n",
        )
        .unwrap();
        std::fs::rename(&tmp, &files.prompts).unwrap();
        common::pump_until(TIMEOUT, || seen.borrow().contains(&ConfigFile::Prompts));
        match block_on(settings::reload(&files, ConfigFile::Prompts)) {
            Ok(settings::Reloaded::Prompts(p)) => assert_eq!(p.len(), 7),
            _ => panic!("the prompts reload"),
        }

        // Errors keep the previous values (the caller reports them); a deleted file means defaults.
        std::fs::write(&files.snippets, "[[snippet]]\ntrigger = 3\n").unwrap();
        common::pump_until(TIMEOUT, || seen.borrow().contains(&ConfigFile::Snippets));
        let error = block_on(settings::reload(&files, ConfigFile::Snippets))
            .err()
            .expect("an error");
        assert!(error.contains("snippets.toml has errors"), "{error}");
        std::fs::remove_file(&files.config).unwrap();
        match block_on(settings::reload(&files, ConfigFile::Config)) {
            Ok(settings::Reloaded::Config(c)) => assert_eq!(*c, Config::default()),
            _ => panic!("a missing config means defaults"),
        }
        drop(watcher);
        seen.borrow_mut().clear();
        std::fs::write(&files.config, "").unwrap();
        common::pump_for(Duration::from_millis(500));
        assert!(seen.borrow().is_empty(), "a dropped watcher is silent");

        // `/dev/null` (LEMMA_CONFIG in golden tests) is not watched. (Windows has no such file.)
        if !cfg!(windows) {
            let null =
                settings::Watcher::start(&SettingsFiles::next_to("/dev/null".into()), |_| {});
            assert_eq!(null.len(), 2, "only the two missing files next to it");
        }
    }

    // ----- saves, problems, notifications, root -----

    fn saves_are_announced() {
        let f = fixture("saved-hook", &[("main.tex", "x\n")]);
        let editor = f.open("main.tex");
        let saved: Rc<RefCell<Vec<(PathBuf, String)>>> = Rc::default();
        let sink = saved.clone();
        let id = saver::connect_saved(move |path, text| {
            sink.borrow_mut()
                .push((path.to_path_buf(), text.to_owned()));
        });
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.start_iter(), "typed\n");
        block_on(editor.document().save()).unwrap();
        assert_eq!(
            *saved.borrow(),
            [(
                f.path("main.tex").canonical().unwrap(),
                "typed\nx\n".to_owned()
            )]
        );
        // Agent edits to closed documents are saves too.
        std::fs::write(f.path("ch.tex"), "a\n").unwrap();
        f.edit("ch.tex", "a\n", "b\n");
        assert_eq!(saved.borrow().len(), 2);
        assert_eq!(saved.borrow()[1].1, "b\n");
        saver::disconnect_saved(id);
        buffer.insert(&mut buffer.start_iter(), "more\n");
        block_on(editor.document().save()).unwrap();
        assert_eq!(saved.borrow().len(), 2, "disconnected");
    }

    fn ask_agent_to_fix() {
        let f = fixture(
            "ask-agent",
            &[("main.tex", "a\nb\nc\nd\n"), ("ch.tex", "x\ny\n")],
        );
        let build = f.state.build.get().unwrap();
        let path = f.path("main.tex").canonical().unwrap();
        let problem = Problem {
            path: path.clone(),
            line: Some(3),
            severity: Severity::Error,
            message: "Undefined control sequence".into(),
            context: Some("l.3 \\foo".into()),
            source: DiagSource::Tex,
        };
        let closed = Problem {
            path: f.path("ch.tex").canonical().unwrap(),
            line: Some(2),
            ..problem.clone()
        };
        build
            .diagnostics()
            .set(vec![problem.clone(), closed.clone()], &path);
        assert_eq!(
            build.diagnostics().problem_for_agent(0),
            Some(problem.clone())
        );
        assert_eq!(build.diagnostics().problem_for_agent(2), None);

        // The line follows edits made since the build.
        let editor = f.open("main.tex");
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.start_iter(), "new 1\nnew 2\n");
        let moved = build.diagnostics().problem_for_agent(0).unwrap();
        assert_eq!(moved.line, Some(5));
        assert_eq!(moved.message, problem.message);
        // All of them at once, as the agent's tools ask: the open file's line moved, the closed
        // file's as the build reported it.
        assert_eq!(
            build.diagnostics().problems_for_agent(),
            [moved.clone(), closed.clone()]
        );
        assert_eq!(build.diagnostics().problem_for_agent(1), Some(closed));

        // The rows' context action is installed for the list and reaches the agent hook.
        let list = descendants(&build.diagnostics().widget())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::ListView>().ok())
            .expect("the Problems list");
        assert!(
            WidgetExt::activate_action(&list, "problems.ask-agent-fix", Some(&0u32.to_variant()))
                .is_ok(),
            "the action exists"
        );
        build.diagnostics().ask_agent(0);
        build.diagnostics().ask_agent(7);

        // The context menu of a row offers it. (Popping it up is not tested: Broadway has no
        // monitor to place popovers on.)
        let before = common::logged_problems();
        let model = build.diagnostics().context_menu(0).expect("a menu");
        let action = model
            .item_attribute_value(0, gio::MENU_ATTRIBUTE_ACTION, None)
            .and_then(|v| v.get::<String>());
        assert_eq!(action.as_deref(), Some("problems.ask-agent-fix"));
        let target = model
            .item_attribute_value(0, gio::MENU_ATTRIBUTE_TARGET, None)
            .and_then(|v| v.get::<u32>());
        assert_eq!(target, Some(0));
        assert!(build.diagnostics().context_menu(5).is_none());
        common::assert_no_new_problems(before);
    }

    fn notifications_and_focus() {
        let f = fixture("notify", &[("main.tex", "x\n")]);
        let sent: Rc<RefCell<Vec<String>>> = Rc::default();
        // Offscreen runs never notify the desktop.
        f.state
            .send_notification("turn-ended", &gio::Notification::new("Claude finished"));
        let sink = sent.clone();
        f.state.set_notification_hook(Some(Box::new(move |id, _| {
            sink.borrow_mut().push(id.into())
        })));
        f.state
            .send_notification("turn-ended", &gio::Notification::new("Claude finished"));
        assert_eq!(*sent.borrow(), ["turn-ended"]);
        f.state.set_focus_override(Some(false));
        assert!(!f.state.window_focused());
        f.state.set_focus_override(Some(true));
        assert!(f.state.window_focused());
        f.state.set_focus_override(None);
        assert_eq!(f.state.window_focused(), f.state.window.is_active());
        f.state.set_notification_hook(None);
    }

    fn root_changes() {
        let f = fixture("root-a", &[]);
        let other = common::temp_dir("root-b");
        std::fs::write(other.join("doc.tex"), "x\n").unwrap();
        let roots: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
        let sink = roots.clone();
        let id = f.state.connect_root_changed(move |state| {
            sink.borrow_mut()
                .push(state.workspace.root().path().to_path_buf());
        });
        block_on(f.state.open_file(&other.join("doc.tex"))).unwrap();
        assert_eq!(*roots.borrow(), [other.canonical().unwrap()]);
        // Not empty any more: the root stays.
        std::fs::write(f.dir.join("x.tex"), "y\n").unwrap();
        block_on(f.state.open_file(&f.dir.join("x.tex"))).unwrap();
        assert_eq!(roots.borrow().len(), 1);
        f.state.disconnect(id);
    }

    fn tool_dispatch() {
        let f = fixture("tools", &[("main.tex", "alpha\n")]);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let call = lemma_agent::ToolCall {
            call: 4,
            req: EditorRequest::ReadFile {
                path: "main.tex".into(),
                offset: None,
                limit: None,
            },
            reply: tx,
        };
        block_on(lemma_app::agent::tools::handle(f.state.clone(), call));
        let reply = rx
            .try_recv()
            .expect("exactly one reply, sent before the future resolved");
        assert!(!reply.is_error);
        assert!(rx.try_recv().is_err());
        // A reply nobody waits for any more is dropped quietly.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        drop(rx);
        let call = lemma_agent::ToolCall {
            call: 5,
            req: EditorRequest::ListFiles,
            reply: tx,
        };
        block_on(lemma_app::agent::tools::handle(f.state.clone(), call));
        assert_eq!(
            lemma_app::agent::tools::tool_name(&EditorRequest::RenderPage { page: 1 }),
            "render_page"
        );
    }

    fn sibling_binaries() {
        // This test runs from below `target/<profile>/`, where the `lemma` binary is.
        let lemma = testmode::sibling_binary("lemma").expect("lemma next to the test's directory");
        let name = format!("lemma{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(lemma.file_name().unwrap(), name.as_str());
        assert!(testmode::sibling_binary("no-such-helper").is_none());
    }

    /// `--agent-scenario` is accepted and is no scripted step by itself: with `--quit-after-ms` the
    /// run ends normally.
    fn agent_scenario_option() {
        let dir = common::temp_dir("agent-scenario");
        std::fs::write(dir.join("main.tex"), "x\n").unwrap();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_lemma"))
            .arg(dir.join("main.tex"))
            .args(["--agent-scenario", "basic.json", "--quit-after-ms", "300"])
            .env("LEMMA_CONFIG", "/dev/null")
            .output()
            .expect("run lemma");
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{:?}", out.status);
        let help = std::process::Command::new(env!("CARGO_BIN_EXE_lemma"))
            .arg("--help")
            .output()
            .expect("run lemma");
        assert!(String::from_utf8_lossy(&help.stdout).contains("--agent-scenario JSON"));
    }

    // ----- M1 review leftovers -----

    /// A closed document whose review was decided keeps its text; when another program changes the
    /// file meanwhile, opening it shows the file, not the stale text.
    fn stale_closed_document_reloads() {
        let f = fixture(
            "stale-open",
            &[("main.tex", "x\n"), ("ch.tex", "c1\nc2\nc3\n")],
        );
        f.edit("ch.tex", "c1\n", "C1\n");
        let doc = f.state.workspace.get(&f.path("ch.tex")).unwrap();
        assert!(!doc.is_open());
        review_ui::decide_document(&f.state, &doc, Decision::Accept);
        assert_eq!(review_ui::hunk_count(&doc), 0);
        let external = "C1\nc2\nc3\nexternal line\n";
        f.external_write("ch.tex", external);

        let editor = f.open("ch.tex");
        let shown = editor.document().text();
        assert_eq!(
            shown, external,
            "the editor shows the file, not the stale text"
        );
        assert!(!editor.document().is_dirty());
        assert!(editor.document().has_line_states());
        // Typing and saving work without a conflict, and keep the other program's change.
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.start_iter(), "typed\n");
        block_on(editor.document().save()).expect("no conflict");
        assert_eq!(f.disk("ch.tex"), format!("typed\n{external}"));

        // A file that is unchanged on disk keeps its document (and its decided review).
        f.edit("main.tex", "x\n", "X\n");
        let main = f.state.workspace.get(&f.path("main.tex")).unwrap();
        review_ui::decide_document(&f.state, &main, Decision::Accept);
        let editor = f.open("main.tex");
        assert!(Rc::ptr_eq(editor.document(), &main), "the same document");
        assert_eq!(main.text(), "X\n");
    }

    /// A closed document with hunks awaiting review is never replaced by the file: its text is
    /// shown, and saving it over the other program's change asks first.
    fn stale_closed_document_with_hunks() {
        let f = fixture(
            "stale-pending",
            &[("main.tex", "x\n"), ("ch.tex", "c1\nc2\n")],
        );
        f.edit("ch.tex", "c1\n", "C1\n");
        let doc = f.state.workspace.get(&f.path("ch.tex")).unwrap();
        assert_eq!(review_ui::hunk_count(&doc), 1);
        f.external_write("ch.tex", "c1\nc2\nexternal\n");
        let editor = f.open("ch.tex");
        assert!(Rc::ptr_eq(editor.document(), &doc));
        assert_eq!(doc.text(), "C1\nc2\n", "the pending proposal stays");
        assert_eq!(review_ui::hunk_count(&doc), 1);
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.end_iter(), "typed\n");
        assert_eq!(
            block_on(doc.save()),
            Err(SaveError::ExternallyModified),
            "the other program's change is not overwritten silently"
        );
        assert_eq!(f.disk("ch.tex"), "c1\nc2\nexternal\n");
    }

    /// F5 after the file changed on disk: the build cannot save it and offers Overwrite, as a user
    /// save does; overwriting builds again.
    fn build_offers_overwrite() {
        let f = fixture(
            "build-overwrite",
            &[("main.tex", "plain text, no document\n")],
        );
        let editor = f.open("main.tex");
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.start_iter(), "typed\n");
        f.external_write("main.tex", "EXTERNAL\n");
        assert!(toast_buttons(&f.state).is_empty());

        f.state.request_build(Reason::Manual);
        common::pump_until(TIMEOUT, || !toast_buttons(&f.state).is_empty());
        let build = f.state.build.get().unwrap();
        common::pump_until(TIMEOUT, || !build.is_busy());
        let status = f.state.status.build.text();
        assert!(
            status.starts_with("Not building: could not save")
                && status.contains("another program"),
            "{status}"
        );
        assert_eq!(f.disk("main.tex"), "EXTERNAL\n", "nothing was overwritten");
        assert_eq!(toast_buttons(&f.state).len(), 1);

        toast_buttons(&f.state)[0].emit_clicked();
        common::pump_until(TIMEOUT, || {
            f.disk("main.tex") == "typed\nplain text, no document\n"
        });
        // The build was requested again: this file is no main document, and a scripted window
        // does not ask for one.
        common::pump_until(TIMEOUT, || {
            f.state.status.build.text() == "Could not find the main document to build"
        });
        assert!(!editor.document().is_dirty());
    }
}

mod app_cli {
    //! The `lemma` binary end to end (WP0.2 acceptance 1 and 4): `--snapshot`, `--quit-after-ms`,
    //! `--mem-report`, `--build`, `--sidebar`, several FILEs with lines, and usage errors.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_app`. The binary
    //! inherits the Broadway environment; `LEMMA_CONFIG=/dev/null` keeps the user's config out.

    use super::common;

    use gtk::gdk;
    use gtk::prelude::*;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    pub(super) const TESTS: &[common::Test] = &[
        (
            "snapshot_shows_highlighted_text",
            snapshot_shows_highlighted_text,
        ),
        ("mem_report_prints_rss_and_pss", mem_report),
        ("snapshot_errors_fail_the_run", snapshot_errors),
        ("demo_documents_go_with_the_run", demo_documents_go),
        ("build_option_builds_the_document", build_succeeds),
        ("build_option_opens_the_first_error", build_with_errors),
        (
            "build_option_without_a_main_document_fails",
            build_without_root,
        ),
        ("usage_errors_and_help", usage),
        ("several_files_and_lines", several_files),
        (
            "quitting_stops_the_word_count",
            quitting_stops_the_word_count,
        ),
        // M5 (WP5.4)
        ("perf_mode_prints_startup_and_typing", perf_mode),
        ("perf_mode_rejects_unknown_scenarios", perf_unknown),
        ("renderer_setting_and_environment", renderer_setting),
        // Final review (M5)
        (
            "regress5_renderer_choice_is_not_inherited",
            regress5_renderer_not_inherited,
        ),
    ];

    fn lemma(args: &[&str]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_lemma"))
            .args(args)
            .env("LEMMA_CONFIG", "/dev/null")
            .output()
            .expect("run lemma");
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        output
    }

    fn fixture_main() -> String {
        common::fixtures()
            .join("proj/main.tex")
            .to_string_lossy()
            .into_owned()
    }

    /// Acceptance 1: exits 0 and writes a PNG larger than 10 KB that shows highlighted text.
    fn snapshot_shows_highlighted_text() {
        let dir = common::temp_dir("snapshot");
        let png = dir.join("m0.png");
        let out = lemma(&[
            &fixture_main(),
            "--snapshot",
            png.to_str().unwrap(),
            "--quit-after-ms",
            "1",
        ]);
        assert!(out.status.success(), "lemma failed: {:?}", out.status);
        let size = std::fs::metadata(&png).expect("the PNG exists").len();
        assert!(size > 10_000, "PNG is only {size} bytes");
        let colored = colored_text_pixels(&png);
        println!("  {size} bytes, {colored} saturated pixels in the editor");
        assert!(
            colored > 500,
            "no syntax-highlighted text in the editor area"
        );
    }

    /// Counts strongly coloured pixels in the left half of the window below the header and tab bar,
    /// where the editor shows the document: plain text, the gutter and the window chrome are grey,
    /// so these come from syntax highlighting.
    fn colored_text_pixels(png: &Path) -> usize {
        let texture = gdk::Texture::from_filename(png).expect("decode the PNG");
        let (width, height) = (texture.width() as usize, texture.height() as usize);
        let mut downloader = gdk::TextureDownloader::new(&texture);
        downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
        let (bytes, stride) = downloader.download_bytes();
        let mut colored = 0;
        for y in 110..height.saturating_sub(40) {
            for x in 60..width / 2 {
                let p = &bytes[y * stride + x * 4..][..3];
                let (max, min) = (p.iter().max().unwrap(), p.iter().min().unwrap());
                if max - min > 80 {
                    colored += 1;
                }
            }
        }
        colored
    }

    /// Acceptance 4: the memory report (printed, not asserted under Broadway).
    fn mem_report() {
        let out = lemma(&[&fixture_main(), "--mem-report", "--quit-after-ms", "1"]);
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let value = |key: &str| {
            stdout
                .lines()
                .rev()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or_else(|| panic!("no {key} line in {stdout:?}"))
        };
        let (rss, pss) = (value("Rss:"), value("Pss:"));
        println!("  Rss {rss} kB, Pss {pss} kB (budget on Wayland: 100 MB / 76 MB)");
        assert!(rss > 0 && pss > 0 && pss <= rss);
    }

    fn snapshot_errors() {
        let out = lemma(&[
            &fixture_main(),
            "--snapshot",
            "/nonexistent-dir/x.png",
            "--quit-after-ms",
            "1",
        ]);
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("cannot write"));

        // A demo runs to completion before the run quits (`--demo completion` is implemented since
        // WP2.9a; a failing demo makes the exit status 1, see `testmode::run`).
        let out = lemma(&["--demo", "completion", "--quit-after-ms", "1"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        assert!(!stderr.contains("--demo completion"), "{stderr}");
    }

    /// The documents that `--demo completion` and `--demo review` write without a FILE (each in a
    /// new temporary directory) go when the run ends. A run that quits by itself never destroys its
    /// window, and each run used to leave its directory behind.
    fn demo_documents_go() {
        let tmp = common::temp_dir("demo-tmp");
        for args in [
            ["--demo", "completion", "--quit-after-ms", "1"],
            ["--demo", "review", "--quit-after-ms", "1"],
        ] {
            let out = Command::new(env!("CARGO_BIN_EXE_lemma"))
                .args(args)
                .env("LEMMA_CONFIG", "/dev/null")
                .env("TMPDIR", &tmp)
                .output()
                .expect("run lemma");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {stderr}");
        }
        let left: Vec<String> = std::fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(left.is_empty(), "left in TMPDIR: {left:?}");
    }

    /// The root shown at the start is counted (texcount on the jobs thread). Quitting ends the
    /// process without destroying its window, and the count's texcount is killed then: here a
    /// stand-in on `PATH` that writes its process id and sleeps.
    fn quitting_stops_the_word_count() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let dir = copy_project(
            &common::fixtures().join("proj"),
            PROJECT_FILES,
            "quit-count",
        );
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let pid_file = dir.join("texcount.pid");
        let script = bin.join("texcount");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n",
                pid_file.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let main = dir.join("main.tex");
        // Long enough for the count to start in a debug build under load.
        let out = lemma_env(
            "quit-count-settings",
            &[main.to_str().unwrap(), "--quit-after-ms", "400"],
            &[("PATH", &path)],
            "[spell]\nenabled = false\n",
        );
        assert!(out.status.success());
        let pid = std::fs::read_to_string(&pid_file).expect("texcount started before the quit");
        let proc = PathBuf::from(format!("/proc/{}", pid.trim()));
        // Gone (an orphan's zombie is reaped at once).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while proc.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if proc.exists() {
            let _ = Command::new("kill").arg(pid.trim()).status();
            panic!("texcount outlived Lemma");
        }
    }

    /// Copies `files` (paths relative to `from`) into a fresh directory named `name`.
    fn copy_project(from: &Path, files: &[&str], name: &str) -> PathBuf {
        let dir = common::temp_dir(name);
        for file in files {
            let target = dir.join(file);
            std::fs::create_dir_all(target.parent().unwrap()).expect("create directories");
            std::fs::copy(from.join(file), &target).expect("copy a fixture file");
        }
        dir
    }

    const PROJECT_FILES: &[&str] = &["main.tex", "refs.bib", "chapters/yoneda.tex"];

    /// Builds need latexmk; like lemma-build's integration tests, skip without it.
    fn have_latexmk() -> bool {
        let found = Command::new("latexmk")
            .arg("-v")
            .output()
            .is_ok_and(|o| o.status.success());
        if !found {
            println!("  SKIP: latexmk not found");
        }
        found
    }

    fn build_succeeds() {
        if !have_latexmk() {
            return;
        }
        let dir = copy_project(&common::fixtures().join("proj"), PROJECT_FILES, "build-ok");
        let main = dir.join("main.tex");
        let out = lemma(&[main.to_str().unwrap(), "--build", "--quit-after-ms", "1"]);
        assert!(out.status.success(), "lemma failed: {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("build: Built in "), "{stdout}");
        assert!(dir.join(".build/main.pdf").is_file());
    }

    fn build_with_errors() {
        if !have_latexmk() {
            return;
        }
        let from = common::fixtures().join("logs/undefcs");
        let dir = copy_project(&from, PROJECT_FILES, "build-errors");
        let main = dir.join("main.tex");
        let png = dir.join("problems.png");
        let out = lemma(&[
            main.to_str().unwrap(),
            "--build",
            "--sidebar",
            "problems",
            "--snapshot",
            png.to_str().unwrap(),
            "--quit-after-ms",
            "1",
        ]);
        // TeX errors are the build's result, not a failure of the run.
        assert!(out.status.success(), "lemma failed: {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("build: Build failed: 1 error"), "{stdout}");
        let main = lemma_core::canonicalize(&main).unwrap();
        let opened = format!("build: first error at {}:66", main.display());
        assert!(stdout.contains(&opened), "{stdout}");
        assert!(png.is_file());
    }

    fn build_without_root() {
        let dir = common::temp_dir("build-no-root");
        let file = dir.join("notes.tex");
        std::fs::write(&file, "Just a fragment, no \\documentclass.\n").unwrap();
        let out = lemma(&[file.to_str().unwrap(), "--build", "--quit-after-ms", "1"]);
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--build: the build did not start: "),
            "{stderr}"
        );
    }

    fn usage() {
        let out = lemma(&["--frobnicate"]);
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("unknown option --frobnicate"));
        let out = lemma(&["main.tex", "+5"]);
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("+5 must come before a FILE"));
        // A missing directory is no new document named like it.
        let missing = format!("{}/", common::temp_dir("usage").join("newdir").display());
        let out = lemma(&[&missing]);
        assert_eq!(out.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(&format!("{missing}: no such directory")),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!Path::new(&missing).exists());
        let fixtures = common::fixtures();
        let main = fixture_main();
        let out = lemma(&[&main, fixtures.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("only the first FILE can be a directory")
        );
        let out = lemma(&["--help"]);
        assert!(out.status.success());
        let help = String::from_utf8_lossy(&out.stdout);
        assert!(help.contains("--snapshot PNG"));
        assert!(help.contains("[+LINE] FILE[:LINE[:COLUMN]]"), "{help}");
        let out = lemma(&["--version"]);
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("lemma "));
    }

    /// Several FILEs (as `lemma *.tex` gives them), with `+LINE` and `FILE:LINE`, open without
    /// complaint (they used to be a usage error); `gtk_session`'s
    /// `startup_opens_several_files_and_a_line` checks the tabs and cursors.
    fn several_files() {
        let dir = copy_project(&common::fixtures().join("proj"), PROJECT_FILES, "several");
        let png = dir.join("several.png");
        let out = lemma(&[
            dir.join("main.tex").to_str().unwrap(),
            "+3",
            dir.join("chapters/yoneda.tex").to_str().unwrap(),
            &format!("{}:2:5", dir.join("refs.bib").display()),
            "--snapshot",
            png.to_str().unwrap(),
            "--quit-after-ms",
            "1",
        ]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "lemma failed: {stderr}");
        // No complaint of lemma's. (Under Wine GDK warns about the machine, in lines that start
        // with the program's name: `(lemma:1692): Gdk-WARNING`.)
        let complaint =
            |line: &str| line.contains("lemma:") && !(cfg!(windows) && line.starts_with("(lemma:"));
        assert!(!stderr.lines().any(complaint), "{stderr}");
        assert!(png.is_file());
    }

    /// Runs lemma with `envs` (and `GSK_RENDERER` removed unless given) and private state and data
    /// directories; `config` is the settings text.
    fn lemma_env(name: &str, args: &[&str], envs: &[(&str, &str)], config: &str) -> Output {
        let dir = common::temp_dir(name);
        let settings = dir.join("config.toml");
        std::fs::write(&settings, config).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_lemma"));
        command
            .args(args)
            .env("LEMMA_CONFIG", &settings)
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env_remove("GSK_RENDERER")
            .env_remove("LEMMA_PERF");
        for (key, value) in envs {
            command.env(key, value);
        }
        let output = command.output().expect("run lemma");
        print!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        output
    }

    /// `LEMMA_PERF` (scripts/perf-wayland.sh): one `[perf]` line per result. Broadway paints about
    /// once a second, so only the shape is checked here.
    fn perf_mode() {
        let out = lemma_env(
            "perf",
            &[&fixture_main(), "--quit-after-ms", "1"],
            &[
                ("LEMMA_PERF", "startup,typing"),
                ("LEMMA_PERF_KEYS", "3"),
                ("LEMMA_PERF_T0", "0"),
            ],
            "[spell]\nenabled = false\n",
        );
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = |prefix: &str| {
            stdout
                .lines()
                .find(|l| l.starts_with(prefix))
                .unwrap_or_else(|| panic!("no {prefix:?} line in {stdout:?}"))
                .to_owned()
        };
        let first = line("[perf] startup first_frame_ms=");
        // The milestones before the first frame, and the time since exec (T0 = the epoch here).
        for key in [
            "gtk_init_ms=",
            "window_ms=",
            "presented_ms=",
            "exec_first_frame_ms=",
        ] {
            assert!(first.contains(key), "{first}");
        }
        assert!(line("[perf] startup ready_ms=").contains("exec_ready_ms="));
        let typing = line("[perf] typing ");
        for key in [
            "file=main.tex",
            "keys=3",
            "timeouts=0",
            "handler_p50=",
            "paint_p99=",
            "work_p99=",
            "to_frame_max=",
            "slowest=",
        ] {
            assert!(typing.contains(key), "{typing}");
        }
    }

    fn perf_unknown() {
        let out = lemma_env(
            "perf-unknown",
            &[&fixture_main(), "--quit-after-ms", "1"],
            &[("LEMMA_PERF", "startup,scroll")],
            "",
        );
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("unknown scenario \"scroll\""), "{stderr}");
    }

    /// `[editor] renderer` sets `GSK_RENDERER` unless the environment has it; `auto` (cairo) leaves
    /// Broadway to its own renderer.
    fn renderer_setting() {
        let log = [("LEMMA_LOG", "lemma_app::app=debug")];
        let args = [fixture_main(), "--quit-after-ms".into(), "1".into()];
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let stderr = |out: Output| {
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let cairo = stderr(lemma_env(
            "renderer-cairo",
            &args,
            &log,
            "[editor]\nrenderer = \"cairo\"\n",
        ));
        assert!(
            cairo.contains("GSK_RENDERER=cairo from [editor] renderer"),
            "{cairo}"
        );
        let auto = stderr(lemma_env("renderer-auto", &args, &log, ""));
        // Under Broadway (the tests' display) `auto` keeps Broadway's renderer.
        if cfg!(windows) {
            assert!(
                auto.contains("GSK_RENDERER=cairo from [editor] renderer"),
                "{auto}"
            );
        } else {
            assert!(auto.contains("renderer: Broadway's own"), "{auto}");
        }
        let env = [log[0], ("GSK_RENDERER", "cairo")];
        let set = stderr(lemma_env(
            "renderer-env",
            &args,
            &env,
            "[editor]\nrenderer = \"gl\"\n",
        ));
        assert!(set.contains("GSK_RENDERER from the environment"), "{set}");
        assert!(!set.contains("GSK_RENDERER=ngl"), "{set}");
    }

    /// `[editor] renderer` sets `GSK_RENDERER` for Lemma's own windows only: once GTK has read it
    /// (the first window's renderer), it leaves the environment again, so the programs and apps
    /// Lemma starts (latexmk, the agent, a figure opened in an image viewer) do not inherit it. A
    /// `GSK_RENDERER` from the user's own environment stays.
    fn regress5_renderer_not_inherited() {
        if !cfg!(all(target_os = "linux", target_env = "gnu")) {
            println!("  SKIP: the variable is taken out of the environment only with glibc");
            return;
        }
        let log = [("LEMMA_LOG", "lemma_app::app=debug")];
        let args = [fixture_main(), "--quit-after-ms".into(), "1".into()];
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let stderr = |out: Output| {
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let cairo = stderr(lemma_env(
            "r5-renderer-cairo",
            &args,
            &log,
            "[editor]\nrenderer = \"cairo\"\n",
        ));
        assert!(
            cairo.contains("renderer: GSK_RENDERER removed from the environment"),
            "{cairo}"
        );
        let env = [log[0], ("GSK_RENDERER", "cairo")];
        let user = stderr(lemma_env(
            "r5-renderer-user",
            &args,
            &env,
            "[editor]\nrenderer = \"cairo\"\n",
        ));
        assert!(!user.contains("GSK_RENDERER removed"), "{user}");
    }
}
