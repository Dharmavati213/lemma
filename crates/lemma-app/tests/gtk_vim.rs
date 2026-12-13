//! Vim mode on a real window (WP0.2 acceptance 5): keys are typed into GtkSourceView's
//! `VimIMContext` with `gtk_im_context_filter_key`, which builds the same key events a keyboard
//! produces (keycodes come from the display's keymap). That is exactly what the capture-phase key
//! controller does with a real key press, so the command bar (`:w⏎`) behaves as it does
//! interactively. A key Vim does not consume would continue to the `GtkTextView`; GTK has no API
//! to inject events, so [`Fixture::type_keys`] emulates that step for printable characters.
//!
//! Lemma's `:s` (`vim::substitute`) is checked against GtkSourceView's own on a bare view with
//! Vim and none of Lemma's handlers ([`Bare`]): the same keys give the same text, cursor, jump
//! list and search pattern. `LEMMA_TEST_SEED` / `LEMMA_TEST_OPS` (default 60) change its random
//! cases.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_vim`. The `:s` timings
//! run in release: `scripts/broadway.sh cargo test --release -p lemma-app --test gtk_vim --
//! --ignored perf`.

mod broadway_input;
mod common;

use adw::prelude::*;
use gtk::gdk;
use lemma_app::editor::{Editor, VimMode};
use lemma_app::window::WindowState;
use lemma_app::workspace::{Workspace, normalize};
use lemma_config::Config;
use lemma_core::ProjectRoot;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Set in a child process: the joins that must never hang run there (see
/// [`joins_near_the_end_return`]).
const JOIN_CHILD_ENV: &str = "LEMMA_GTK_VIM_JOIN_CHILD";

fn main() -> ExitCode {
    if std::env::var_os(JOIN_CHILD_ENV).is_some() {
        return common::run(&[("join_child", join_child)]);
    }
    if let Ok(probe) = std::env::var(regress_d::CHILD_ENV) {
        return regress_d::run_child(&probe);
    }
    if broadway_input::is_child() {
        return common::run(&[("real_input_child", keys_tests::real_input_child)]);
    }
    // Rejecting a file the agent created moves it to the trash: keep that out of the user's.
    let data = common::target_tmpdir().join(format!("lemma-vim-data-{}", std::process::id()));
    std::fs::create_dir_all(&data).expect("create the data directory");
    // SAFETY: no other thread exists yet.
    unsafe { std::env::set_var("XDG_DATA_HOME", &data) };
    let mut tests: Vec<common::Test> = vec![
        ("typing_in_insert_mode", typing_in_insert_mode),
        ("status_follows_the_mode", status_follows_the_mode),
        ("colon_w_saves_through_the_write_signal", colon_w_saves),
        (
            "colon_wq_saves_and_closes_the_tab",
            colon_wq_saves_and_closes,
        ),
        ("colon_wa_saves_every_document", colon_wa_saves_all),
        ("colon_w_path_writes_a_copy", colon_w_path),
        ("colon_saveas_saves_under_another_name", colon_saveas),
        ("unknown_commands_reach_execute_command", unknown_commands),
        ("colon_q_closes_and_asks_when_dirty", colon_q),
        ("colon_e_opens_a_file", colon_e),
        ("colon_qa_bang_closes_the_window", colon_qa_bang),
        ("vim_can_be_turned_off", vim_can_be_turned_off),
        ("vim_is_off_by_default_and_turns_on", vim_off_by_default),
        ("joins_near_the_end_return", joins_near_the_end_return),
        (
            "colon_s_does_what_gtksourceview_does",
            colon_s_matches_gtksourceview,
        ),
        (
            "colon_s_is_one_edit_and_one_undo_step",
            colon_s_is_one_undo_step,
        ),
    ];
    tests.extend_from_slice(regress_d::TESTS);
    tests.extend_from_slice(keys_tests::TESTS);
    if std::env::args().any(|a| a == "--ignored") {
        tests.push(("perf_vim_substitute_range_10k", perf_substitute_range));
        tests.push(("perf_vim_substitute_whole_10k", perf_substitute_whole));
        tests.push(("perf_vim_substitute_line_large_tex", perf_substitute_line));
        tests.push(("perf_vim_substitute_large_tex", perf_substitute_large));
    }
    common::run(&tests)
}

const TIMEOUT: Duration = Duration::from_secs(10);

/// A window with one document open, as the app builds it.
struct Fixture {
    state: Rc<WindowState>,
    editor: Rc<Editor>,
    path: std::path::PathBuf,
    _app: adw::Application,
}

fn fixture(name: &str, text: &str) -> Fixture {
    fixture_with(name, text, true)
}

fn fixture_with(name: &str, text: &str, vim: bool) -> Fixture {
    let dir = common::temp_dir(name);
    let path = dir.join("main.tex");
    std::fs::write(&path, text).unwrap();
    let app = common::application();
    let mut config = Config::default();
    config.build.on_save = false;
    // Vim is off by default since M5; most of these tests are about it.
    config.editor.vim = vim;
    let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
    let state = WindowState::new(&app, Rc::new(config), None, ws, false);
    state.window.present();
    let editor = glib::MainContext::default()
        .block_on(state.open_file(&path))
        .expect("open");
    common::pump_until(TIMEOUT, || {
        state.window.is_mapped() && editor.view().has_focus()
    });
    Fixture {
        state,
        editor,
        path,
        _app: app,
    }
}

impl Fixture {
    fn im(&self) -> sourceview5::VimIMContext {
        self.editor.vim().expect("Vim is on")
    }

    /// Types `keys`: characters, plus `\n` for Return and `\x1b` for Escape.
    fn type_keys(&self, keys: &str) {
        self.type_keys_with(keys, false);
    }

    /// [`Fixture::type_keys`], each key first passing Lemma's key guard as a real key press does
    /// (`Editor::vim_blocks_key`: a key it stops never reaches Vim).
    fn type_guarded(&self, keys: &str) {
        self.type_keys_with(keys, true);
    }

    fn type_keys_with(&self, keys: &str, guarded: bool) {
        type_keys_into(&self.state, &self.editor, keys, guarded);
    }

    fn text(&self) -> String {
        self.editor.document().text()
    }

    fn disk(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap()
    }
}

/// [`Fixture::type_keys_with`] into `editor` (another tab of the fixture's window).
fn type_keys_into(state: &WindowState, editor: &Editor, keys: &str, guarded: bool) {
    let im = editor.vim().expect("Vim is on");
    let surface = state.window.surface().expect("realized window");
    feed_keys(
        &im,
        &surface,
        keys,
        |keyval, mods| guarded && editor.vim_blocks_key(keyval, mods),
        // What the text view does with a key Vim lets through (insert mode).
        |c| {
            editor
                .buffer()
                .insert_interactive_at_cursor(&c.to_string(), true);
        },
    );
}

/// Gives Vim's `im` on `surface` a press and a release of each key of `keys`: characters,
/// `\n` for Return, `\x1b` for Escape and `\x0f` for Ctrl+O. `skip` may stop a key before Vim
/// sees it; `through` gets the characters Vim does not consume.
fn feed_keys(
    im: &sourceview5::VimIMContext,
    surface: &gdk::Surface,
    keys: &str,
    mut skip: impl FnMut(gdk::Key, gdk::ModifierType) -> bool,
    mut through: impl FnMut(char),
) {
    common::require_keymap();
    let display = surface.display();
    let keyboard = display
        .default_seat()
        .and_then(|s| s.keyboard())
        .expect("a keyboard device");
    for c in keys.chars() {
        let (keyval, control) = match c {
            '\n' => (gdk::Key::Return, false),
            '\x1b' => (gdk::Key::Escape, false),
            '\x0f' => (gdk::Key::o, true),
            // `gdk::Key` has no safe constructor from a keyval; it is a `u32` GValue.
            c => (
                gdk::unicode_to_keyval(u32::from(c))
                    .to_value()
                    .get::<gdk::Key>()
                    .expect("a keyval"),
                false,
            ),
        };
        let key = display
            .map_keyval(keyval)
            .and_then(|keys| keys.into_iter().min_by_key(|k| k.level()))
            .unwrap_or_else(|| panic!("no keycode for {c:?}"));
        let mut state = if key.level() > 0 {
            gdk::ModifierType::SHIFT_MASK
        } else {
            gdk::ModifierType::empty()
        };
        if control {
            state |= gdk::ModifierType::CONTROL_MASK;
        }
        if skip(keyval, state) {
            common::pump_for(Duration::from_millis(2));
            continue;
        }
        let consumed = im.filter_key(
            true,
            surface,
            &keyboard,
            0,
            key.keycode(),
            state,
            key.group(),
        );
        im.filter_key(
            false,
            surface,
            &keyboard,
            0,
            key.keycode(),
            state,
            key.group(),
        );
        if !consumed && c != '\x1b' && !control {
            through(c);
        }
        common::pump_for(Duration::from_millis(2));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.window.destroy();
    }
}

fn typing_in_insert_mode() {
    let f = fixture("insert", "world\n");
    f.type_keys("ihello \x1b");
    assert_eq!(f.text(), "hello world\n");
    f.type_keys("A!\x1b");
    assert_eq!(f.text(), "hello world!\n");
    f.type_keys("u");
    assert_eq!(f.text(), "hello world\n", "u undoes");
}

fn status_follows_the_mode() {
    let f = fixture("status", "x\n");
    let mode = || f.editor.vim_status().expect("vim on").mode;
    assert_eq!(mode(), VimMode::Normal);
    assert_eq!(f.state.status.mode.text(), "NORMAL");
    f.type_keys("i");
    assert_eq!(mode(), VimMode::Insert);
    assert_eq!(f.state.status.mode.text(), "INSERT");
    f.type_keys("\x1bv");
    assert_eq!(mode(), VimMode::Visual);
    f.type_keys("\x1bV");
    assert_eq!(mode(), VimMode::VisualLine);
    f.type_keys("\x1b2d");
    let status = f.editor.vim_status().unwrap();
    assert_eq!(
        (status.mode, status.command.as_str()),
        (VimMode::Normal, "2d")
    );
    assert_eq!(f.state.status.vim_command.text(), "2d");
    f.type_keys("\x1b:wri");
    let status = f.editor.vim_status().unwrap();
    assert_eq!(
        (status.mode, status.command.as_str()),
        (VimMode::CommandLine, ":wri")
    );
    assert_eq!(f.state.status.vim_command.text(), ":wri");
    f.type_keys("\x1b");
    assert_eq!(mode(), VimMode::Normal);
}

fn colon_w_saves() {
    let f = fixture("w", "one\n");
    f.type_keys("Otwo\x1b");
    assert_eq!(f.text(), "two\none\n");
    assert!(f.editor.document().is_dirty());
    let (writes, commands) = (Rc::new(Cell::new(0)), Rc::new(RefCell::new(Vec::new())));
    let w = writes.clone();
    f.im().connect_write(move |_, _, _| w.set(w.get() + 1));
    let c = commands.clone();
    f.im().connect_execute_command(move |_, cmd| {
        c.borrow_mut().push(cmd.to_owned());
        false
    });
    f.type_keys(":w\n");
    // Interactively, `:w` is offered to `execute-command` first and then, not handled there,
    // emits `write` (unlike `execute_command(":w")` from code, which emits neither).
    assert_eq!(writes.get(), 1, "the write signal fired");
    assert_eq!(*commands.borrow(), [":w"]);
    common::pump_until(TIMEOUT, || !f.editor.document().is_dirty());
    assert_eq!(f.disk(), "two\none\n");
    assert_eq!(f.text(), "two\none\n", ":w must not change the text");
}

fn colon_wq_saves_and_closes() {
    let f = fixture("wq", "one\n");
    f.type_keys("Azero\x1b");
    f.type_keys(":wq\n");
    common::pump_until(TIMEOUT, || f.disk() == "onezero\n");
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    assert!(
        f.state.workspace.is_empty(),
        "the document left the workspace"
    );
}

fn colon_wa_saves_all() {
    let f = fixture("wa", "one\n");
    let other = f.path.with_file_name("other.tex");
    std::fs::write(&other, "x\n").unwrap();
    let second = glib::MainContext::default()
        .block_on(f.state.open_file(&other))
        .unwrap();
    second.buffer().insert_at_cursor("y");
    f.state.select_editor(&f.editor);
    f.type_keys("Ay\x1b:wa\n");
    common::pump_until(TIMEOUT, || {
        f.disk() == "oney\n" && std::fs::read_to_string(&other).unwrap() == "yx\n"
    });
    assert_eq!(f.state.tab_view.n_pages(), 2, ":wa keeps the tabs");
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn active_path(state: &WindowState) -> Option<PathBuf> {
    state
        .active_editor()
        .map(|e| e.document().path().to_path_buf())
}

fn colon_w_path() {
    let f = fixture("w-path", "one\n");
    let dir = normalize(f.path.parent().unwrap());
    let copy = dir.join("copy.tex");
    f.type_keys("Atwo\x1b");
    // A copy: the document stays the file it was, with its unsaved changes (relative to the
    // project root, as `:e`).
    f.type_keys(":w copy.tex\n");
    // Written, and no document of its own stays.
    common::pump_until(TIMEOUT, || {
        read(&copy) == "onetwo\n" && f.state.workspace.get(&copy).is_none()
    });
    assert_eq!(f.disk(), "one\n");
    assert!(f.editor.document().is_dirty());
    assert_eq!(f.state.tab_view.n_pages(), 1);
    assert_eq!(active_path(&f.state), Some(normalize(&f.path)));
    // A command, an append or `%` is not a file name to write (GtkSourceView passes them on as
    // typed).
    f.type_keys(":w !cat\n:w >> copy.tex\n:w %.bak\n:sav %.bak\n");
    common::pump_for(Duration::from_millis(200));
    for junk in ["!cat", ">> copy.tex", "%.bak"] {
        assert!(!dir.join(junk).exists(), "{junk}");
    }
    // (A `!` later in the name is a file name.)
    f.type_keys(":w a!b.tex\n");
    common::pump_until(TIMEOUT, || read(&dir.join("a!b.tex")) == "onetwo\n");
    assert_eq!(read(&copy), "onetwo\n");
    assert_eq!(active_path(&f.state), Some(normalize(&f.path)));
    // A file that exists is replaced only with `!`.
    f.type_keys("Athree\x1b:w copy.tex\n");
    common::pump_for(Duration::from_millis(200));
    assert_eq!(read(&copy), "onetwo\n");
    f.type_keys(":w! copy.tex\n");
    common::pump_until(TIMEOUT, || read(&copy) == "onetwothree\n");
    std::fs::create_dir(dir.join("sub")).unwrap();
    f.type_keys(":w sub/c.tex\n");
    common::pump_until(TIMEOUT, || read(&dir.join("sub/c.tex")) == "onetwothree\n");
    // `:w` with its own name saves as before.
    f.type_keys(":w main.tex\n");
    common::pump_until(TIMEOUT, || !f.editor.document().is_dirty());
    assert_eq!(f.disk(), "onetwothree\n");

    // `:wq path`: the copy, then `:q`, which asks about unsaved changes; `:wq! path` drops
    // them.
    f.type_keys("Afour\x1b:wq last.tex\n");
    answer(&f, "cancel");
    assert_eq!(read(&dir.join("last.tex")), "onetwothreefour\n");
    assert_eq!(f.state.tab_view.n_pages(), 1);
    f.type_keys(":wq! last2.tex\n");
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    assert_eq!(read(&dir.join("last2.tex")), "onetwothreefour\n");
    assert_eq!(f.disk(), "onetwothree\n");
}

fn colon_saveas() {
    let f = fixture("saveas", "one\n");
    let dir = normalize(f.path.parent().unwrap());
    f.type_keys("Atwo\x1b");
    // A file name is required.
    f.type_keys(":sav\n");
    common::pump_for(Duration::from_millis(100));
    assert_eq!(active_path(&f.state), Some(normalize(&f.path)));
    // Save As: the new file in the tab, the old one as it was on disk.
    f.type_keys(":sav new.tex\n");
    common::pump_until(TIMEOUT, || {
        active_path(&f.state) == Some(dir.join("new.tex")) && f.state.tab_view.n_pages() == 1
    });
    assert_eq!(read(&dir.join("new.tex")), "onetwo\n");
    assert_eq!(f.disk(), "one\n");
    // Vim goes on in the new tab: `:saveas` refuses a file that exists, `:saveas!` replaces it.
    let new = f.state.active_editor().unwrap();
    assert!(new.vim().is_some());
    type_keys_into(&f.state, &new, "Athree\x1b:saveas main.tex\n", false);
    common::pump_for(Duration::from_millis(200));
    assert_eq!(active_path(&f.state), Some(dir.join("new.tex")));
    assert_eq!(f.disk(), "one\n");
    type_keys_into(&f.state, &new, ":saveas! main.tex\n", false);
    common::pump_until(TIMEOUT, || {
        active_path(&f.state) == Some(normalize(&f.path)) && f.state.tab_view.n_pages() == 1
    });
    assert_eq!(f.disk(), "onetwothree\n");
    assert_eq!(read(&dir.join("new.tex")), "onetwo\n");
}

fn unknown_commands() {
    let f = fixture("unknown", "a\n");
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    f.im().connect_execute_command(move |_, cmd| {
        sink.borrow_mut().push(cmd.to_owned());
        false
    });
    // (`:Accept` and the other review commands are handled by the review controller.)
    f.type_keys(":Frobnicate\n");
    // Built-in commands are offered first too, and run when not handled (a substitution with a
    // letter for its separator is GtkSourceView's own).
    f.type_keys(":sxaxbx\n");
    assert_eq!(*seen.borrow(), [":Frobnicate", ":sxaxbx"]);
    assert_eq!(f.text(), "b\n");
    // Lemma runs the usual ones itself (`vim::substitute`).
    f.type_keys(":s/b/c/\n");
    assert_eq!(*seen.borrow(), [":Frobnicate", ":sxaxbx"]);
    assert_eq!(f.text(), "c\n");
}

/// M5: `[editor] vim` defaults to false; the toggle still turns Vim on (and off again).
fn vim_off_by_default() {
    assert!(!Config::default().editor.vim);
    let f = fixture_with("default", "a\n", Config::default().editor.vim);
    assert!(!f.state.vim_enabled());
    assert!(f.editor.vim().is_none());
    assert!(!f.state.status.mode.is_visible());
    WidgetExt::activate_action(&f.state.window, "win.toggle-vim", None).unwrap();
    assert!(f.state.vim_enabled());
    assert!(f.editor.vim().is_some());
    assert!(f.state.status.mode.is_visible());
    f.type_keys("ix\x1b");
    assert_eq!(f.text(), "xa\n");
    WidgetExt::activate_action(&f.state.window, "win.toggle-vim", None).unwrap();
    assert!(!f.state.vim_enabled() && f.editor.vim().is_none());
}

fn vim_can_be_turned_off() {
    let f = fixture("off", "a\n");
    WidgetExt::activate_action(&f.state.window, "win.toggle-vim", None).unwrap();
    assert!(!f.state.vim_enabled());
    let action_state = || {
        f.state
            .window
            .lookup_action("toggle-vim")
            .and_then(|a| a.state())
            .and_then(|s| s.get::<bool>())
    };
    assert_eq!(action_state(), Some(false));
    assert!(f.editor.vim().is_none());
    assert!(!f.state.status.mode.is_visible());
    assert!(!f.editor.view().overwrites());
    WidgetExt::activate_action(&f.state.window, "win.toggle-vim", None).unwrap();
    assert!(f.editor.vim().is_some());
    assert!(f.state.status.mode.is_visible());
    f.state.set_vim_enabled(false);
    assert_eq!(
        action_state(),
        Some(false),
        "the menu state follows set_vim_enabled"
    );
}

fn answer(f: &Fixture, response: &str) {
    common::pump_until(TIMEOUT, || f.state.window.visible_dialog().is_some());
    let alert = f
        .state
        .window
        .visible_dialog()
        .and_then(|d| d.downcast::<adw::AlertDialog>().ok())
        .expect("an alert dialog");
    alert.emit_by_name::<()>("response", &[&response]);
    alert.force_close();
    common::pump_for(Duration::from_millis(50));
}

fn colon_q() {
    let f = fixture("q", "a\n");
    f.type_keys("Ab\x1b:q\n");
    answer(&f, "cancel");
    assert_eq!(
        f.state.tab_view.n_pages(),
        1,
        "a dirty tab asks before closing"
    );
    f.type_keys(":q!\n");
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    assert_eq!(f.disk(), "a\n", ":q! discards");
    assert!(f.state.window.visible_dialog().is_none());
}

fn colon_e() {
    let f = fixture("e", "a\n");
    std::fs::write(f.path.with_file_name("other.tex"), "other\n").unwrap();
    f.type_keys(":e other.tex\n");
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 2);
    let active = f.state.active_editor().unwrap();
    assert_eq!(active.document().text(), "other\n");
}

fn colon_qa_bang() {
    let f = fixture("qa", "a\n");
    f.type_keys("Ab\x1b:qa!\n");
    common::pump_until(TIMEOUT, || !f.state.window.is_visible());
    assert_eq!(f.disk(), "a\n");
}

/// Joins whose lines reach the whitespace at the end of the buffer (GtkSourceView's join would
/// never return) are refused, whether counted (`2J`), repeated (`.`), visual or ex (`:%j`);
/// joins that stay before it still work, and `.` repeats a join only while the join is Vim's
/// last change. Runs in a child process that is killed after 30 s (a hang).
fn joins_near_the_end_return() {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .env(JOIN_CHILD_ENV, "1")
        .spawn()
        .expect("spawn the child");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for the child") {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let status = status.expect("a join near the end of the buffer hung (child killed after 30 s)");
    assert!(status.success(), "the join child failed: {status}");
}

fn join_child() {
    // (text, keys, expected text); GtkSourceView joins one line more than Vim for a count.
    let cases: &[(&str, &str, &str)] = &[
        // Counted joins that reach the empty last line: refused.
        ("a\nb\nc\nd\n", "jj2J", "a\nb\nc\nd\n"),
        ("a\nb\nc\nd\ne\nf\n", "3j3J", "a\nb\nc\nd\ne\nf\n"),
        ("a\nb\nc\nd\n", "j9J", "a\nb\nc\nd\n"),
        // Counted joins before it still work.
        ("a\nb\nc\nd\n", "2J", "a b c\nd\n"),
        ("a\nb\nc\nd\n", "j2J", "a\nb c d\n"),
        // `.` repeats a join until it would reach the end.
        ("a\nb\nc\nd\n", "Jj.", "a b\nc d\n"),
        ("a\nb\nc\nd\n", "Jj..", "a b\nc d\n"),
        ("a\nb\nc\nd\n", "J.", "a b c\nd\n"),
        ("a\nb\nc\nd\n", "J..", "a b c d\n"),
        ("a\nb\nc\nd\n", "J...", "a b c d\n"),
        // An undo leaves the join Vim's last change.
        ("a\nb\nc\n", "Jujj.", "a\nb\nc\n"),
        // Another change replaces it: `.` repeats `x`, not the join.
        ("a\nbc\n", "J0x.", "bc\n"),
        // A visual join of the last non-blank line.
        ("a\nb\nc\n", "GkVJ", "a\nb\nc\n"),
        // Ex joins: a range or count that reaches the end is refused.
        ("a\nb\nc\nd\n", ":%j\n", "a\nb\nc\nd\n"),
        ("a\nb\nc\nd\n", "j:j 3\n", "a\nb\nc\nd\n"),
        ("a\nb\nc\nd\n", ":2,$j\n", "a\nb\nc\nd\n"),
    ];
    let mut failures = Vec::new();
    for (text, keys, expected) in cases {
        let f = fixture("join-child", text);
        println!("  {text:?}: typing {keys:?}");
        f.type_guarded(keys);
        f.type_guarded("\x1b");
        let result = f.text();
        println!("    -> {result:?}");
        if result != *expected {
            failures.push(format!(
                "{text:?} + {keys:?}: {result:?}, expected {expected:?}"
            ));
        }
    }
    // Joins before the end reach GtkSourceView, which (5.20) implements neither `:j` nor a
    // visual `J`: they only have to return.
    for (text, keys) in [
        ("a\nb\nc\nd\ne\n", ":j\n"),
        ("a\nb\nc\nd\ne\n", ":j\nj."),
        ("a\nb\nc\nd\n", "ggVjJ"),
    ] {
        let f = fixture("join-child-more", text);
        f.type_guarded(keys);
        println!("  {text:?} + {keys:?} -> {:?}", f.text());
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// ----- `:s` -----

/// A bare GtkSourceView view with Vim and none of Lemma's handlers: what GtkSourceView does
/// with the keys it is given.
struct Bare {
    window: gtk::Window,
    view: sourceview5::View,
    im: sourceview5::VimIMContext,
}

impl Bare {
    fn new() -> Self {
        let buffer = sourceview5::Buffer::new(None);
        // As Lemma's buffers (`document::new_buffer`).
        sourceview5::prelude::BufferExt::set_implicit_trailing_newline(&buffer, false);
        let view = sourceview5::View::with_buffer(&buffer);
        let window = gtk::Window::builder()
            .default_width(600)
            .default_height(400)
            .child(&view)
            .build();
        let im = sourceview5::VimIMContext::new();
        let keys = gtk::EventControllerKey::new();
        keys.set_im_context(Some(&im));
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        view.add_controller(keys);
        im.set_client_widget(Some(&view));
        window.present();
        common::pump_until(TIMEOUT, || window.is_mapped());
        Self { window, view, im }
    }

    fn type_keys(&self, keys: &str) {
        let surface = self.window.surface().expect("realized window");
        let buffer = self.view.buffer();
        feed_keys(
            &self.im,
            &surface,
            keys,
            |_, _| false,
            |c| {
                buffer.insert_interactive_at_cursor(&c.to_string(), true);
            },
        );
    }
}

impl Drop for Bare {
    fn drop(&mut self) {
        self.window.destroy();
    }
}

/// Replaces the text of `buffer` (not an undo step) and puts the cursor at character `cursor`.
fn reset(buffer: &impl IsA<gtk::TextBuffer>, text: &str, cursor: i32) {
    let buffer = buffer.as_ref();
    buffer.begin_irreversible_action();
    buffer.set_text(text);
    buffer.end_irreversible_action();
    buffer.place_cursor(&buffer.iter_at_offset(cursor));
}

/// The text, the cursor and the selection bound (character offsets) of `buffer`.
fn look(buffer: &impl IsA<gtk::TextBuffer>) -> (String, i32, i32) {
    let buffer = buffer.as_ref();
    let (start, end) = buffer.bounds();
    (
        buffer.text(&start, &end, true).to_string(),
        buffer.iter_at_mark(&buffer.get_insert()).offset(),
        buffer.iter_at_mark(&buffer.selection_bound()).offset(),
    )
}

/// The same keys in Lemma's editor and in a bare GtkSourceView view give the same text, cursor
/// and selection after `:s`, the same place for Ctrl+O (the jump list), the same match for `n`
/// (the search pattern), and the same text after `u`: on the cases measured against
/// GtkSourceView 5.22 (`vim::substitute`'s unit tests) and on random ones.
fn colon_s_matches_gtksourceview() {
    let f = fixture("substitute", "\n");
    let bare = Bare::new();
    let lines = "l1 a\nl2 a\nl3 a\nl4 a\n";
    let mut cases: Vec<(String, i32, String)> = [
        ("aaa\n", 0, ":s/a/b/g\n"),
        ("aaaaaa\n", 0, ":s/aa/X/g\n"),
        ("a a a\n", 2, ":s/a/b/g\n"),
        ("a a a\n", 2, ":s/a/b/\n"),
        ("x a\nb a\nc a\nd a\n", 0, ":1,3s/a/Z/\n"),
        ("x a\nb a\nc a\nd a\n", 0, ":%s/a/Z/\n"),
        ("x a a\nb a a\n", 0, ":%s/a/Z/\n"),
        ("x a a\nb a a\n", 0, ":%s/a/Z/g\n"),
        ("foo bar\n", 0, ":s/(foo) (bar)/\\2 \\1/\n"),
        ("foo bar\n", 0, ":s/\\(foo\\) \\(bar\\)/\\2 \\1/\n"),
        ("foo bar\n", 0, ":s/(?<x>foo)/\\g<x>\\g<0>/\n"),
        ("foo bar\n", 0, ":s/foo/a\\nb/\n"),
        ("Foo foo\n", 0, ":s/foo/X/gi\n"),
        ("Foo foo\n", 0, ":s/foo/X/g\n"),
        ("ab\ncd\nef\n", 0, ":%s/b\\ncd\\ne/X/\n"),
        ("caf\u{e9} x\n", 0, ":s/\\w+/W/g\n"),
        ("a/b\n", 0, ":s/\\//-/\n"),
        ("a#b#a\n", 0, ":s#a#\\##g\n"),
        ("  x a\n y\n", 0, ":%s/a/Q/\n"),
        ("\tfoo\n\tbar foo\n", 0, ":%s/foo/F/\n"),
        ("one two\n  three two\nfour\n", 0, ":%s/two/2/\n"),
        ("aXa aXa\n", 0, ":s/a/aa/g\n"),
        ("abc abc\n", 0, ":s/(b)(c)/\\u\\1\\U\\2x\\E!/g\n"),
        ("abc\n", 0, ":s/b/\\U&x/\n"),
        ("a\na\na\n", 0, ":%s/a/b\\nc/\n"),
        ("a a\na\n", 0, ":s/a/\\n/g\n"),
        ("x foo\ny\n", 6, ":s/foo/F/\n"),
        (lines, 6, ":.,$s/a/B/\n"),
        (lines, 0, ":.,+1s/a/B/\n"),
        (lines, 0, ":2,$s/a/B/g\n"),
        (lines, 0, ":3,1s/a/B/\n"),
        (lines, 0, ":5s/a/B/\n"),
        (lines, 0, ":.s/a/B/\n"),
        (lines, 5, "Vj:s/a/S/\n"),
        (lines, 7, "vj:s/a/S/\n"),
        (lines, 12, "vk:s/l/L/g\n"),
        ("x\n", 0, ":s/[/y/\n"),
        ("x\n", 0, ":s/x/\\g/\n"),
        ("x\ny\n", 0, ":%s/^/> /\n"),
        ("x\ny\n", 0, ":%s/$/;/\n"),
        ("x\n", 0, ":s/x\n"),
        // CRLF line breaks: taking the `\r` of a `\r\n` moves no line, an inserted `\r` ends one
        // even before a `\n` (as GTK splits an insertion into lines). (Taking the `\n` joins two
        // lines with a lone `\r` inside, where GTK's block cursor logs criticals; see the unit
        // tests.)
        ("a\r\nb\r\nc\r\n", 0, ":%s/\\r//\n"),
        ("a\r\nb\r\nc\r\n", 0, ":s/\\r//g\n"),
        ("x\nx\nx\n", 0, ":%s/x/a\\r/\n"),
        ("x a\u{2029}y a\n", 0, ":%s/a/Z/\n"),
    ]
    .into_iter()
    .map(|(text, cursor, keys)| (text.to_owned(), cursor, keys.to_owned()))
    .collect();
    let seed: u64 = std::env::var("LEMMA_TEST_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5eed_5b5b);
    let ops: usize = std::env::var("LEMMA_TEST_OPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    println!("    seed {seed}, {ops} random cases");
    let mut state = seed;
    let mut next = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    // GtkSourceView searches the text as its replacements changed it, Lemma the text before
    // them (see `vim::substitute`): the random replacements never make a match with the text
    // around them (no pattern matches `X`, `Y`, `Z`, `<` or `>`, and the matched text stays
    // between `<` and `>`), and lookbehinds look back one character. (A reference to a group
    // the pattern lacks can hang GtkSourceView's command: `:2,4s/x|\s/<\1>/` on
    // `"ab\nab\nb     x aax  b  axaaa aa\nba"` never returns.)
    let pieces = ["a", "aa", "b", "ab", " ", "  ", "\n", "\n", "x"];
    let patterns = [
        "a", "aa", "a+", "ab?", "a b", "b\\n", "^a", "a$", "\\ba", "(a)(b)?", "\\s+", "[ab]{2}",
        "a|b", "(?<=a)b", "\\n\\n", "a\\nb|b", "A", "x|\\s",
    ];
    let replacements = ["X", "Y\\nZ", "<\\0>", "\\n"];
    let ranges = ["", "", "%", "%", "1,3", "2,4", ".,$", ".,+1", "'<,'>"];
    let flags = ["", "g", "gi", "i"];
    for _ in 0..ops {
        let text: String = (0..next(40) + 1)
            .map(|_| pieces[next(pieces.len())])
            .collect();
        let cursor = next(text.chars().count() + 1) as i32;
        // `'<,'>` comes from a selection: Vim puts it in the command bar.
        let (select, range) = match ranges[next(ranges.len())] {
            "'<,'>" => (["v", "vj", "Vk", "vl"][next(4)], ""),
            r => ("", r),
        };
        let keys = format!(
            "{select}:{range}s/{}/{}/{}\n",
            patterns[next(patterns.len())],
            replacements[next(replacements.len())],
            flags[next(flags.len())]
        );
        cases.push((text, cursor, keys));
    }
    let mut failures = Vec::new();
    let mut broken = 0;
    'cases: for (text, cursor, keys) in &cases {
        let mut seen = Vec::new();
        for (name, keys) in [
            ("substitute", keys.as_str()),
            ("Ctrl+O", "\x0f"),
            ("n", "n"),
            ("u", "u"),
        ] {
            if name == "substitute" {
                f.type_keys("\x1b");
                bare.type_keys("\x1b");
                reset(f.editor.buffer(), text, *cursor);
                reset(&bare.view.buffer(), text, *cursor);
            }
            f.type_keys(keys);
            let logged = common::logged_problems();
            bare.type_keys(keys);
            let problems = common::logged_problems() - logged;
            if problems > 0 {
                // GtkSourceView's replace fails (`regex_replace: assertion 'g_str_has_suffix
                // (subject_replaced, suffix)' failed`) when a match that could go on (`ab?`)
                // is followed right away by another one, and its command stops there. Lemma
                // does what it would have done (see `vim::substitute`).
                common::expect_logged_problems(problems);
                broken += 1;
                continue 'cases;
            }
            let (lemma, gtksourceview) = (look(f.editor.buffer()), look(&bare.view.buffer()));
            if lemma != gtksourceview {
                failures.push(format!(
                    "{text:?} at {cursor}, {keys:?} then {seen:?} {name}: Lemma {lemma:?}, \
                     GtkSourceView {gtksourceview:?}"
                ));
                break;
            }
            seen.push(name);
        }
        if seen.len() == 4 && f.text() != *text {
            failures.push(format!("{text:?}, {keys:?}: u gave {:?}", f.text()));
        }
    }
    println!(
        "    {} cases; in {broken} of them GtkSourceView's own replace failed",
        cases.len()
    );
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A substitution is one edit through the document (`Origin::User`) and one undo step, and the
/// pattern becomes the one `n` looks for.
fn colon_s_is_one_undo_step() {
    let text: String = (1..=40)
        .map(|i| format!("line {i} with a word\n"))
        .collect();
    let f = fixture("substitute-undo", &text);
    let changes = Rc::new(Cell::new(0));
    let counted = changes.clone();
    let id = f
        .editor
        .document()
        .connect_before_apply(move |_, edits, origin| {
            assert_eq!(origin, lemma_core::Origin::User);
            counted.set(counted.get() + edits.len());
        });
    f.type_keys(":%s/with/WITH/g\n");
    assert_eq!(changes.get(), 40, "one apply_edits of every match");
    assert_eq!(f.text(), text.replace("with", "WITH"));
    // On the first non-blank of the last line changed.
    let buffer = f.editor.buffer();
    let cursor = buffer.iter_at_mark(&buffer.get_insert());
    assert_eq!((cursor.line(), cursor.line_offset()), (39, 0));
    f.type_keys("u");
    assert_eq!(f.text(), text, "one undo step");
    f.editor.document().disconnect(id);
    // `n` looks for the substitution's pattern from the cursor.
    f.type_keys("ggn");
    let cursor = buffer.iter_at_mark(&buffer.get_insert());
    assert_eq!((cursor.line(), cursor.line_offset()), (0, 7));
}

/// A document of the first `lines` lines of `large.tex` with Vim on, and the cursor on `line`.
fn substitute_fixture(name: &str, lines: usize, line: i32) -> Fixture {
    let text: String = std::fs::read_to_string(common::fixtures().join("large.tex"))
        .unwrap()
        .split_inclusive('\n')
        .take(lines)
        .collect();
    let f = fixture(name, &text);
    let buffer = f.editor.buffer();
    buffer.place_cursor(&buffer.iter_at_line(line).unwrap());
    f
}

/// `command` typed up to its Return; then the Return key's own time (the substitution) and the
/// undo's, `rounds` times.
fn time_substitute(f: &Fixture, command: &str, rounds: usize) -> (Vec<Duration>, Vec<Duration>) {
    let im = f.im();
    let view = f.editor.view();
    let original = f.text();
    let buffer = f.editor.buffer();
    let cursor = buffer.iter_at_mark(&buffer.get_insert()).offset();
    let (mut runs, mut undos) = (Vec::new(), Vec::new());
    for _ in 0..rounds {
        buffer.place_cursor(&buffer.iter_at_offset(cursor));
        f.type_keys(command);
        let t = Instant::now();
        common::feed_vim_key(&im, view, gdk::Key::Return, gdk::ModifierType::empty());
        runs.push(t.elapsed());
        assert_ne!(f.text(), original, "{command} replaced nothing");
        common::pump_for(Duration::from_millis(20));
        let t = Instant::now();
        common::feed_vim_key(&im, view, gdk::Key::u, gdk::ModifierType::empty());
        undos.push(t.elapsed());
        assert_eq!(f.text(), original, "undo");
        common::pump_for(Duration::from_millis(20));
    }
    (runs, undos)
}

/// The median and the maximum.
fn median(mut v: Vec<Duration>) -> (Duration, Duration) {
    v.sort();
    (v[v.len() / 2], *v.last().unwrap())
}

/// `:N,Ms` over 1000 lines of a 10 000-line document (336 matches): about 35 ms, where
/// GtkSourceView took 4–8 s at a load of 5–9, each replacement scanning the buffer again.
fn perf_substitute_range() {
    let f = substitute_fixture("perf-substitute-range", 10_000, 4999);
    let (runs, undos) = time_substitute(&f, ":5000,6000s/with/WITH/g", 5);
    let (run, run_max) = median(runs);
    let (undo, undo_max) = median(undos);
    println!(
        "    :5000,6000s/with/WITH/g on 10 000 lines: median {run:?} (max {run_max:?}); undo \
         {undo:?} (max {undo_max:?})"
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(run <= Duration::from_millis(100), "median {run:?}");
    }
}

/// `:%s` of 3328 matches in 10 000 lines: about 0.27 s (18–50 s in GtkSourceView).
/// `LEMMA_PERF_ROUNDS` (5) sets the number of runs.
fn perf_substitute_whole() {
    let rounds = std::env::var("LEMMA_PERF_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let f = substitute_fixture("perf-substitute-whole", 10_000, 0);
    let (runs, undos) = time_substitute(&f, ":%s/with/WITH/g", rounds);
    let (run, run_max) = median(runs);
    let (undo, undo_max) = median(undos);
    println!(
        "    :%s/with/WITH/g on 10 000 lines: median {run:?} (max {run_max:?}); undo {undo:?} \
         (max {undo_max:?})"
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(run <= Duration::from_millis(600), "median {run:?}");
    }
}

/// `:s` on one of the last lines of `large.tex` (60 000 lines), which still searches the
/// buffer's matches from its top: the 20 000 `with` above it (about 20 ms; 0.27–0.55 s in
/// GtkSourceView), and (printed) the 112 000 `a` (about 25 ms; 1.3–2.4 s).
fn perf_substitute_line() {
    let f = substitute_fixture("perf-substitute-line", usize::MAX, 59_994);
    let (lines, _) = time_substitute(&f, ":s/with/WITH/g", 5);
    let (line, line_max) = median(lines);
    let (worst, _) = time_substitute(&f, ":s/a/A/g", 5);
    let (worst, worst_max) = median(worst);
    println!(
        "    large.tex line 59 995: :s/with/WITH/g median {line:?} (max {line_max:?}); \
         :s/a/A/g median {worst:?} (max {worst_max:?})"
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(line <= Duration::from_millis(60), "median {line:?}");
    }
}

/// `:%s` of 20 000 matches in `large.tex` (60 000 lines): about 1.5 s (more than ten minutes in
/// GtkSourceView). Most of it is the 40 000 buffer changes: GTK's own, those of Vim's search
/// context (GtkSourceView updates it after every change once Vim has searched) and Lemma's
/// observers.
fn perf_substitute_large() {
    let f = substitute_fixture("perf-substitute-large", usize::MAX, 0);
    let (runs, undos) = time_substitute(&f, ":%s/with/WITH/g", 3);
    let (run, run_max) = median(runs);
    let (undo, undo_max) = median(undos);
    println!(
        "    large.tex: :%s/with/WITH/g median {run:?} (max {run_max:?}), undo {undo:?} (max \
         {undo_max:?})"
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(run <= Duration::from_secs(4), "median {run:?}");
    }
}

mod regress_d {
    //! Regression tests for verified area-D defects (app shell: documents, saving, Vim, window).
    //! Each test reproduces one defect and fails until it is fixed.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_regress_d`.
    //!
    //! A few defects hang or abort the process; their tests run the scenario in a child process (this
    //! binary again, with `LEMMA_REGRESS_D_CHILD=<probe>`) and fail on a hang, a crash or a GLib
    //! critical in the child.

    use super::common;

    use adw::prelude::*;
    use gtk::gdk;
    use lemma_agent::{EditorRequest, ToolReply};
    use lemma_app::agent_edits;
    use lemma_app::document::DocRef;
    use lemma_app::editor::Editor;
    use lemma_app::review_ui::{self, Decision};
    use lemma_app::saver::SaveError;
    use lemma_app::testmode::review::reply_text;
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::Config;
    use lemma_core::{Origin, ProjectRoot, TextEdit};
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    pub(super) const CHILD_ENV: &str = "LEMMA_REGRESS_D_CHILD";

    pub(super) const TESTS: &[common::Test] = &[
        // D1 / D6 / D20 / D33
        (
            "regress_qbang_discard_under_review",
            regress_qbang_discard_under_review,
        ),
        (
            "regress_dialog_discard_under_review",
            regress_dialog_discard_under_review,
        ),
        // D2 / D17
        (
            "regress_reopened_closed_doc_saves",
            regress_reopened_closed_doc_saves,
        ),
        // D3 / D9 / D22 / D38
        (
            "regress_latin1_closed_save_keeps_encoding",
            regress_latin1_closed_save_keeps_encoding,
        ),
        // D4 / D10 / D36
        (
            "regress_crlf_closed_then_opened_keeps_crlf",
            regress_crlf_closed_then_opened_keeps_crlf,
        ),
        // D5
        (
            "regress_u2029_save_writes_buffer_text",
            regress_u2029_save_writes_buffer_text,
        ),
        // D7 / D23 / D34
        (
            "regress_closed_doc_external_change_refused",
            regress_closed_doc_external_change_refused,
        ),
        (
            "regress_reopened_closed_doc_external_change_refused",
            regress_reopened_closed_doc_external_change_refused,
        ),
        // D8 / D25
        (
            "regress_mixed_line_endings_round_trip",
            regress_mixed_line_endings_round_trip,
        ),
        // D11 / D24
        (
            "regress_external_change_same_second_refused",
            regress_external_change_same_second_refused,
        ),
        // D12 / D29
        (
            "regress_typing_during_save_writes_a_real_state",
            regress_typing_during_save_writes_a_real_state,
        ),
        // D13
        (
            "regress_review_edit_in_insert_mode_is_own_undo_step",
            regress_review_edit_in_insert_mode_is_own_undo_step,
        ),
        // D14
        ("regress_colon_w_bang_saves", regress_colon_w_bang_saves),
        // D15 / D26
        (
            "regress_scripted_flag_without_deadline_keeps_prompts",
            regress_scripted_flag_without_deadline_keeps_prompts,
        ),
        // D16
        (
            "regress_vim_join_whitespace_last_line_returns",
            regress_vim_join_whitespace_last_line_returns,
        ),
        // D18
        (
            "regress_latin1_trailing_accent_opens",
            regress_latin1_trailing_accent_opens,
        ),
        // D19
        (
            "regress_wq_then_discard_does_not_abort",
            regress_wq_then_discard_does_not_abort,
        ),
        // D21
        (
            "regress_nul_closed_doc_open_keeps_text",
            regress_nul_closed_doc_open_keeps_text,
        ),
        // D27
        ("regress_colon_e_bang_reverts", regress_colon_e_bang_reverts),
        // D31 / D32
        (
            "regress_missing_dir_root_is_not_filesystem_root",
            regress_missing_dir_root_is_not_filesystem_root,
        ),
        // Saving after the fixes: what must keep working.
        ("touched_file_still_saves", touched_file_still_saves),
        ("utf8_bom_round_trips", utf8_bom_round_trips),
        (
            "latin1_save_refuses_unencodable_text",
            latin1_save_refuses_unencodable_text,
        ),
        (
            "colon_w_bang_overwrites_external_change",
            colon_w_bang_overwrites_external_change,
        ),
        (
            "colon_e_reloads_only_when_clean",
            colon_e_reloads_only_when_clean,
        ),
    ];

    const TIMEOUT: Duration = Duration::from_secs(20);

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    // ----- fixture -----

    struct Fixture {
        state: Rc<WindowState>,
        dir: PathBuf,
    }

    /// A window on a fresh directory holding `files`. `vim` turns Vim mode on; `scripted` suppresses
    /// the unsaved-changes dialogs (as the review tests do).
    fn fixture(name: &str, files: &[(&str, &[u8])], vim: bool, scripted: bool) -> Fixture {
        let dir = common::temp_dir(name);
        for (file, bytes) in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let mut config = Config::default();
        config.build.on_save = false;
        config.editor.vim = vim;
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let state = WindowState::new(&common::application(), Rc::new(config), None, ws, scripted);
        state.pdf_pane.set_visible(false);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        Fixture { state, dir }
    }

    impl Fixture {
        fn open(&self, file: &str) -> Rc<Editor> {
            let editor = block_on(self.state.open_file(&self.dir.join(file))).expect("open");
            common::pump_until(TIMEOUT, || editor.view().has_focus());
            editor
        }

        fn path(&self, file: &str) -> PathBuf {
            self.dir.join(file)
        }

        fn disk(&self, file: &str) -> Vec<u8> {
            std::fs::read(self.path(file)).unwrap()
        }

        fn disk_str(&self, file: &str) -> String {
            String::from_utf8_lossy(&self.disk(file)).into_owned()
        }

        fn doc(&self, file: &str) -> DocRef {
            self.state
                .workspace
                .get(&self.path(file))
                .expect("document in the workspace")
        }

        fn agent_edit(&self, file: &str, old: &str, new: &str) -> ToolReply {
            block_on(agent_edits::apply(
                &self.state.workspace,
                1,
                EditorRequest::Edit {
                    path: file.into(),
                    old_string: old.into(),
                    new_string: new.into(),
                    replace_all: false,
                },
            ))
        }

        fn edit_ok(&self, file: &str, old: &str, new: &str) {
            let reply = self.agent_edit(file, old, new);
            assert!(!reply.is_error, "agent edit failed: {}", reply_text(&reply));
        }

        /// Answers the alert dialog that is open on the window.
        fn answer(&self, response: &str) {
            common::pump_until(TIMEOUT, || self.state.window.visible_dialog().is_some());
            let alert = self
                .state
                .window
                .visible_dialog()
                .and_then(|d| d.downcast::<adw::AlertDialog>().ok())
                .expect("an alert dialog");
            alert.emit_by_name::<()>("response", &[&response]);
            alert.force_close();
            common::pump_for(Duration::from_millis(50));
        }

        /// Types `keys` into `editor`'s Vim context (`\n` = Return, `\x1b` = Escape), as
        /// `tests/gtk_vim.rs` does, after Lemma's key guard (see `type_keys`).
        fn type_keys(&self, editor: &Editor, keys: &str) {
            type_keys(&self.state, editor, keys);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.state.window.destroy();
        }
    }

    /// Types `keys` as a keyboard does: each key press first passes Lemma's key guard (the capture
    /// controller on the view's parent, which stops the keys of `Editor::vim_blocks_key`), then goes
    /// to the Vim context with `gtk_im_context_filter_key`.
    fn type_keys(state: &WindowState, editor: &Editor, keys: &str) {
        common::require_keymap();
        let im = editor.vim().expect("Vim is on");
        let surface = state.window.surface().expect("realized window");
        let display = surface.display();
        let keyboard = display
            .default_seat()
            .and_then(|s| s.keyboard())
            .expect("a keyboard device");
        for c in keys.chars() {
            let keyval = match c {
                '\n' => gdk::Key::Return,
                '\x1b' => gdk::Key::Escape,
                c => gdk::unicode_to_keyval(u32::from(c))
                    .to_value()
                    .get::<gdk::Key>()
                    .expect("a keyval"),
            };
            let key = display
                .map_keyval(keyval)
                .and_then(|keys| keys.into_iter().min_by_key(|k| k.level()))
                .unwrap_or_else(|| panic!("no keycode for {c:?}"));
            let mods = if key.level() > 0 {
                gdk::ModifierType::SHIFT_MASK
            } else {
                gdk::ModifierType::empty()
            };
            if editor.vim_blocks_key(keyval, mods) {
                common::pump_for(Duration::from_millis(2));
                continue;
            }
            let consumed = im.filter_key(
                true,
                &surface,
                &keyboard,
                0,
                key.keycode(),
                mods,
                key.group(),
            );
            im.filter_key(
                false,
                &surface,
                &keyboard,
                0,
                key.keycode(),
                mods,
                key.group(),
            );
            if !consumed && c != '\x1b' {
                editor
                    .buffer()
                    .insert_interactive_at_cursor(&c.to_string(), true);
            }
            common::pump_for(Duration::from_millis(2));
        }
    }

    /// Waits until the file at `path` differs from `old`, or `timeout` passes.
    fn wait_disk_change(path: &Path, old: &[u8], timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if std::fs::read(path).ok().as_deref() != Some(old) {
                common::pump_for(Duration::from_millis(50));
                return;
            }
            common::pump_for(Duration::from_millis(20));
        }
    }

    /// Sets `path`'s modification time `secs` seconds into the future, so the change cannot fall
    /// into the same second as an earlier load or save.
    fn bump_mtime(path: &Path, secs: u64) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(secs))
            .unwrap();
    }

    // ----- D1 / D6 / D20 / D33: discarding a document under review -----

    /// `:q!` on a tab whose document has a pending hunk must throw the typing away. Today the typing
    /// stays in the closed document's shadow (even marked clean), and the next Reject writes it.
    fn regress_qbang_discard_under_review() {
        let f = fixture("qbang", &[("a.tex", b"one\ntwo\nthree\n")], true, false);
        let ed = f.open("a.tex");
        f.edit_ok("a.tex", "three", "THREE");
        assert_eq!(f.disk_str("a.tex"), "one\ntwo\nTHREE\n");
        // The user types at the top, changes their mind and quits without saving.
        f.type_keys(&ed, "ggIJUNK \x1b");
        assert_eq!(ed.document().text(), "JUNK one\ntwo\nTHREE\n");
        f.type_keys(&ed, ":q!\n");
        common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
        drop(ed);
        let doc = f.doc("a.tex");
        println!(
            "  after :q!: open={} dirty={} text={:?}",
            doc.is_open(),
            doc.is_dirty(),
            doc.text()
        );
        // Reject the agent's hunk from the Changes panel: the file is saved.
        let before = f.disk("a.tex");
        review_ui::decide_document(&f.state, &doc, Decision::Reject);
        wait_disk_change(&f.path("a.tex"), &before, Duration::from_secs(5));
        assert_eq!(
            f.disk_str("a.tex"),
            "one\ntwo\nthree\n",
            "the typing discarded with :q! must not reach the disk"
        );
    }

    /// Ctrl+W → Discard on a tab under review: the next "save all" (what every build runs first)
    /// must not write the discarded typing.
    fn regress_dialog_discard_under_review() {
        let f = fixture("discard", &[("a.tex", b"one\ntwo\nthree\n")], false, false);
        let ed = f.open("a.tex");
        f.edit_ok("a.tex", "three", "THREE");
        ed.buffer().insert(&mut ed.buffer().start_iter(), "JUNK ");
        f.state
            .tab_view
            .close_page(&f.state.tab_view.page(ed.widget()));
        f.answer("discard");
        common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
        drop(ed);
        let dirty: Vec<String> = f
            .state
            .workspace
            .dirty_documents()
            .iter()
            .map(|d| d.display_name())
            .collect();
        println!("  dirty documents after Discard: {dirty:?}");
        let _ = block_on(f.state.workspace.save_all_dirty());
        assert_eq!(
            f.disk_str("a.tex"),
            "one\ntwo\nTHREE\n",
            "the typing discarded in the dialog must not reach the disk"
        );
    }

    // ----- D2 / D17: Lemma's own closed-document write breaks the next save -----

    fn regress_reopened_closed_doc_saves() {
        let f = fixture(
            "reopen-save",
            &[("a.tex", b"l1\nl2\nl3\nl4\n")],
            false,
            true,
        );
        let ed = f.open("a.tex");
        f.edit_ok("a.tex", "l2", "L2");
        // Close the tab while the hunk is pending: the document stays as a closed document.
        f.state.close_editor(&ed, false);
        common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
        drop(ed);
        // A later agent edit while it is closed (in another second than the last FileSaver save).
        f.edit_ok("a.tex", "l4", "L4");
        bump_mtime(&f.path("a.tex"), 2);
        assert_eq!(f.disk_str("a.tex"), "l1\nL2\nl3\nL4\n");
        // The user opens the file again (Alt+], the Changes panel) and saves.
        let ed = f.open("a.tex");
        ed.buffer().insert(&mut ed.buffer().start_iter(), "% x\n");
        let result = block_on(ed.document().save());
        assert_eq!(
            result,
            Ok(()),
            "Lemma's own write is not an external modification"
        );
        assert_eq!(f.disk_str("a.tex"), "% x\nl1\nL2\nl3\nL4\n");
    }

    // ----- D3 / D9 / D22 / D38: closed saves re-encode as UTF-8 -----

    fn regress_latin1_closed_save_keeps_encoding() {
        let f = fixture(
            "latin1-closed",
            &[("latin.tex", b"caf\xe9 au lait\nline two\nline three\n")],
            false,
            true,
        );
        let ed = f.open("latin.tex");
        println!("  loaded encoding: {:?}", ed.document().charset());
        f.edit_ok("latin.tex", "line three", "LINE THREE");
        assert_eq!(
            f.disk("latin.tex"),
            b"caf\xe9 au lait\nline two\nLINE THREE\n",
            "an open save keeps Latin-1"
        );
        f.state.close_editor(&ed, false);
        common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
        drop(ed);
        f.edit_ok("latin.tex", "line two", "LINE TWO");
        assert_eq!(
            f.disk("latin.tex"),
            b"caf\xe9 au lait\nLINE TWO\nLINE THREE\n",
            "a closed save must keep the file's Latin-1 encoding"
        );
    }

    // ----- D4 / D10 / D36: closed CRLF document opened and saved becomes LF -----

    fn regress_crlf_closed_then_opened_keeps_crlf() {
        let f = fixture(
            "crlf-closed",
            &[("a.tex", b"l1\r\nl2\r\nl3\r\n")],
            false,
            true,
        );
        // The agent edits the file while it is not open.
        f.edit_ok("a.tex", "l2", "L2");
        assert_eq!(f.disk("a.tex"), b"l1\r\nL2\r\nl3\r\n");
        // The user opens it and rejects the hunk.
        let ed = f.open("a.tex");
        let doc = ed.document().clone();
        let before = f.disk("a.tex");
        review_ui::decide_document(&f.state, &doc, Decision::Reject);
        wait_disk_change(&f.path("a.tex"), &before, Duration::from_secs(5));
        assert_eq!(
            f.disk("a.tex"),
            b"l1\r\nl2\r\nl3\r\n",
            "the file's CRLF line endings must be kept"
        );
    }

    // ----- D5: U+2029 is saved as garbage -----

    fn regress_u2029_save_writes_buffer_text() {
        let f = fixture(
            "u2029",
            &[("a.tex", b"\\section{Intro}\nText here.\n")],
            false,
            true,
        );
        let ed = f.open("a.tex");
        // Text pasted from a PDF or a word processor can carry a PARAGRAPH SEPARATOR.
        ed.buffer()
            .insert(&mut ed.buffer().end_iter(), "see\u{2029}below\n");
        let text = ed.document().text();
        block_on(ed.document().save()).expect("save");
        assert_eq!(
            f.disk_str("a.tex"),
            text,
            "the file must hold the buffer's text (bytes {:x?})",
            f.disk("a.tex")
        );
    }

    // ----- D7 / D23 / D34: closed documents overwrite external changes -----

    fn regress_closed_doc_external_change_refused() {
        let f = fixture("closed-external", &[("a.tex", b"mine\n")], false, true);
        // The agent edits the file while it is not open: a closed document under review.
        f.edit_ok("a.tex", "mine", "% mine");
        let doc = f.doc("a.tex");
        assert!(!doc.is_open());
        // Another program (git checkout, another editor) changes the file.
        std::fs::write(f.path("a.tex"), "theirs\n").unwrap();
        bump_mtime(&f.path("a.tex"), 5);
        // Rejecting the hunk saves the closed document.
        doc.apply_edits(
            &[TextEdit {
                range: 0..2,
                text: String::new(),
            }],
            Origin::Review,
        )
        .unwrap();
        let result = block_on(doc.save());
        println!("  closed save -> {result:?}");
        assert_eq!(
            f.disk_str("a.tex"),
            "theirs\n",
            "a file changed on disk must not be overwritten without asking"
        );
        assert_eq!(result, Err(SaveError::ExternallyModified));
    }

    fn regress_reopened_closed_doc_external_change_refused() {
        let f = fixture("reopen-external", &[("a.tex", b"mine\n")], false, true);
        f.edit_ok("a.tex", "mine", "% mine");
        // The user opens the closed document, then another program changes the file.
        let ed = f.open("a.tex");
        std::fs::write(f.path("a.tex"), "theirs\n").unwrap();
        bump_mtime(&f.path("a.tex"), 5);
        ed.buffer().insert(&mut ed.buffer().end_iter(), "typed\n");
        let result = block_on(ed.document().save());
        println!("  save after reopen -> {result:?}");
        assert_eq!(
            f.disk_str("a.tex"),
            "theirs\n",
            "a file changed on disk must not be overwritten without asking"
        );
        assert_eq!(result, Err(SaveError::ExternallyModified));
    }

    // ----- D8 / D25: mixed line endings are normalised on save -----

    fn regress_mixed_line_endings_round_trip() {
        let cases: &[&[u8]] = &[b"a\r\nb\nc\r\n", b"a\nb\r\nc\n", b"a\rb\nc\n"];
        let mut failures = Vec::new();
        for (i, bytes) in cases.iter().enumerate() {
            let name = format!("m{i}.tex");
            let f = fixture(&format!("mixed-{i}"), &[(&name, bytes)], false, true);
            let ed = f.open(&name);
            let text = ed.document().text();
            assert_eq!(text.as_bytes(), *bytes, "the loader keeps the bytes");
            // Ctrl+S / :w without an edit.
            block_on(ed.document().save()).expect("save");
            let disk = f.disk(&name);
            println!(
                "  {:?} -> {:?}",
                String::from_utf8_lossy(bytes),
                String::from_utf8_lossy(&disk)
            );
            if disk != *bytes {
                failures.push(String::from_utf8_lossy(bytes).into_owned());
            }
        }
        assert!(
            failures.is_empty(),
            "saving without an edit changed these files: {failures:?}"
        );
    }

    // ----- D11 / D24: external changes within the same second go unnoticed -----

    fn regress_external_change_same_second_refused() {
        let f = fixture("same-second", &[], false, true);
        let path = f.path("a.tex");
        // Pin both modification times inside one whole second (100 ms and 600 ms past it), so the
        // case does not depend on how long the load takes on a busy machine.
        let second = UNIX_EPOCH
            + Duration::from_secs(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    .saturating_sub(10),
            );
        let set_mtime = |at: SystemTime| {
            std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(at))
                .unwrap();
        };
        std::fs::write(&path, "mine\n").unwrap();
        set_mtime(second + Duration::from_millis(100));
        let loaded_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let ed = f.open("a.tex");
        // Another program writes the file a moment later (a formatter, git, an agent's sed -i).
        std::fs::write(&path, "theirs, longer\n").unwrap();
        set_mtime(second + Duration::from_millis(600));
        let external_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        println!(
            "  load mtime {:?}, external mtime {:?}",
            loaded_mtime.duration_since(UNIX_EPOCH).unwrap(),
            external_mtime.duration_since(UNIX_EPOCH).unwrap()
        );
        assert_eq!(
            secs(loaded_mtime),
            secs(external_mtime),
            "test setup: both writes in one second"
        );
        assert_ne!(
            loaded_mtime, external_mtime,
            "test setup: the mtime changed"
        );
        ed.buffer().insert(&mut ed.buffer().end_iter(), "typed\n");
        let result = block_on(ed.document().save());
        println!("  save -> {result:?}");
        assert_eq!(
            f.disk_str("a.tex"),
            "theirs, longer\n",
            "the external change must not be overwritten without asking"
        );
        assert_eq!(result, Err(SaveError::ExternallyModified));
    }

    // ----- D12 / D29: typing during a save -----

    fn regress_typing_during_save_writes_a_real_state() {
        let large = std::fs::read(common::fixtures().join("large.tex")).unwrap();
        let mut failures = Vec::new();
        for iterations in [2usize, 5, 10, 20] {
            let f = fixture(
                &format!("save-typing-{iterations}"),
                &[("large.tex", &large)],
                false,
                true,
            );
            let ed = f.open("large.tex");
            let doc = ed.document().clone();
            let buffer = ed.buffer().clone();
            buffer.insert(&mut buffer.start_iter(), "% first\n");
            let at_request = doc.text();
            let save = doc.save();
            let ctx = glib::MainContext::default();
            for _ in 0..iterations {
                ctx.iteration(true);
            }
            // The user keeps typing at both ends of the document while the save runs.
            buffer.insert(&mut buffer.start_iter(), "TOP\n");
            buffer.insert(&mut buffer.end_iter(), "BOTTOM\n");
            let after = doc.text();
            block_on(save).expect("save");
            let disk = std::fs::read_to_string(f.path("large.tex")).unwrap();
            let (is_before, is_after) = (disk == at_request, disk == after);
            println!(
                "  {iterations} iterations: disk==at_request {is_before}, disk==after {is_after}, \
                 TOP {}, BOTTOM {}",
                disk.starts_with("TOP\n"),
                disk.ends_with("BOTTOM\n")
            );
            if !is_before && !is_after {
                failures.push(iterations);
            }
        }
        assert!(
            failures.is_empty(),
            "the saved file matched no state of the buffer (after {failures:?} iterations)"
        );
    }

    // ----- D13: a review edit in Vim insert mode joins the user's undo step -----

    fn regress_review_edit_in_insert_mode_is_own_undo_step() {
        let f = fixture(
            "insert-undo",
            &[("a.tex", b"alpha\nbeta\ngamma\n")],
            true,
            true,
        );
        let ed = f.open("a.tex");
        let doc = ed.document().clone();
        // Insert mode, typing at the end of line 1.
        f.type_keys(&ed, "Axyz");
        assert_eq!(doc.text(), "alphaxyz\nbeta\ngamma\n");
        // A reject (Alt+N or the Changes panel) applies its edit while insert mode is still on.
        doc.apply_edits(
            &[TextEdit {
                range: 14..19,
                text: "GAMMA".into(),
            }],
            Origin::Review,
        )
        .unwrap();
        assert_eq!(doc.text(), "alphaxyz\nbeta\nGAMMA\n");
        f.type_keys(&ed, "\x1bu");
        let text = doc.text();
        println!("  after one u: {text:?}");
        assert!(
            text == "alphaxyz\nbeta\ngamma\n" || text == "alpha\nbeta\nGAMMA\n",
            "one undo step must revert either the review edit or the typing, not both: {text:?}"
        );
    }

    // ----- D14: :w! does nothing -----

    fn regress_colon_w_bang_saves() {
        let f = fixture("w-bang", &[("a.tex", b"one\n")], true, true);
        let ed = f.open("a.tex");
        f.type_keys(&ed, "Otwo\x1b");
        assert!(ed.document().is_dirty());
        f.type_keys(&ed, ":w!\n");
        common::pump_until(TIMEOUT, || !ed.document().is_dirty());
        assert_eq!(f.disk_str("a.tex"), "two\none\n", ":w! must write the file");
        assert!(!ed.document().is_dirty());
    }

    // ----- D15 / D26: a scripted flag without --quit-after-ms keeps the window but drops prompts --

    fn regress_scripted_flag_without_deadline_keeps_prompts() {
        let status = child("scripted_prompts", Duration::from_secs(60));
        assert_eq!(
            status,
            Ok(Some(0)),
            "an interactive window opened with --sidebar must still ask about unsaved changes"
        );
    }

    // ----- D16: Vim J on a whitespace-only last line -----

    fn regress_vim_join_whitespace_last_line_returns() {
        // The child types keys.
        common::require_keymap();
        let status = child("vim_join", Duration::from_secs(30));
        assert_eq!(
            status,
            Ok(Some(0)),
            "GJ on a whitespace-only last line must return"
        );
    }

    // ----- D18: Latin-1 file with an accent near its end -----

    fn regress_latin1_trailing_accent_opens() {
        let f = fixture("latin1-tail", &[("tail.tex", b"% caf\xe9\n")], false, true);
        let result = block_on(f.state.workspace.open(&f.path("tail.tex")));
        match result {
            Ok(doc) => assert_eq!(doc.text(), "% café\n"),
            Err(e) => panic!("a valid Latin-1 file must open: {e}"),
        }
    }

    // ----- D19: an editor that outlives its tab -----

    fn regress_wq_then_discard_does_not_abort() {
        // The child types keys.
        common::require_keymap();
        let status = child("wq_discard", Duration::from_secs(60));
        assert_eq!(
            status,
            Ok(Some(0)),
            "closing a tab while its :wq save runs must not crash or log criticals"
        );
    }

    // ----- D21: NUL in a closed document -----

    fn regress_nul_closed_doc_open_keeps_text() {
        let original = b"a\0b\nsecond line\n";
        let f = fixture("nul", &[("a.tex", original)], false, true);
        let reply = f.agent_edit("a.tex", "second line", "SECOND line");
        if reply.is_error {
            // Refusing the file is fine; it must be left alone.
            assert_eq!(f.disk("a.tex"), original);
            return;
        }
        let doc = f.doc("a.tex");
        let text = doc.text();
        let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            block_on(f.state.open_file(&f.path("a.tex")))
        }));
        println!(
            "  open panicked: {}; text afterwards {:?}",
            opened.is_err(),
            doc.text()
        );
        assert_eq!(
            doc.text(),
            text,
            "opening must not lose the document's text"
        );
        let _ = block_on(doc.save());
        assert_eq!(
            f.disk("a.tex"),
            text.as_bytes(),
            "saving afterwards must not truncate the file"
        );
        assert!(opened.is_ok(), "opening the document panicked");
    }

    // ----- D27: :e! does not revert -----

    fn regress_colon_e_bang_reverts() {
        let f = fixture("e-bang", &[("a.tex", b"line one\nline two\n")], true, true);
        let ed = f.open("a.tex");
        f.type_keys(&ed, "dd");
        assert_eq!(ed.document().text(), "line two\n");
        f.type_keys(&ed, ":e!\n");
        common::pump_until(TIMEOUT, || {
            f.state.active_editor().is_some_and(|e| {
                e.document().text() == "line one\nline two\n" && !e.document().is_dirty()
            })
        });
        let editor = f.state.active_editor().expect("an editor");
        assert_eq!(
            editor.document().text(),
            "line one\nline two\n",
            ":e! must revert the buffer to the file on disk"
        );
        assert!(!editor.document().is_dirty());
    }

    // ----- D31 / D32: the project root falls back to "/" -----

    fn regress_missing_dir_root_is_not_filesystem_root() {
        let dir = common::temp_dir("root-slash");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("victim.tex");
        std::fs::write(&victim, "original\n").unwrap();
        let edits = dir.join("edits.json");
        std::fs::write(
            &edits,
            serde_json::json!([{
                "tool": "edit",
                "file_path": victim,
                "old_string": "original",
                "new_string": "CHANGED BY AGENT",
            }])
            .to_string(),
        )
        .unwrap();
        // The user starts a new paper before creating its directory.
        let main = dir.join("newpaper").join("main.tex");
        let out = Command::new(env!("CARGO_BIN_EXE_lemma"))
            .arg(&main)
            .arg("--apply-as-agent")
            .arg(&edits)
            .args(["--quit-after-ms", "1"])
            .env("LEMMA_CONFIG", "/dev/null")
            .output()
            .expect("run lemma");
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "original\n",
            "an agent edit outside the intended project directory must be refused"
        );
    }

    // ----- saving after the fixes -----

    /// A file whose modification time changed but whose contents did not (`touch`, a checkout of the
    /// same version) is not "changed by another program".
    fn touched_file_still_saves() {
        let f = fixture("touched", &[("a.tex", b"same\n")], false, true);
        let ed = f.open("a.tex");
        bump_mtime(&f.path("a.tex"), 5);
        ed.buffer().insert(&mut ed.buffer().end_iter(), "more\n");
        assert_eq!(block_on(ed.document().save()), Ok(()));
        assert_eq!(f.disk_str("a.tex"), "same\nmore\n");
        // And the next save checks against this write.
        ed.buffer().insert(&mut ed.buffer().end_iter(), "again\n");
        assert_eq!(block_on(ed.document().save()), Ok(()));
        assert_eq!(f.disk_str("a.tex"), "same\nmore\nagain\n");
    }

    fn utf8_bom_round_trips() {
        let f = fixture(
            "bom",
            &[("a.tex", "\u{feff}\\section{A}\r\n".as_bytes())],
            false,
            true,
        );
        let ed = f.open("a.tex");
        ed.buffer().insert(&mut ed.buffer().end_iter(), "x\r\n");
        block_on(ed.document().save()).expect("save");
        assert_eq!(f.disk_str("a.tex"), "\u{feff}\\section{A}\r\nx\r\n");
    }

    fn latin1_save_refuses_unencodable_text() {
        let f = fixture("latin1-arrow", &[("a.tex", b"caf\xe9\n")], false, true);
        let ed = f.open("a.tex");
        assert_eq!(ed.document().charset().as_deref(), Some("ISO-8859-15"));
        ed.buffer()
            .insert(&mut ed.buffer().end_iter(), "\u{2192}\n");
        let result = block_on(ed.document().save());
        assert!(matches!(result, Err(SaveError::Io(_))), "{result:?}");
        assert_eq!(f.disk("a.tex"), b"caf\xe9\n", "nothing written");
        assert!(ed.document().is_dirty());
    }

    fn colon_w_bang_overwrites_external_change() {
        let f = fixture("w-bang-external", &[("a.tex", b"one\n")], true, true);
        let ed = f.open("a.tex");
        std::fs::write(f.path("a.tex"), "theirs\n").unwrap();
        bump_mtime(&f.path("a.tex"), 5);
        f.type_keys(&ed, "Otwo\x1b:w\n");
        common::pump_for(Duration::from_millis(150));
        assert_eq!(f.disk_str("a.tex"), "theirs\n", ":w asks first");
        f.type_keys(&ed, ":w!\n");
        common::pump_until(TIMEOUT, || !ed.document().is_dirty());
        assert_eq!(f.disk_str("a.tex"), "two\none\n", ":w! overwrites");
    }

    fn colon_e_reloads_only_when_clean() {
        let f = fixture("colon-e", &[("a.tex", b"one\n")], true, true);
        let ed = f.open("a.tex");
        // Unsaved changes: `:e` keeps them.
        f.type_keys(&ed, "Otwo\x1b:e\n");
        common::pump_for(Duration::from_millis(150));
        assert_eq!(ed.document().text(), "two\none\n");
        assert!(ed.document().is_dirty());
        // Saved, then changed by another program: `:e` shows the new text.
        f.type_keys(&ed, ":w\n");
        common::pump_until(TIMEOUT, || !ed.document().is_dirty());
        std::fs::write(f.path("a.tex"), "three\n").unwrap();
        f.type_keys(&ed, ":e\n");
        common::pump_until(TIMEOUT, || ed.document().text() == "three\n");
        assert!(!ed.document().is_dirty());
        // The reload is one undo step.
        f.type_keys(&ed, "u");
        assert_eq!(ed.document().text(), "two\none\n");
    }

    // ----- child processes -----

    /// Runs this binary with `LEMMA_REGRESS_D_CHILD=probe`. `Ok(code)` when it exited (`None` for a
    /// signal), `Err` when it was still running after `timeout` (it is killed).
    fn child(probe: &str, timeout: Duration) -> Result<Option<i32>, String> {
        // The real app's interactive window (`scripted_prompts`) saves its session and keeps copies
        // of unsaved text: in a temporary state directory, never the user's.
        let state = common::temp_dir(&format!("child-{probe}-state"));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .env(CHILD_ENV, probe)
            .env("LEMMA_CONFIG", "/dev/null")
            .env("XDG_STATE_HOME", &state)
            .spawn()
            .expect("spawn the child");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("wait for the child") {
                println!("  child {probe}: {status}");
                return Ok(status.code());
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "child {probe} still running after {timeout:?} (hang)"
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    static CHILD_CRITICALS: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn run_child(probe: &str) -> ExitCode {
        if probe != "scripted_prompts" {
            if gtk::init().is_err() {
                println!("SKIP: no display");
                return ExitCode::SUCCESS;
            }
            sourceview5::init();
        }
        glib::log_set_writer_func(|level, fields| {
            if matches!(
                level,
                glib::LogLevel::Error | glib::LogLevel::Critical | glib::LogLevel::Warning
            ) && !common::is_environment_noise(fields)
            {
                CHILD_CRITICALS.fetch_add(1, Ordering::SeqCst);
            }
            glib::log_writer_default(level, fields)
        });
        match probe {
            "vim_join" => child_vim_join(),
            "wq_discard" => child_wq_discard(),
            "scripted_prompts" => child_scripted_prompts(),
            other => panic!("unknown probe {other}"),
        }
    }

    fn child_vim_join() -> ExitCode {
        let f = fixture("child-vim-join", &[("a.tex", b"a\n    ")], true, true);
        let ed = f.open("a.tex");
        type_keys(&f.state, &ed, "G");
        println!("  pressing J on the last line {:?}", ed.document().text());
        type_keys(&f.state, &ed, "J");
        println!("  J returned: {:?}", ed.document().text());
        drop(ed);
        drop(f);
        // More joins that reach a whitespace-only end of the buffer (each would hang), and joins
        // that must still work.
        let cases: &[(&str, &str, Option<&str>)] = &[
            ("a\nb   ", "GJ", Some("a\nb   ")),
            ("a\nb\n  ", "GkJ", Some("a\nb\n  ")),
            ("a\n  ", "GVJ", Some("a\n  ")),
            ("a\n\t", "G3J", Some("a\n\t")),
            ("a\nb\n", "ggJ", Some("a b\n")),
            ("a\n  ", "GfJ\x1b", None),
        ];
        for (text, keys, expected) in cases {
            let f = fixture(
                "child-vim-join-more",
                &[("a.tex", text.as_bytes())],
                true,
                true,
            );
            let ed = f.open("a.tex");
            println!("  {text:?}: typing {keys:?}");
            type_keys(&f.state, &ed, keys);
            let result = ed.document().text();
            println!("    -> {result:?}");
            if let Some(expected) = expected
                && result != *expected
            {
                println!("    expected {expected:?}");
                return ExitCode::from(6);
            }
        }
        ExitCode::SUCCESS
    }

    fn child_wq_discard() -> ExitCode {
        let large = std::fs::read(common::fixtures().join("large.tex")).unwrap();
        // Three copies: a save that takes long enough to close the tab meanwhile.
        let big: Vec<u8> = [&large[..], &large[..], &large[..]].concat();
        let f = fixture("child-wq-discard", &[("big.tex", &big)], true, false);
        let ed = f.open("big.tex");
        type_keys(&f.state, &ed, "ix\x1b");
        type_keys(&f.state, &ed, ":wq\n");
        // The save runs; the user closes the tab (Ctrl+W) and picks Discard meanwhile.
        f.state
            .tab_view
            .close_page(&f.state.tab_view.page(ed.widget()));
        f.answer("discard");
        common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
        drop(ed);
        let path = f.path("big.tex");
        common::pump_until(TIMEOUT, || {
            std::fs::read(&path).is_ok_and(|b| b.first() == Some(&b'x'))
        });
        common::pump_for(Duration::from_millis(150));
        let criticals = CHILD_CRITICALS.load(Ordering::SeqCst);
        println!("  survived; {criticals} GLib warnings/criticals");
        if criticals == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(4)
        }
    }

    /// Runs the real app with `--sidebar changes` (a "scripted" flag) but no `--quit-after-ms`: the
    /// window stays open for normal editing. Types into it and closes the window; exits 0 when the
    /// unsaved-changes dialog appears, 3 when the window closed without asking.
    fn child_scripted_prompts() -> ExitCode {
        use lemma_app::cli::{Options, Parsed};
        let dir = common::temp_dir("child-scripted");
        let main = dir.join("main.tex");
        std::fs::write(&main, "hello\n").unwrap();
        // `LEMMA_REGRESS_D_CONTROL=1` runs the control case without the flag (the dialog appears).
        let mut args = vec![main.clone().into_os_string()];
        if std::env::var_os("LEMMA_REGRESS_D_CONTROL").is_none() {
            args.extend(["--sidebar".into(), "changes".into()]);
        }
        let Ok(Parsed::Run(options)) = Options::parse(args) else {
            panic!("options");
        };
        let started = Instant::now();
        let closed_at = std::cell::Cell::new(None::<Instant>);
        glib::timeout_add_local(Duration::from_millis(50), move || {
            let window = gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|w| w.downcast::<adw::ApplicationWindow>().ok())
                .find(|w| w.is_visible());
            let Some(window) = window else {
                return glib::ControlFlow::Continue;
            };
            if closed_at.get().is_none() {
                let Some(view) = find_view(window.upcast_ref()).filter(|v| v.is_mapped()) else {
                    return glib::ControlFlow::Continue;
                };
                let buffer = view.buffer();
                if buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .is_empty()
                {
                    return glib::ControlFlow::Continue;
                }
                buffer.insert(&mut buffer.start_iter(), "UNSAVED WORK ");
                closed_at.set(Some(Instant::now()));
                println!("  typed into the window; closing it");
                window.close();
                return glib::ControlFlow::Continue;
            }
            if window.visible_dialog().is_some() {
                println!("  the unsaved-changes dialog appeared");
                std::process::exit(0);
            }
            if closed_at
                .get()
                .is_some_and(|t| t.elapsed() > Duration::from_secs(3))
            {
                println!("  the window is open but no dialog appeared");
                std::process::exit(5);
            }
            glib::ControlFlow::Continue
        });
        let _ = lemma_app::app::run(options, started);
        println!("  the window closed without asking about the unsaved changes");
        ExitCode::from(3)
    }

    /// The first `sourceview5::View` under `widget`.
    fn find_view(widget: &gtk::Widget) -> Option<sourceview5::View> {
        if let Ok(view) = widget.clone().downcast::<sourceview5::View>() {
            return Some(view);
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(view) = find_view(&c) {
                return Some(view);
            }
            child = c.next_sibling();
        }
        None
    }
}

mod keys_tests {
    //! The key layer and Lemma's Vim bindings (WP2.10, ARCHITECTURE §4.3, risk §9.3).
    //!
    //! Two kinds of tests:
    //!
    //! - **In-process**, as in M1: a key press is emulated the way GTK delivers it — the key layer
    //!   first ([`keys::dispatch`]), then Vim (`gtk_im_context_filter_key`, which builds the same
    //!   events a keyboard produces), then, for a printable character Vim lets through, the text
    //!   view's insertion.
    //! - **Real input** (`layer_runs_before_vim_on_real_key_events`): GTK cannot inject events, so the
    //!   test starts a private `gtk4-broadwayd` (its own display and loopback port, so no other test
    //!   window can receive the keys), runs this binary again as a child on that display, and the
    //!   child sends key events through the daemon's browser protocol (a WebSocket on 127.0.0.1).
    //!   They take GDK's real path: application accelerators, then the capture phase from the window
    //!   down — the layer's controller on the scrolled window, Vim's controller on the view — then
    //!   the text view. This is the evidence for the key ordering the app relies on.
    //!
    //! No test can start a real agent: the fixture's configuration points at no adapter, the window
    //! has no `Paths`, and the agent scenario does not exist.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_keys`.

    use super::{broadway_input, common};

    use adw::prelude::*;
    use gtk::gdk;
    use lemma_agent::{AgentEvent, EditorRequest, ToolReply};
    use lemma_app::agent::{AgentState, SentPrompt};
    use lemma_app::agent_edits;
    use lemma_app::diagnostics_panel::Problem;
    use lemma_app::editor::keys::{self, KeyEvent};
    use lemma_app::editor::{Editor, TexView, VimMode};
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::Config;
    use lemma_core::{DiagSource, ProjectRoot, Severity};
    use std::cell::RefCell;
    use std::future::Future;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    pub(super) fn real_input_child() {
        real_input::child();
    }

    pub(super) const TESTS: &[common::Test] = &[
        (
            "layer_runs_before_vim_on_real_key_events",
            real_input::parent,
        ),
        (
            "bracket_h_in_normal_mode_moves_between_hunks",
            bracket_h_moves_between_hunks,
        ),
        (
            "bracket_h_in_insert_mode_types_the_characters",
            bracket_h_in_insert_mode_types,
        ),
        (
            "bracket_e_goes_to_the_next_and_previous_problem",
            bracket_e_goes_to_problems,
        ),
        (
            "tab_in_insert_mode_reaches_the_snippet_handler_before_vim",
            tab_reaches_snippet_handler_first,
        ),
        ("chords_work_in_every_mode", chords_work_in_every_mode),
        ("ga_and_gr_decide_the_hunk_at_the_cursor", ga_gr_decide),
        ("counts_repeat_the_review_bindings", counts_repeat_bindings),
        (
            "held_keys_reach_vim_when_no_binding_matches",
            held_keys_reach_vim,
        ),
        (
            "pending_vim_commands_take_the_keys",
            pending_vim_commands_take_the_keys,
        ),
        (
            "space_a_and_remapped_bindings_run_their_actions",
            space_a_and_remapping,
        ),
        (
            "bindings_follow_the_vim_toggle_and_tab_close",
            bindings_follow_vim_toggle,
        ),
        ("ex_commands_with_counts", ex_commands_with_counts),
        (
            "ex_agent_commands_reach_the_agent",
            ex_agent_commands_reach_the_agent,
        ),
        (
            "insert_mode_ctrl_w_deletes_the_word_before_the_cursor",
            ctrl_w_deletes_the_word_before_the_cursor,
        ),
    ];

    /// Vim's insert-mode Ctrl-W, which GtkSourceView 5.20 lacks (Lemma gives Ctrl+W to Vim while it
    /// is on, see the real-input test): the blanks before the cursor and the word before them, a
    /// run of other characters as a word of its own, the line break at a line start.
    fn ctrl_w_deletes_the_word_before_the_cursor() {
        let f = fixture("ctrl-w", &main_files());
        let buffer = f.editor.buffer();
        for (text, at, expected) in [
            ("line 1 foo bar", 14, "line 1 foo "),
            ("line 1 foo   ", 13, "line 1 "),
            ("x = \\frac", 10, "x = \\"),
            ("x = \\", 5, "x = "),
            ("a_b2 c", 4, " c"),
            ("ab\ncd", 3, "abcd"),
            // A Windows line break goes whole, and an accent with its letter.
            ("ab\r\ncd", 4, "abcd"),
            ("x cafe\u{301}", 7, "x "),
            ("", 0, ""),
        ] {
            buffer.set_text(text);
            buffer.place_cursor(&buffer.iter_at_offset(at));
            keys::delete_word_before_cursor(f.view());
            assert_eq!(f.text(), expected, "{text:?} at {at}");
        }
    }

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    // ----- fixture -----

    struct Fixture {
        state: Rc<WindowState>,
        editor: Rc<Editor>,
        dir: PathBuf,
        /// Activations of the stand-in actions (`agent-focus`, `agent-inline-edit`, `test-*`).
        actions: Rc<RefCell<Vec<String>>>,
    }

    /// Twelve numbered lines; [`Fixture::with_hunks`] has the agent change lines 2, 6 and 10.
    const MAIN: &str = "line 0\nline 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\n\
                        line 9\nline 10\nline 11\n";

    fn fixture(name: &str, files: &[(&str, &str)]) -> Fixture {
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
        config.build.on_agent_turn_end = false;
        config.editor.vim = true;
        // Never a real agent: no adapter can be found here (and the window has no `Paths`).
        config.agent.node = "/nonexistent/lemma-test/node".into();
        config.agent.claude = "/nonexistent/lemma-test/claude".into();
        config.agent.adapter_dir = dir.join(".no-adapter");
        let app = common::application();
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let state = WindowState::new(&app, Rc::new(config), None, ws, true);
        // What the application does at start-up (F10 and the other default accelerators).
        lemma_app::app::set_accels(&app, &state.config.keys);
        state.window.set_default_size(900, 700);
        state.pdf_pane.set_visible(false);
        if let Some(agent) = state.agent_controller() {
            agent.set_scenario(Some(dir.join("no-such-scenario.json")));
        }
        let actions: Rc<RefCell<Vec<String>>> = Rc::default();
        // Stand-ins for WP2.5's actions, so the tests see exactly when they run.
        for name in [
            "agent-focus",
            "agent-inline-edit",
            "test-one",
            "test-two",
            "test-three",
        ] {
            let action = gio::SimpleAction::new(name, None);
            let log = actions.clone();
            action.connect_activate(move |_, _| log.borrow_mut().push(name.to_owned()));
            state.window.add_action(&action);
        }
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        let editor = block_on(state.open_file(&dir.join(files[0].0))).expect("open");
        // The view is its window's focus widget. (Not `has_focus`, which also needs the window to be
        // the active one: on the shared Broadway display other test processes' windows compete.)
        common::pump_until(TIMEOUT, || editor.view().is_focus());
        Fixture {
            state,
            editor,
            dir,
            actions,
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.state.window.destroy();
            common::pump_for(Duration::from_millis(20));
        }
    }

    /// The key value and modifiers of one key name in Vim notation (`]`, `<Space>`, `<C-k>`).
    fn key_of(name: &str) -> (gdk::Key, gdk::ModifierType) {
        let Some(inner) = name.strip_prefix('<').and_then(|n| n.strip_suffix('>')) else {
            return (
                keyval(name.chars().next().unwrap()),
                gdk::ModifierType::empty(),
            );
        };
        let mut state = gdk::ModifierType::empty();
        let mut rest = inner;
        loop {
            if let Some(r) = rest.strip_prefix("C-") {
                state |= gdk::ModifierType::CONTROL_MASK;
                rest = r;
            } else if let Some(r) = rest.strip_prefix("M-") {
                state |= gdk::ModifierType::ALT_MASK;
                rest = r;
            } else {
                break;
            }
        }
        let key = match rest {
            "Space" => gdk::Key::space,
            "Esc" => gdk::Key::Escape,
            "CR" => gdk::Key::Return,
            "Tab" => gdk::Key::Tab,
            "BS" => gdk::Key::BackSpace,
            "lt" => gdk::Key::less,
            "F10" => gdk::Key::F10,
            one if one.chars().count() == 1 => keyval(one.chars().next().unwrap()),
            other => panic!("no test key for <{other}>"),
        };
        (key, state)
    }

    fn keyval(c: char) -> gdk::Key {
        // `gdk::Key` has no safe constructor from a keyval; it is a `u32` GValue.
        gdk::unicode_to_keyval(u32::from(c))
            .to_value()
            .get::<gdk::Key>()
            .expect("a keyval")
    }

    impl Fixture {
        fn view(&self) -> &TexView {
            self.editor.view()
        }

        /// Presses the keys of `notation` (Vim notation, see `keys::parse_keys`) one by one, as GTK
        /// would deliver them (see the module docs), running the main loop briefly after each.
        fn keys(&self, notation: &str) {
            if notation.is_empty() {
                return;
            }
            for name in keys::parse_keys(notation).expect("key notation") {
                self.press(&name);
            }
        }

        /// One key press: the key layer, then Vim, then the text view.
        fn press(&self, name: &str) {
            common::require_keymap();
            let (keyval, state) = key_of(name);
            let display = WidgetExt::display(&self.state.window);
            let key = display
                .map_keyval(keyval)
                .and_then(|keys| keys.into_iter().min_by_key(gdk::KeymapKey::level))
                .unwrap_or_else(|| panic!("no keycode for {name}"));
            let state = if key.level() > 0 {
                state | gdk::ModifierType::SHIFT_MASK
            } else {
                state
            };
            let event = KeyEvent {
                keyval,
                keycode: key.keycode(),
                state,
                vim: self.editor.vim().is_some(),
            };
            if keys::dispatch(self.view(), &event) == glib::Propagation::Proceed
                && !self.editor.vim_blocks_key(keyval, state)
            {
                let consumed = self
                    .editor
                    .vim()
                    .is_some_and(|im| common::feed_vim_key(&im, self.view(), keyval, state));
                let modified =
                    state.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
                if !consumed && !modified {
                    // What the text view does with a key nobody consumed.
                    let text = match keyval {
                        gdk::Key::Return => Some('\n'),
                        k => k.to_unicode().filter(|c| !c.is_control()),
                    };
                    if let Some(c) = text {
                        self.editor
                            .buffer()
                            .insert_interactive_at_cursor(&c.to_string(), true);
                    }
                }
            }
            common::pump_for(Duration::from_millis(3));
        }

        /// `keys` straight to Vim, as if there were no key layer (for comparisons).
        fn vim_alone(&self, notation: &str) {
            let im = self.editor.vim().expect("Vim is on");
            for name in keys::parse_keys(notation).expect("key notation") {
                let (keyval, state) = key_of(&name);
                if !common::feed_vim_key(&im, self.view(), keyval, state)
                    && let Some(c) = keyval.to_unicode().filter(|c| !c.is_control())
                {
                    self.editor
                        .buffer()
                        .insert_interactive_at_cursor(&c.to_string(), true);
                }
                common::pump_for(Duration::from_millis(3));
            }
        }

        /// Back to normal mode with `text`.
        fn reset(&self, text: &str) {
            self.keys("<Esc><Esc>");
            if self.text() != text {
                self.editor.buffer().set_text(text);
            }
            assert_eq!(self.mode(), VimMode::Normal);
        }

        fn text(&self) -> String {
            self.editor.document().text()
        }

        fn mode(&self) -> VimMode {
            self.editor.vim_status().expect("Vim is on").mode
        }

        fn vim_command(&self) -> String {
            self.editor.vim_status().expect("Vim is on").command
        }

        /// 0-based (line, column) of the cursor.
        fn cursor(&self) -> (u32, u32) {
            let (line, col) = self.editor.cursor_position();
            (line - 1, col - 1)
        }

        fn set_cursor(&self, line: i32, col: i32) {
            let buffer = self.editor.buffer();
            let iter = buffer.iter_at_line_offset(line, col).expect("a position");
            buffer.place_cursor(&iter);
        }

        fn agent(&self, req: EditorRequest) -> ToolReply {
            block_on(agent_edits::apply(&self.state.workspace, 1, req))
        }

        /// An agent edit of `file`.
        fn agent_edit(&self, file: &str, old: &str, new: &str) {
            let reply = self.agent(EditorRequest::Edit {
                path: file.into(),
                old_string: old.into(),
                new_string: new.into(),
                replace_all: false,
            });
            assert!(!reply.is_error, "agent edit failed: {reply:?}");
            common::pump_for(Duration::from_millis(20));
        }

        fn doc(&self, file: &str) -> lemma_app::document::DocRef {
            let path = lemma_app::workspace::normalize(&self.dir.join(file));
            self.state
                .workspace
                .get(&path)
                .unwrap_or_else(|| panic!("{file} is not in the workspace"))
        }

        fn hunk_starts(&self, file: &str) -> Vec<u32> {
            self.doc(file)
                .review
                .borrow()
                .as_ref()
                .map(|r| r.hunks().iter().map(|h| h.cur_lines.start).collect())
                .unwrap_or_default()
        }

        /// The agent changes lines 2, 6 and 10 of `main.tex`.
        fn with_hunks(&self) {
            self.agent_edit("main.tex", "line 2\n", "LINE TWO\n");
            self.agent_edit("main.tex", "line 6\n", "LINE SIX\n");
            self.agent_edit("main.tex", "line 10\n", "LINE TEN\n");
            common::pump_until(TIMEOUT, || self.hunk_starts("main.tex") == [2, 6, 10]);
        }

        /// The agent changes line 1 of a new closed document `z.tex` (after `main.tex` in review
        /// order).
        fn with_second_file(&self) {
            std::fs::write(self.dir.join("z.tex"), "zero\none\n").unwrap();
            self.agent_edit("z.tex", "one\n", "ONE\n");
            common::pump_until(TIMEOUT, || self.hunk_starts("z.tex") == [1]);
        }

        /// Runs the main loop until `done`; on a timeout, fails with the editor's state.
        fn wait(&self, what: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + TIMEOUT;
            while !done() {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}: cursor {:?}, Vim {:?}, active {:?}, hunks {:?}, \
                     text {:?}",
                    self.cursor(),
                    self.editor.vim_status(),
                    self.state
                        .active_editor()
                        .map(|e| e.document().path().to_owned()),
                    self.hunk_starts("main.tex"),
                    self.text()
                );
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn wait_cursor_line(&self, line: u32) {
            self.wait(&format!("the cursor on line {line}"), || {
                self.cursor().0 == line
            });
        }

        fn wait_active(&self, file: &str) {
            self.wait(&format!("{file} in the active tab"), || {
                self.state
                    .active_editor()
                    .is_some_and(|e| e.document().path().ends_with(file))
            });
        }

        /// Back to `main.tex`'s tab with the focus in its view.
        fn back_to_main(&self) {
            self.state.select_editor(&self.editor);
            self.wait("the focus in main.tex", || self.view().is_focus());
        }

        fn actions(&self) -> Vec<String> {
            self.actions.borrow().clone()
        }
    }

    fn main_files() -> Vec<(&'static str, &'static str)> {
        vec![("main.tex", MAIN)]
    }

    fn edited_main() -> String {
        MAIN.replace("line 2\n", "LINE TWO\n")
            .replace("line 6\n", "LINE SIX\n")
            .replace("line 10\n", "LINE TEN\n")
    }

    // ----- in-process tests -----

    fn bracket_h_moves_between_hunks() {
        let f = fixture("bracket-h", &main_files());
        f.with_hunks();
        f.set_cursor(0, 0);
        assert_eq!(f.mode(), VimMode::Normal);
        f.keys("]");
        assert_eq!(
            f.state.status.vim_command.text(),
            "]",
            "the held key shows in the status bar"
        );
        assert_eq!(f.vim_command(), "", "Vim never saw the ]");
        f.keys("h");
        f.wait_cursor_line(2);
        assert_eq!(f.state.status.vim_command.text(), "");
        for (keys, line) in [("]h", 6), ("]h", 10), ("]h", 2), ("[h", 10), ("[h", 6)] {
            f.keys(keys);
            f.wait_cursor_line(line);
        }
        assert_eq!(f.mode(), VimMode::Normal);
        assert_eq!(f.vim_command(), "");
        assert_eq!(f.text(), edited_main(), "navigation changes no text");

        // Across files: the next file with hunks is opened.
        f.with_second_file();
        f.set_cursor(10, 0);
        f.keys("]h");
        f.wait_active("z.tex");
        let z = f.state.active_editor().unwrap();
        common::pump_until(TIMEOUT, || z.cursor_position().0 == 2);
    }

    fn bracket_h_in_insert_mode_types() {
        let f = fixture("insert-h", &main_files());
        f.with_hunks();
        f.set_cursor(0, 0);
        f.keys("i]h<Esc>");
        assert_eq!(f.mode(), VimMode::Normal);
        assert!(f.text().starts_with("]hline 0\n"), "{:?}", f.text());
        assert_eq!(f.cursor().0, 0, "no hunk navigation");
        // With Vim off, `]h` is plain typing too.
        f.state.set_vim_enabled(false);
        let event = keys::event_for(
            &f.editor,
            gdk::Key::bracketright,
            gdk::ModifierType::empty(),
        );
        assert_eq!(keys::dispatch(f.view(), &event), glib::Propagation::Proceed);
    }

    /// `]e` / `[e` (`[vim.normal]` defaults: next and previous build problem) go from the cursor to
    /// the problems in the Problems page's order, around the end. Vim has no `]e` or `[e`
    /// (GtkSourceView's Vim drops the bracket and moves to the end of the word, as `e` alone does),
    /// so the bindings take no Vim command.
    fn bracket_e_goes_to_problems() {
        let f = fixture("bracket-e", &main_files());
        for keys in ["]e", "[e"] {
            f.set_cursor(4, 2);
            f.vim_alone(keys);
            let alone = (f.text(), f.cursor(), f.mode(), f.vim_command());
            f.set_cursor(4, 2);
            f.vim_alone("e");
            assert_eq!(
                (f.text(), f.cursor(), f.mode(), f.vim_command()),
                alone,
                "{keys}"
            );
        }
        let path = lemma_app::workspace::normalize(&f.dir.join("main.tex"));
        let problem = |line| Problem {
            path: path.clone(),
            line: Some(line),
            severity: Severity::Error,
            message: "Undefined control sequence.".into(),
            context: None,
            source: DiagSource::Tex,
        };
        let panel = f.state.build.get().unwrap().diagnostics();
        // 1-based lines: the cursor goes to the 0-based lines 3 and 9.
        panel.set(vec![problem(4), problem(10)], &path);
        f.set_cursor(0, 0);
        for (keys, line) in [("]e", 3), ("]e", 9), ("]e", 3), ("[e", 9), ("[e", 3)] {
            f.keys(keys);
            f.wait_cursor_line(line);
        }
        assert_eq!(f.mode(), VimMode::Normal);
        assert_eq!(f.vim_command(), "");
        assert_eq!(f.text(), MAIN, "navigation changes no text");
    }

    fn tab_reaches_snippet_handler_first() {
        let f = fixture("tab", &main_files());
        type Seen = Rc<RefCell<Vec<(gdk::Key, VimMode, String)>>>;
        let seen: Seen = Rc::default();
        let log = seen.clone();
        let ed = Rc::downgrade(&f.editor);
        // At the snippet driver's priority (just above, so a snippet handler that stops Tab itself
        // cannot hide it from the probe).
        let id = keys::register(
            f.view(),
            keys::PRIORITY_SNIPPETS + 1,
            move |event: &KeyEvent, mode: VimMode| {
                let text = ed
                    .upgrade()
                    .map(|e| e.document().text())
                    .unwrap_or_default();
                log.borrow_mut().push((event.keyval, mode, text));
                if event.keyval == gdk::Key::Tab && mode == VimMode::Insert {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            },
        )
        .unwrap();
        f.set_cursor(0, 0);
        f.keys("i");
        let before = f.text();
        f.keys("<Tab>");
        assert_eq!(
            f.text(),
            before,
            "the stopped Tab reached neither Vim nor the view"
        );
        assert_eq!(f.mode(), VimMode::Insert);
        let last = seen.borrow().last().cloned().unwrap();
        assert_eq!(last, (gdk::Key::Tab, VimMode::Insert, before));
        // The snippet priority runs before the Vim bindings: a `]` that the bindings hold went
        // through the probe first.
        f.keys("<Esc>");
        seen.borrow_mut().clear();
        f.keys("]");
        assert_eq!(seen.borrow()[0].0, gdk::Key::bracketright);
        assert_eq!(f.state.status.vim_command.text(), "]");
        f.keys("<Esc>");
        assert_eq!(f.state.status.vim_command.text(), "");
        keys::unregister(f.view(), id);
    }

    fn chords_work_in_every_mode() {
        let f = fixture("chords", &main_files());
        f.with_hunks();
        let app = &f.state.app;
        for (action, accel) in [
            ("win.review-next", "<Alt>bracketright"),
            ("win.review-prev", "<Alt>bracketleft"),
            ("win.review-accept", "<Alt>y"),
            ("win.review-reject", "<Alt>n"),
            ("win.toggle-agent", "F10"),
            ("win.agent-inline-edit", "<Control>k"),
        ] {
            assert!(
                app.accels_for_action(action).iter().any(|a| a == accel),
                "{action} has {accel}: {:?}",
                app.accels_for_action(action)
            );
        }
        // Accelerators run before the key layer and Vim (checked on real key events in
        // `layer_runs_before_vim_on_real_key_events`). Here: their actions work in every mode and
        // leave the mode and the text alone.
        let mut line = 0;
        for (enter, mode) in [
            ("", VimMode::Normal),
            ("i", VimMode::Insert),
            ("v", VimMode::Visual),
            ("V", VimMode::VisualLine),
        ] {
            f.keys("<Esc>");
            f.set_cursor(line, 0);
            f.keys(enter);
            assert_eq!(f.mode(), mode);
            let before = f.text();
            WidgetExt::activate_action(&f.state.window, "win.review-next", None).unwrap();
            let next = [2, 6, 10].into_iter().find(|s| *s > line).unwrap_or(2);
            f.wait_cursor_line(u32::try_from(next).unwrap());
            line = next;
            WidgetExt::activate_action(&f.state.window, "win.agent-inline-edit", None).unwrap();
            assert_eq!(f.mode(), mode, "{mode:?} is kept");
            assert_eq!(f.text(), before);
        }
        f.keys("<Esc>");
        let inline = f
            .actions()
            .iter()
            .filter(|a| *a == "agent-inline-edit")
            .count();
        assert_eq!(inline, 4, "{:?}", f.actions());
    }

    fn ga_gr_decide() {
        let f = fixture("ga-gr", &main_files());
        f.with_hunks();
        f.set_cursor(2, 0);
        f.keys("ga");
        common::pump_until(TIMEOUT, || f.hunk_starts("main.tex") == [6, 10]);
        assert!(
            f.text().contains("LINE TWO\n"),
            "accept keeps the agent's text"
        );
        f.wait_cursor_line(6);
        f.keys("gr");
        common::pump_until(TIMEOUT, || f.hunk_starts("main.tex") == [10]);
        assert!(
            f.text().contains("line 6\n"),
            "reject restores the baseline"
        );
        f.wait_cursor_line(10);
        assert_eq!(f.mode(), VimMode::Normal);
        assert_eq!(f.vim_command(), "");
        // Alt+U reverts the last decision, as after the chords.
        WidgetExt::activate_action(&f.state.window, "win.review-undo", None).unwrap();
        common::pump_until(TIMEOUT, || f.hunk_starts("main.tex") == [6, 10]);
        // No hunk at the cursor: nothing is decided.
        f.set_cursor(0, 0);
        f.keys("ga");
        common::pump_for(Duration::from_millis(30));
        assert_eq!(f.hunk_starts("main.tex"), [6, 10]);
    }

    fn counts_repeat_bindings() {
        let f = fixture("counts", &main_files());
        f.with_hunks();
        f.set_cursor(0, 0);
        f.keys("2");
        assert_eq!(f.vim_command(), "2");
        f.keys("]");
        assert_eq!(f.state.status.vim_command.text(), "2]");
        f.keys("h");
        f.wait_cursor_line(6);
        assert_eq!(f.vim_command(), "", "the count is cleared in Vim");
        f.keys("x");
        assert_eq!(
            f.text().lines().nth(6),
            Some("INE SIX"),
            "x deletes one character, not two"
        );
        f.keys("u");
        assert_eq!(f.text(), edited_main());
        f.keys("3[h");
        f.wait_cursor_line(6);
        f.keys("4]h");
        f.wait_cursor_line(10);

        // `2ga` decides two hunks as two Alt+Y would: the one at the cursor, then the next one
        // (wrapping within the file), and moves to the one after them.
        f.set_cursor(6, 0);
        f.keys("2ga");
        common::pump_until(TIMEOUT, || f.hunk_starts("main.tex") == [2]);
        f.wait_cursor_line(2);
        assert!(f.text().contains("LINE SIX\n") && f.text().contains("LINE TEN\n"));
        f.keys("9gr");
        common::pump_until(TIMEOUT, || f.hunk_starts("main.tex").is_empty());
        assert!(f.text().contains("line 2\n"), "{}", f.text());
        assert_eq!(f.vim_command(), "");
    }

    fn held_keys_reach_vim() {
        let f = fixture("held", &main_files());
        // Sequences that start like a binding but are not one end exactly as they do in Vim alone:
        // the held keys are given to Vim in order, with the count Vim had.
        for (line, col, keys) in [
            (5, 3, "gg"),
            (5, 3, "gj"),
            (5, 3, "2gjx"),
            (1, 0, "<Space>x"),
            (3, 0, "2<Space>x"),
            (3, 0, "<Space><Space>x"),
            (4, 2, "]]x"),
            (4, 2, "[x"),
            (4, 2, "g<Space>x"),
            (4, 2, "gex"),
            (0, 0, "g]"),
        ] {
            let start = f.text();
            let alone = {
                f.set_cursor(line, col);
                f.vim_alone(keys);
                let result = (f.text(), f.cursor(), f.mode());
                f.reset(&start);
                result
            };
            f.set_cursor(line, col);
            f.keys(keys);
            assert_eq!(
                (f.text(), f.cursor(), f.mode()),
                alone,
                "{keys:?} through the layer"
            );
            assert_eq!(
                f.state.status.vim_command.text(),
                f.vim_command(),
                "{keys:?}: nothing is held"
            );
            f.reset(&start);
        }
        // `<Space>` alone moves right after the timeout.
        f.set_cursor(1, 0);
        f.keys("<Space>");
        let held_at = Instant::now();
        assert_eq!(f.cursor(), (1, 0), "held");
        assert_eq!(f.state.status.vim_command.text(), "<Space>");
        f.wait("the timeout", || f.cursor() == (1, 1));
        assert!(held_at.elapsed() >= keys::SEQUENCE_TIMEOUT - Duration::from_millis(100));
        assert_eq!(f.state.status.vim_command.text(), "");
        // Modifier keys do not end a held sequence.
        f.set_cursor(4, 0);
        f.keys("g");
        let shift = KeyEvent {
            keyval: gdk::Key::Shift_L,
            keycode: 0,
            state: gdk::ModifierType::empty(),
            vim: true,
        };
        assert_eq!(keys::dispatch(f.view(), &shift), glib::Propagation::Proceed);
        assert_eq!(f.state.status.vim_command.text(), "g");
        f.keys("g");
        assert_eq!(f.cursor(), (0, 0));
    }

    fn pending_vim_commands_take_the_keys() {
        let f = fixture(
            "pending",
            &[("main.tex", "a]b]c\nline 1\nline 2\nline 3\n")],
        );
        f.agent_edit("main.tex", "line 2\n", "LINE 2\n");
        common::pump_until(TIMEOUT, || f.hunk_starts("main.tex") == [2]);
        f.set_cursor(0, 0);
        // `f]` finds the bracket instead of starting `]h`.
        f.keys("f]");
        assert_eq!(f.cursor(), (0, 1));
        // `r]` replaces with a bracket at once, although Vim does not show the pending `r`.
        f.keys("lr]");
        assert!(f.text().starts_with("a]]]c\n"), "{:?}", f.text());
        assert_eq!(f.state.status.vim_command.text(), "", "nothing held");
        f.keys("2r[");
        assert!(f.text().starts_with("a][[c\n"), "{:?}", f.text());
        // `y<Space>` yanks a character (the space is `y`'s motion), then `a` appends: no agent.
        f.set_cursor(0, 0);
        f.keys("y<Space>a");
        assert_eq!(f.mode(), VimMode::Insert);
        assert!(f.actions().is_empty(), "{:?}", f.actions());
        f.keys("<Esc>");
        // An operator takes `]` as the start of its motion (no hunk navigation).
        f.set_cursor(1, 0);
        f.keys("d]");
        f.keys("<Esc>");
        assert_eq!(f.cursor().0, 1);
        assert_eq!(f.mode(), VimMode::Normal);
        // Visual mode: `]h` is not a binding there.
        f.keys("v]h<Esc>");
        assert_eq!(f.cursor().0, 1, "no navigation in visual mode");
        // The command line: typed into the command.
        f.keys(":]h");
        assert_eq!(f.vim_command(), ":]h");
        f.keys("<Esc>");
        assert_eq!(f.mode(), VimMode::Normal);
        assert_eq!(f.hunk_starts("main.tex"), [2]);
    }

    fn space_a_and_remapping() {
        let f = fixture("space-a", &main_files());
        f.with_hunks();
        f.set_cursor(0, 0);
        f.keys("<Space>a");
        common::pump_until(TIMEOUT, || f.actions() == ["agent-focus"]);
        assert_eq!(f.cursor(), (0, 0), "the space did not move the cursor");
        assert_eq!(f.text(), edited_main(), "`a` did not append");
        assert_eq!(f.mode(), VimMode::Normal);

        // `[vim.normal]` overrides, reloaded live: `gr` removed, `<Space>a` remapped, new sequences,
        // and an action that does not exist.
        let mut config = (*f.state.config.get()).clone();
        for (keys, action) in [
            ("gr", ""),
            ("<Space>a", "win.test-one"),
            ("<Space>b", "win.test-two"),
            ("<C-x>", "win.test-three"),
            ("zq", "win.no-such-action"),
        ] {
            config.vim.normal.insert(keys.into(), action.into());
        }
        f.state.set_config(Rc::new(config));
        f.actions.borrow_mut().clear();
        f.keys("<Space>a<Space>b<C-x>");
        common::pump_until(TIMEOUT, || {
            f.actions() == ["test-one", "test-two", "test-three"]
        });
        assert_eq!(f.text(), edited_main(), "Vim's Ctrl+X did not run");
        // `gr` is Vim's again: the hunk at the cursor stays.
        f.set_cursor(2, 0);
        f.keys("gr");
        f.keys("<Esc>");
        common::pump_for(Duration::from_millis(30));
        assert_eq!(f.hunk_starts("main.tex"), [2, 6, 10]);
        // An action that does not exist only shows a toast.
        f.keys("zq");
        common::pump_for(Duration::from_millis(30));
        assert_eq!(f.mode(), VimMode::Normal);
        // A bad key in the configuration skips that entry (with a toast); the others still work.
        let mut config = (*f.state.config.get()).clone();
        config
            .vim
            .normal
            .insert("<Leader>x".into(), "win.test-one".into());
        f.state.set_config(Rc::new(config));
        f.actions.borrow_mut().clear();
        f.keys("<Space>b");
        common::pump_until(TIMEOUT, || f.actions() == ["test-two"]);
    }

    fn bindings_follow_vim_toggle() {
        let f = fixture("toggle", &main_files());
        f.with_hunks();
        let layer = f.view().key_layer().unwrap();
        let with_vim = layer.len();
        assert!(
            with_vim >= 1,
            "the binding handler is registered while Vim is on"
        );
        // A held key is dropped when Vim goes off.
        f.set_cursor(0, 0);
        f.keys("]");
        f.state.set_vim_enabled(false);
        assert!(layer.len() < with_vim, "and removed while it is off");
        assert_eq!(f.state.status.vim_command.text(), "");
        let event = keys::event_for(
            &f.editor,
            gdk::Key::bracketright,
            gdk::ModifierType::empty(),
        );
        assert_eq!(keys::dispatch(f.view(), &event), glib::Propagation::Proceed);
        f.state.set_vim_enabled(true);
        assert_eq!(layer.len(), with_vim);
        f.keys("]h");
        f.wait_cursor_line(2);
        // A second tab has its own bindings; closing it removes them without warnings.
        std::fs::write(f.dir.join("b.tex"), "b\n").unwrap();
        let second = block_on(f.state.open_file(&f.dir.join("b.tex"))).unwrap();
        assert!(!second.view().key_layer().unwrap().is_empty());
        let before = common::logged_problems();
        f.state.close_editor(&second, true);
        drop(second);
        common::pump_for(Duration::from_millis(50));
        common::assert_no_new_problems(before);
        f.back_to_main();
        f.set_cursor(0, 0);
        f.keys("2]h");
        f.wait_cursor_line(6);
    }

    fn ex_commands_with_counts() {
        let f = fixture("ex", &main_files());
        f.with_hunks();
        f.set_cursor(0, 0);
        f.keys(":Hnext 2<CR>");
        f.wait_cursor_line(6);
        f.keys(":2Hprev<CR>");
        f.wait_cursor_line(10);
        f.keys(":Hprev 3<CR>");
        f.wait_cursor_line(10);
        // `:Hnext` without a count is the review controller's; it opens the next file.
        f.with_second_file();
        f.keys(":Hnext<CR>");
        f.wait_active("z.tex");
        f.back_to_main();
        f.set_cursor(2, 0);
        // `:Accept 2` accepts lines 2 and 6, then shows line 10.
        f.keys(":Accept 2<CR>");
        common::pump_until(TIMEOUT, || f.hunk_starts("main.tex") == [10]);
        f.wait_cursor_line(10);
        // `:Reject 5` rejects line 10, then (this file is done) the next file's hunk.
        f.keys(":Reject 5<CR>");
        common::pump_until(TIMEOUT, || {
            f.hunk_starts("main.tex").is_empty() && f.hunk_starts("z.tex").is_empty()
        });
        assert!(f.text().contains("line 10\n"));
        common::pump_until(TIMEOUT, || {
            std::fs::read_to_string(f.dir.join("z.tex")).unwrap() == "zero\none\n"
        });
        // A malformed count is ours (a toast), not Vim's `:0`.
        f.back_to_main();
        f.set_cursor(5, 0);
        f.keys(":Hnext 0<CR>");
        common::pump_for(Duration::from_millis(30));
        assert_eq!(f.cursor().0, 5);
        assert_eq!(f.mode(), VimMode::Normal);
        // Other commands still reach Vim.
        f.keys(":3<CR>");
        assert_eq!(f.cursor().0, 2);
    }

    fn ex_agent_commands_reach_the_agent() {
        let f = fixture("ex-agent", &main_files());
        let agent = f.state.agent_controller().unwrap().clone();
        let prompts: Rc<RefCell<Vec<SentPrompt>>> = Rc::default();
        let errors: Rc<RefCell<Vec<String>>> = Rc::default();
        let p = prompts.clone();
        let prompt_hook = agent.connect_prompt(move |prompt| p.borrow_mut().push(prompt.clone()));
        let e = errors.clone();
        let event_hook = agent.connect_event(move |event| {
            if let AgentEvent::Error(message) = event {
                e.borrow_mut().push(message.clone());
            }
        });
        assert!(!f.state.agent.split.shows_sidebar());
        f.keys(":Agent explain the proof of Lemma 2<CR>");
        // No agent can start here (see the module docs): the prompt reaches the controller, which
        // either announces it or reports why it cannot run it.
        common::pump_until(TIMEOUT, || {
            !prompts.borrow().is_empty() || !errors.borrow().is_empty()
        });
        if let Some(prompt) = prompts.borrow().first() {
            assert_eq!(
                prompt.blocks.first(),
                Some(&lemma_agent::PromptBlock::Text(
                    "explain the proof of Lemma 2".into()
                ))
            );
        }
        assert!(
            f.state.agent.split.shows_sidebar(),
            "the pane shows the turn"
        );
        assert_eq!(f.mode(), VimMode::Normal);
        // `:AgentStop!` stops the agent process.
        common::pump_for(Duration::from_millis(50));
        agent.set_state(AgentState::Idle);
        f.keys(":AgentStop!<CR>");
        common::pump_until(TIMEOUT, || agent.state() == AgentState::Stopped);
        // `:AgentStop` with nothing running only says so; `:Agent` alone focuses the pane.
        f.state.agent.split.set_show_sidebar(false);
        f.keys(":AgentStop<CR>");
        f.keys(":Agent<CR>");
        common::pump_until(TIMEOUT, || f.state.agent.split.shows_sidebar());
        // Every command was ours: Vim ran none of them.
        assert_eq!(f.text(), MAIN);
        agent.disconnect(prompt_hook);
        agent.disconnect(event_hook);
    }

    // ----- real input -----

    mod real_input {
        //! See the module docs of this file.

        use super::*;
        use broadway_input::{ALT, Browser, CONTROL, SHIFT};
        use std::cell::Cell;

        /// The parent: a private daemon, and this binary again on it as the child.
        pub fn parent() {
            broadway_input::run_child("real_input_child", 5);
        }

        /// Sends Vim key notation over [`broadway_input::Browser`].
        struct VimBrowser(Browser);

        impl VimBrowser {
            fn connect() -> Self {
                let mut browser = Browser::connect();
                browser.settle = Duration::from_millis(15);
                Self(browser)
            }

            /// Types `notation` (Vim notation) key by key, running the main loop after each.
            fn keys(&mut self, notation: &str) {
                if notation.is_empty() {
                    return;
                }
                for name in keys::parse_keys(notation).unwrap() {
                    let (key, state) = key_of(&name);
                    let mut mods = 0;
                    if state.contains(gdk::ModifierType::CONTROL_MASK) {
                        mods |= CONTROL;
                    }
                    if state.contains(gdk::ModifierType::ALT_MASK) {
                        mods |= ALT;
                    }
                    if key.is_upper() && key.to_lower() != key {
                        mods |= SHIFT;
                    }
                    self.0.key(key, mods);
                }
            }
        }

        /// What the probe handler saw: the key, the mode, and the buffer text at that moment.
        type Seen = Rc<RefCell<Vec<(gdk::Key, VimMode, String)>>>;

        /// The child: the acceptance scenarios on real key events.
        pub fn child() {
            let f = fixture("real-input", &main_files());
            f.with_hunks();
            f.with_second_file();
            f.back_to_main();
            // The only window on this private display: it is the active one, so it gets the keys.
            f.wait("the window to be active", || f.view().has_focus());

            // A probe above every other handler; it stops Tab in insert mode while `stop_tab`.
            let seen: Seen = Rc::default();
            let stop_tab = Rc::new(Cell::new(true));
            let (log, stop, ed) = (seen.clone(), stop_tab.clone(), Rc::downgrade(&f.editor));
            let probe = keys::register(
                f.view(),
                i32::MAX,
                move |event: &KeyEvent, mode: VimMode| {
                    let Some(editor) = ed.upgrade() else {
                        return glib::Propagation::Proceed;
                    };
                    log.borrow_mut()
                        .push((event.keyval, mode, editor.document().text()));
                    if event.keyval == gdk::Key::Tab && mode == VimMode::Insert && stop.get() {
                        glib::Propagation::Stop
                    } else {
                        glib::Propagation::Proceed
                    }
                },
            )
            .unwrap();
            // Vim's pending command after every key it handles.
            let vim_commands: Rc<RefCell<Vec<String>>> = Rc::default();
            let (log, ed) = (vim_commands.clone(), Rc::downgrade(&f.editor));
            f.editor
                .vim()
                .unwrap()
                .connect_notify_local(Some("command-text"), move |_, _| {
                    if let Some(status) = ed.upgrade().and_then(|e| e.vim_status()) {
                        log.borrow_mut().push(status.command);
                    }
                });
            let mut browser = VimBrowser::connect();
            let last_seen = || seen.borrow().last().cloned().expect("the probe saw a key");

            // 1. The layer sees a key before Vim: `x` arrives while the character is still there,
            //    and Vim deletes it afterwards.
            f.set_cursor(0, 0);
            let original = f.text();
            browser.keys("x");
            f.wait("Vim to delete the character", || f.text() != original);
            assert_eq!(
                last_seen(),
                (gdk::Key::x, VimMode::Normal, original.clone())
            );
            assert!(f.text().starts_with("ine 0\n"));
            browser.keys("u");
            f.wait("u to restore the text", || f.text() == original);

            // 2. `]h` / `[h` in normal mode move between hunks, and Vim never sees their keys.
            vim_commands.borrow_mut().clear();
            browser.keys("]h");
            f.wait_cursor_line(2);
            browser.keys("]h");
            f.wait_cursor_line(6);
            browser.keys("[h");
            f.wait_cursor_line(2);
            assert!(
                vim_commands.borrow().iter().all(String::is_empty),
                "Vim saw a key of ]h/[h: {:?}",
                vim_commands.borrow()
            );
            assert_eq!(f.text(), original);
            // With a count, across files: 3 hunks on from line 2 is z.tex's.
            browser.keys("3]h");
            f.wait_active("z.tex");
            f.back_to_main();

            // 3. `]h` in insert mode is typed.
            f.set_cursor(0, 0);
            browser.keys("i]h");
            f.wait("]h to be typed", || f.text().starts_with("]hline 0\n"));
            assert_eq!(f.cursor(), (0, 2));

            // 4. Tab in insert mode reaches the layer before Vim indents: stopped there, nothing
            //    happens; let through, Vim and the view indent.
            let typed = f.text();
            browser.keys("<Tab>");
            common::pump_for(Duration::from_millis(50));
            assert_eq!(last_seen(), (gdk::Key::Tab, VimMode::Insert, typed.clone()));
            assert_eq!(f.text(), typed, "the stopped Tab changed nothing");
            stop_tab.set(false);
            browser.keys("<Tab>");
            f.wait("the Tab to indent", || f.text() != typed);
            browser.keys("<Esc>");
            f.wait("normal mode after Esc", || f.mode() == VimMode::Normal);
            for _ in 0..4 {
                if f.text() == original {
                    break;
                }
                browser.keys("u");
                common::pump_for(Duration::from_millis(30));
            }
            assert_eq!(f.text(), original);

            // 5. The chords run in every mode, before the layer (which never sees them), and keep
            //    the mode and the text.
            for (enter, mode) in [
                ("", VimMode::Normal),
                ("i", VimMode::Insert),
                ("v", VimMode::Visual),
            ] {
                browser.keys("<Esc>");
                f.wait("normal mode after Esc", || f.mode() == VimMode::Normal);
                f.set_cursor(0, 0);
                browser.keys(enter);
                f.wait("the mode to enter", || f.mode() == mode);
                seen.borrow_mut().clear();
                f.actions.borrow_mut().clear();
                browser.keys("<M-]>");
                f.wait_cursor_line(2);
                browser.keys("<C-k>");
                f.wait("Ctrl+K to run win.agent-inline-edit", || {
                    f.actions() == ["agent-inline-edit"]
                });
                let shown = f.state.agent.split.shows_sidebar();
                // (In this narrow window the pane is an overlay that keeps the focus while it is
                // shown; F10 is a window accelerator, so the second press works from there.)
                browser.keys("<F10>");
                f.wait("the agent pane toggled", || {
                    f.state.agent.split.shows_sidebar() != shown
                });
                browser.keys("<F10>");
                f.wait("the agent pane toggled back", || {
                    f.state.agent.split.shows_sidebar() == shown
                });
                f.back_to_main();
                assert_eq!(f.mode(), mode, "{mode:?} is kept");
                assert_eq!(f.text(), original);
                assert!(
                    seen.borrow().is_empty(),
                    "the layer saw a chord: {:?}",
                    seen.borrow()
                );
            }
            browser.keys("<Esc>");
            f.wait("normal mode after Esc", || f.mode() == VimMode::Normal);

            // 6. `ga` accepts the hunk at the cursor; `<Space>a` runs win.agent-focus; the held `g`
            //    and `<Space>` go to Vim as the real events (`gg`, `<Space>l`).
            f.set_cursor(2, 0);
            browser.keys("ga");
            f.wait("ga to accept the hunk", || {
                f.hunk_starts("main.tex") == [6, 10]
            });
            f.wait_cursor_line(6);
            f.actions.borrow_mut().clear();
            browser.keys("<Space>a");
            f.wait("<Space>a to run win.agent-focus", || {
                f.actions() == ["agent-focus"]
            });
            browser.keys("gg");
            f.wait("gg to reach the top", || f.cursor() == (0, 0));
            browser.keys("<Space>l");
            f.wait("<Space>l to move two columns", || f.cursor() == (0, 2));
            assert_eq!(f.mode(), VimMode::Normal);

            // 7. With Vim on, Ctrl+W, Ctrl+O and Ctrl+N in the editor are Vim's in every mode
            //    (insert mode: Ctrl-W deletes the word before the cursor), not "close the tab",
            //    "open a file" and "new file"; with the focus elsewhere, or with Vim off, they are
            //    those actions again.
            let (closed, opened) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
            let created = Rc::new(Cell::new(0));
            let close_tab = gio::SimpleAction::new("close-tab", None);
            let count = closed.clone();
            close_tab.connect_activate(move |_, _| count.set(count.get() + 1));
            f.state.window.add_action(&close_tab);
            let open = gio::SimpleAction::new("open", None);
            let count = opened.clone();
            open.connect_activate(move |_, _| count.set(count.get() + 1));
            f.state.app.add_action(&open);
            let new_file = gio::SimpleAction::new("new-file", None);
            let count = created.clone();
            new_file.connect_activate(move |_, _| count.set(count.get() + 1));
            f.state.window.add_action(&new_file);
            let tabs = f.state.editors().len();
            f.set_cursor(1, 0);
            browser.keys("A foo bar");
            f.wait("the words to be typed", || {
                f.text().contains("line 1 foo bar\n")
            });
            browser.keys("<C-w>");
            f.wait("Ctrl-W to delete a word", || {
                !f.text().contains("line 1 foo bar\n")
            });
            assert!(f.text().contains("line 1 foo \n"), "{:?}", f.text());
            browser.keys("<C-o>");
            browser.keys("<C-n>");
            common::pump_for(Duration::from_millis(50));
            browser.keys("<Esc>");
            f.wait("normal mode after Esc", || f.mode() == VimMode::Normal);
            browser.keys("<C-w>");
            browser.keys("<C-o>");
            browser.keys("<C-n>");
            common::pump_for(Duration::from_millis(50));
            assert_eq!(
                (closed.get(), opened.get(), created.get()),
                (0, 0, 0),
                "Ctrl+W/Ctrl+O/Ctrl+N reached the accelerators while Vim had the keys"
            );
            assert_eq!(f.state.editors().len(), tabs, "no tab closed");
            // The focus outside the editor: the accelerators.
            GtkWindowExt::set_focus(&f.state.window, None::<&gtk::Widget>);
            common::pump_for(Duration::from_millis(30));
            browser.keys("<C-w>");
            f.wait("Ctrl+W outside the editor to close the tab", || {
                closed.get() == 1
            });
            browser.keys("<C-o>");
            f.wait("Ctrl+O outside the editor to open", || opened.get() == 1);
            browser.keys("<C-n>");
            f.wait("Ctrl+N outside the editor for a new file", || {
                created.get() == 1
            });
            // Vim off: the accelerators in the editor too.
            f.state.set_vim_enabled(false);
            f.view().grab_focus();
            f.wait("the editor to have the focus", || f.view().has_focus());
            browser.keys("<C-w>");
            f.wait("Ctrl+W without Vim to close the tab", || closed.get() == 2);
            browser.keys("<C-o>");
            f.wait("Ctrl+O without Vim to open", || opened.get() == 2);
            browser.keys("<C-n>");
            f.wait("Ctrl+N without Vim for a new file", || created.get() == 2);

            keys::unregister(f.view(), probe);
        }
    }
}
