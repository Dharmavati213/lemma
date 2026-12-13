//! The window shell: tabs, status bar, toggles, unsaved-changes dialogs, style schemes,
//! accelerators, and New File and Save As (`file_commands`, their file dialog answered by a test
//! hook).
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_window`.

mod common;

use adw::prelude::*;
use lemma_agent::EditorRequest;
use lemma_app::agent::AgentState;
use lemma_app::agent_edits;
use lemma_app::file_commands::{self, SaveDialog};
use lemma_app::window::WindowState;
use lemma_app::workspace::{Workspace, normalize};
use lemma_config::{Config, KeysCfg};
use lemma_core::{Origin, ProjectRoot, TextEdit};
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Duration;

fn main() -> ExitCode {
    regress2_f::isolate_environment();
    if let Ok(probe) = std::env::var(regress2_f::CHILD_ENV) {
        return regress2_f::run_child(&probe);
    }
    let mut tests: Vec<common::Test> = vec![
        ("opening_files_creates_and_selects_tabs", opening_files),
        #[cfg(unix)]
        (
            "opening_a_pipe_or_a_device_is_refused",
            opening_special_files,
        ),
        ("status_bar_and_titles_follow_the_editor", status_and_titles),
        ("pane_toggles", pane_toggles),
        (
            "sidebar_overlay_is_dismissed_after_navigating",
            sidebar_overlay_is_dismissed,
        ),
        ("closing_a_dirty_tab_asks_first", closing_a_dirty_tab),
        (
            "discarding_the_undo_of_an_agent_edit_brings_it_back_for_review",
            discarding_the_undo_of_an_agent_edit,
        ),
        ("closing_the_window_saves_on_request", closing_the_window),
        (
            "closing_without_asking_closes_under_an_open_dialog",
            closing_without_asking_under_a_dialog,
        ),
        (
            "closing_keeps_what_is_typed_while_it_saves",
            closing_keeps_typing_during_the_save,
        ),
        (
            "closing_offers_to_overwrite_a_file_changed_on_disk",
            closing_offers_overwrite,
        ),
        ("new_file_opens_a_tab_its_save_creates", new_file),
        ("save_as_writes_the_file_and_takes_the_tab", save_as),
        (
            "save_as_keeps_the_encoding_and_line_breaks",
            save_as_encoding,
        ),
        (
            "a_save_the_encoding_cannot_hold_offers_utf8",
            save_offers_utf8,
        ),
        (
            "save_as_refuses_reviews_turns_and_open_files",
            save_as_refusals,
        ),
        (
            "style_scheme_follows_the_system_style",
            style_scheme_follows_style,
        ),
        ("accelerators_and_overrides", accelerators),
    ];
    tests.extend_from_slice(regress2_f::TESTS);
    common::run(&tests)
}

const TIMEOUT: Duration = Duration::from_secs(10);

struct Fixture {
    state: Rc<WindowState>,
    dir: PathBuf,
}

fn fixture(name: &str, files: &[(&str, &str)]) -> Fixture {
    let dir = common::temp_dir(name);
    for (file, text) in files {
        std::fs::write(dir.join(file), text).unwrap();
    }
    let mut config = Config::default();
    config.build.on_save = false;
    let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
    let state = WindowState::new(&common::application(), Rc::new(config), None, ws, false);
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    Fixture { state, dir }
}

impl Fixture {
    fn open(&self, file: &str) -> Rc<lemma_app::editor::Editor> {
        glib::MainContext::default()
            .block_on(self.state.open_file(&self.dir.join(file)))
            .expect("open")
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dir.join(file)
    }

    fn selected_title(&self) -> String {
        self.state
            .tab_view
            .selected_page()
            .map(|p| p.title().to_string())
            .unwrap_or_default()
    }

    /// Answers the alert dialog that is open on the window.
    fn answer(&self, response: &str) {
        common::pump_until(TIMEOUT, || self.state.window.visible_dialog().is_some());
        let dialog = self.state.window.visible_dialog().unwrap();
        let alert = dialog
            .downcast::<adw::AlertDialog>()
            .expect("an alert dialog");
        alert.emit_by_name::<()>("response", &[&response]);
        alert.force_close();
        common::pump_for(Duration::from_millis(50));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.window.destroy();
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn opening_files() {
    let f = fixture("tabs", &[("a.tex", "A\n"), ("b.tex", "B\n")]);
    assert_eq!(f.state.tab_view.n_pages(), 0);
    let a = f.open("a.tex");
    let b = f.open("b.tex");
    assert_eq!(f.state.tab_view.n_pages(), 2);
    assert_eq!(f.selected_title(), "b.tex");
    assert!(Rc::ptr_eq(&f.state.active_editor().unwrap(), &b));
    assert!(
        Rc::ptr_eq(&f.open("a.tex"), &a),
        "reopening selects the existing tab"
    );
    assert_eq!(f.state.tab_view.n_pages(), 2);
    assert_eq!(f.selected_title(), "a.tex");
    assert_eq!(f.state.editors().len(), 2);
    assert_eq!(f.state.workspace.documents().len(), 2);

    // Closing every tab empties the workspace.
    for _ in 0..2 {
        let page = f.state.tab_view.selected_page().unwrap();
        f.state.tab_view.close_page(&page);
    }
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    assert!(f.state.editors().is_empty());
    assert!(f.state.workspace.is_empty());
    assert!(f.state.active_editor().is_none());
}

fn status_and_titles() {
    let f = fixture(
        "status",
        &[("a.tex", "first line\nsecond line\n"), ("b.tex", "B\n")],
    );
    let a = f.open("a.tex");
    assert_eq!(f.state.status.file.text(), "a.tex");
    assert_eq!(f.state.status.position.text(), "Ln 1, Col 1");
    assert_eq!(f.state.header.title.title(), "a.tex");
    assert_eq!(f.state.window.title().unwrap(), "a.tex – Lemma");

    let buffer = a.buffer();
    buffer.place_cursor(&buffer.iter_at_line_offset(1, 3).unwrap());
    assert_eq!(f.state.status.position.text(), "Ln 2, Col 4");

    buffer.insert_at_cursor("X");
    assert_eq!(f.state.status.file.text(), "a.tex •");
    assert_eq!(f.state.header.title.title(), "a.tex •");
    assert_eq!(f.selected_title(), "• a.tex");

    f.open("b.tex");
    assert_eq!(f.state.status.file.text(), "b.tex");
    f.state.select_editor(&a);
    assert_eq!(f.state.status.file.text(), "a.tex •");

    WidgetExt::activate_action(&f.state.window, "win.save", None).unwrap();
    common::pump_until(TIMEOUT, || !a.document().is_dirty());
    assert_eq!(read(&f.path("a.tex")), "first line\nsecXond line\n");
    assert_eq!(f.state.status.file.text(), "a.tex");
    assert_eq!(f.selected_title(), "a.tex");
}

fn sidebar_overlay_is_dismissed() {
    use lemma_app::diagnostics_panel::Problem;
    use lemma_app::window::PAGE_PROBLEMS;
    use lemma_core::{DiagSource, Severity};

    let f = fixture("overlay", &[("a.tex", "one\ntwo\nthree\n")]);
    let editor = f.open("a.tex");
    let sidebar = &f.state.sidebar;

    // Docked (wide window): navigating leaves the sidebar alone.
    sidebar.split.set_collapsed(false);
    sidebar.show_page(PAGE_PROBLEMS);
    assert_eq!(
        sidebar.stack.visible_child_name().as_deref(),
        Some(PAGE_PROBLEMS)
    );
    assert!(sidebar.split.shows_sidebar());
    sidebar.dismiss_overlay();
    assert!(sidebar.split.shows_sidebar());

    // An overlay (narrow window) hides when a problem is opened from it, uncovering the editor.
    sidebar.split.set_collapsed(true);
    sidebar.show_page(PAGE_PROBLEMS);
    assert!(sidebar.split.shows_sidebar());
    let path = lemma_app::workspace::normalize(&f.path("a.tex"));
    let diagnostics = f
        .state
        .build
        .get()
        .expect("a build controller")
        .diagnostics();
    diagnostics.set(
        vec![Problem {
            path: path.clone(),
            line: Some(3),
            severity: Severity::Error,
            message: "Undefined control sequence.".into(),
            context: None,
            source: DiagSource::Tex,
        }],
        &path,
    );
    diagnostics.activate(0);
    assert!(!sidebar.split.shows_sidebar());
    common::pump_until(TIMEOUT, || editor.cursor_position().0 == 3);
}

fn pane_toggles() {
    let f = fixture("toggles", &[]);
    let toggle = |name: &str| {
        WidgetExt::activate_action(&f.state.window, name, None).unwrap();
    };
    assert!(f.state.pdf_pane.is_visible());
    toggle("win.toggle-pdf");
    assert!(!f.state.pdf_pane.is_visible());
    toggle("win.toggle-pdf");
    assert!(f.state.pdf_pane.is_visible());

    assert!(
        !f.state.agent.split.shows_sidebar(),
        "the agent pane starts hidden"
    );
    toggle("win.toggle-agent");
    assert!(f.state.agent.split.shows_sidebar());

    let shown = f.state.sidebar.split.shows_sidebar();
    toggle("win.toggle-sidebar");
    assert_eq!(f.state.sidebar.split.shows_sidebar(), !shown);

    // The sidebar pages exist under their names.
    for page in [
        lemma_app::window::PAGE_OUTLINE,
        lemma_app::window::PAGE_CHANGES,
        lemma_app::window::PAGE_PROBLEMS,
    ] {
        assert!(
            f.state.sidebar.stack.child_by_name(page).is_some(),
            "{page}"
        );
    }
}

/// Ctrl+Z of an agent edit, which its file holds (the agent's edits are saved), leaves nothing to
/// review; then the tab closes discarding that: the file still holds the agent's text, and the
/// document stays under review with it as a change to review (the buffer's redo of the agent's
/// edit), not taken in as the user's own text. So does `:e!` after Ctrl+Z.
fn discarding_the_undo_of_an_agent_edit() {
    let f = fixture("discard-undo", &[("a.tex", "one\ntwo\n")]);
    let edit = || {
        let reply = block_on(agent_edits::apply(
            &f.state.workspace,
            1,
            EditorRequest::Edit {
                path: "a.tex".into(),
                old_string: "two".into(),
                new_string: "TWO".into(),
                replace_all: false,
            },
        ));
        assert!(!reply.is_error, "{reply:?}");
    };
    let reviewed = |doc: &lemma_app::document::DocRef| {
        let review = doc.review.borrow();
        let review = review.as_ref().expect("a review");
        (review.baseline().to_owned(), review.hunks().len())
    };
    let a = f.open("a.tex");
    edit();
    assert_eq!(read(&f.path("a.tex")), "one\nTWO\n");
    let doc = a.document().clone();
    // `:e!` after Ctrl+Z.
    a.buffer().undo();
    assert_eq!(doc.text(), "one\ntwo\n");
    assert!(doc.is_dirty());
    f.state.revert(&doc);
    common::pump_until(TIMEOUT, || doc.text() == "one\nTWO\n");
    assert_eq!(reviewed(&doc), ("one\ntwo\n".to_owned(), 1));
    assert!(!doc.is_dirty());
    // Discard on closing the tab after Ctrl+Z.
    a.buffer().undo();
    assert_eq!(doc.text(), "one\ntwo\n");
    assert!(doc.is_dirty());
    f.state
        .tab_view
        .close_page(&f.state.tab_view.page(a.widget()));
    f.answer("discard");
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    common::pump_for(Duration::from_millis(100));
    assert_eq!(
        read(&f.path("a.tex")),
        "one\nTWO\n",
        "discard leaves the file alone"
    );
    let doc = f
        .state
        .workspace
        .get(&f.path("a.tex"))
        .expect("the document stays, under review");
    assert_eq!(doc.text(), "one\nTWO\n");
    assert_eq!(reviewed(&doc), ("one\ntwo\n".to_owned(), 1));
}

fn closing_a_dirty_tab() {
    let f = fixture("close-tab", &[("a.tex", "A\n")]);
    let a = f.open("a.tex");
    a.buffer().insert_at_cursor("1");

    let page = f.state.tab_view.page(a.widget());
    f.state.tab_view.close_page(&page);
    f.answer("cancel");
    assert_eq!(f.state.tab_view.n_pages(), 1, "cancel keeps the tab");
    assert!(a.document().is_dirty());

    f.state.tab_view.close_page(&page);
    f.answer("save");
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    assert_eq!(read(&f.path("a.tex")), "1A\n", "save writes before closing");

    let a = f.open("a.tex");
    a.buffer().insert_at_cursor("2");
    f.state
        .tab_view
        .close_page(&f.state.tab_view.page(a.widget()));
    f.answer("discard");
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    assert_eq!(
        read(&f.path("a.tex")),
        "1A\n",
        "discard leaves the file alone"
    );

    // A clean tab closes without asking.
    let a = f.open("a.tex");
    f.state
        .tab_view
        .close_page(&f.state.tab_view.page(a.widget()));
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    assert!(f.state.window.visible_dialog().is_none());
}

/// The system ends the process (`SIGTERM` at a logout) while a dialog is open: the window still
/// closes. libadwaita gives a window's close to its open dialog, which used to close only the
/// dialog and leave the window, and so the process, until a second signal.
fn closing_without_asking_under_a_dialog() {
    let f = fixture("close-under-dialog", &[("a.tex", "A\n")]);
    f.open("a.tex");
    let dialog = adw::AlertDialog::new(Some("A question"), None);
    dialog.add_response("ok", "OK");
    dialog.present(Some(&f.state.window));
    common::pump_until(TIMEOUT, || dialog.is_mapped());
    // The window's close-request handlers (the session is saved in one) still run first.
    let asked = Rc::new(Cell::new(false));
    let seen = asked.clone();
    f.state.window.connect_close_request(move |_| {
        seen.set(true);
        glib::Propagation::Proceed
    });
    f.state.close_without_asking();
    common::pump_for(Duration::from_millis(100));
    assert!(asked.get(), "the close-request handlers ran");
    assert!(!f.state.window.is_visible(), "the window closed");
}

fn closing_the_window() {
    let f = fixture("close-window", &[("a.tex", "A\n"), ("b.tex", "B\n")]);
    let a = f.open("a.tex");
    let b = f.open("b.tex");
    a.buffer().insert_at_cursor("1");
    b.buffer().insert_at_cursor("2");
    f.state.window.close();
    f.answer("cancel");
    assert!(f.state.window.is_visible(), "cancel keeps the window open");

    f.state.window.close();
    f.answer("save");
    common::pump_until(TIMEOUT, || !f.state.window.is_visible());
    assert_eq!(read(&f.path("a.tex")), "1A\n");
    assert_eq!(read(&f.path("b.tex")), "2B\n");
}

/// Save in "Save changes?" writes the text the document had when the write started; what is
/// typed while the file is written (a slow disk) is not in it, so the tab or the window must
/// not close over it: they ask again.
fn closing_keeps_typing_during_the_save() {
    // Types `typed` into `editor` once, right after the next save of its document is written.
    let type_after_next_save = |editor: &Rc<lemma_app::editor::Editor>, typed: &'static str| {
        let buffer = editor.buffer().clone();
        let done = std::cell::Cell::new(false);
        lemma_app::saver::connect_saved(move |_, _| {
            if !done.replace(true) {
                buffer.insert(&mut buffer.start_iter(), typed);
            }
        })
    };
    let f = fixture("close-typing", &[("a.tex", "A\n"), ("b.tex", "B\n")]);
    let a = f.open("a.tex");
    a.buffer().insert_at_cursor("1");
    let hook = type_after_next_save(&a, "2");
    let page = f.state.tab_view.page(a.widget());
    f.state.tab_view.close_page(&page);
    f.answer("save");
    common::pump_until(TIMEOUT, || read(&f.path("a.tex")) == "1A\n");
    common::pump_until(TIMEOUT, || f.state.window.visible_dialog().is_some());
    lemma_app::saver::disconnect_saved(hook);
    assert_eq!(f.state.tab_view.n_pages(), 1, "the tab with “2” stays");
    assert_eq!(a.document().text(), "21A\n");
    f.answer("save");
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    assert_eq!(read(&f.path("a.tex")), "21A\n");

    let b = f.open("b.tex");
    b.buffer().insert_at_cursor("1");
    let hook = type_after_next_save(&b, "2");
    f.state.window.close();
    f.answer("save");
    common::pump_until(TIMEOUT, || read(&f.path("b.tex")) == "1B\n");
    common::pump_until(TIMEOUT, || f.state.window.visible_dialog().is_some());
    lemma_app::saver::disconnect_saved(hook);
    assert!(f.state.window.is_visible(), "the window with “2” stays");
    f.answer("save");
    common::pump_until(TIMEOUT, || !f.state.window.is_visible());
    assert_eq!(read(&f.path("b.tex")), "21B\n");
}

/// A save in "Save changes?" that is refused because another program changed the file keeps the
/// tab (or the window) open and offers to overwrite the file, as Ctrl+S does.
fn closing_offers_overwrite() {
    let f = fixture("close-overwrite", &[("a.tex", "A\n")]);
    let a = f.open("a.tex");
    a.buffer().insert_at_cursor("1");
    std::fs::write(f.path("a.tex"), "theirs\n").unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(f.path("a.tex"))
        .and_then(|file| file.set_modified(later))
        .unwrap();
    let page = f.state.tab_view.page(a.widget());
    f.state.tab_view.close_page(&page);
    f.answer("save");
    common::pump_until(TIMEOUT, || !overwrite_buttons(&f.state).is_empty());
    assert_eq!(f.state.tab_view.n_pages(), 1);
    assert_eq!(read(&f.path("a.tex")), "theirs\n");
    overwrite_buttons(&f.state)[0].emit_clicked();
    common::pump_until(TIMEOUT, || read(&f.path("a.tex")) == "1A\n");

    // The window's dialog too.
    a.buffer().insert_at_cursor("2");
    std::fs::write(f.path("a.tex"), "theirs again\n").unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(10);
    std::fs::File::options()
        .write(true)
        .open(f.path("a.tex"))
        .and_then(|file| file.set_modified(later))
        .unwrap();
    f.state.window.close();
    f.answer("save");
    common::pump_until(TIMEOUT, || !overwrite_buttons(&f.state).is_empty());
    assert!(f.state.window.is_visible());
    assert_eq!(read(&f.path("a.tex")), "theirs again\n");
}

/// Every widget below `widget`.
fn descendants(widget: &impl IsA<gtk::Widget>) -> Vec<gtk::Widget> {
    let mut out = Vec::new();
    let mut child = widget.as_ref().first_child();
    while let Some(c) = child {
        out.extend(descendants(&c));
        child = c.next_sibling();
        out.push(c);
    }
    out
}

/// The Overwrite buttons of the toast on screen.
fn overwrite_buttons(state: &WindowState) -> Vec<gtk::Button> {
    descendants(&state.toasts)
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Button>().ok())
        .filter(|b| b.label().is_some_and(|l| l.contains("Overwrite")))
        .collect()
}

fn style_scheme_follows_style() {
    let f = fixture("scheme", &[("a.tex", "A\n")]);
    let a = f.open("a.tex");
    let style = adw::StyleManager::default();
    let scheme = || a.buffer().style_scheme().map(|s| s.id().to_string());
    style.set_color_scheme(adw::ColorScheme::ForceDark);
    assert_eq!(scheme().as_deref(), Some("Adwaita-dark"));
    style.set_color_scheme(adw::ColorScheme::ForceLight);
    assert_eq!(scheme().as_deref(), Some("Adwaita"));
    style.set_color_scheme(adw::ColorScheme::Default);
}

fn accelerators() {
    let app = common::application();
    let accels = |action: &str| -> Vec<String> {
        app.accels_for_action(action)
            .iter()
            .map(|a| a.to_string())
            .collect()
    };
    lemma_app::app::set_accels(&app, &KeysCfg::default());
    assert_eq!(accels("win.save"), ["<Control>s"]);
    assert_eq!(accels("win.build"), ["F5"]);
    assert_eq!(accels("win.toggle-pdf"), ["F8"]);
    assert_eq!(accels("win.toggle-sidebar"), ["F9"]);
    assert_eq!(accels("win.toggle-agent"), ["F10"]);
    assert_eq!(accels("win.close-tab"), ["<Control>w"]);
    assert_eq!(accels("app.open"), ["<Control>o"]);
    assert_eq!(accels("app.quit"), ["<Control>q"]);
    assert_eq!(accels("win.new-file"), ["<Control>n"]);
    assert_eq!(
        accels("win.save-as")
            .iter()
            .map(gtk::accelerator_parse)
            .collect::<Vec<_>>(),
        [gtk::accelerator_parse("<Control><Shift>s")]
    );
    assert_eq!(accels("win.goto-line"), ["<Control>g"]);

    let mut keys = KeysCfg::default();
    keys.bindings
        .insert("win.build".into(), "<Control>b".into());
    keys.bindings.insert("win.toggle-pdf".into(), String::new());
    keys.bindings
        .insert("win.save".into(), "not an accelerator".into());
    lemma_app::app::set_accels(&app, &keys);
    assert_eq!(accels("win.build"), ["<Control>b"]);
    assert!(accels("win.toggle-pdf").is_empty());
    assert_eq!(
        accels("win.save"),
        ["<Control>s"],
        "invalid overrides are ignored"
    );
    lemma_app::app::set_accels(&app, &KeysCfg::default());
}

// ----- New File and Save As -----

/// Answers New File's and Save As's file dialog with `answers` in turn (`None`: Cancel) and
/// records what it asked; dropping it shows the real dialog again.
struct Dialogs {
    asked: Rc<RefCell<Vec<SaveDialog>>>,
}

impl Dialogs {
    fn answer(answers: Vec<Option<PathBuf>>) -> Self {
        let asked: Rc<RefCell<Vec<SaveDialog>>> = Rc::default();
        let log = asked.clone();
        let answers = RefCell::new(answers.into_iter());
        file_commands::set_dialog_hook(Some(Box::new(move |question| {
            log.borrow_mut().push(question.clone());
            answers.borrow_mut().next().flatten()
        })));
        Self { asked }
    }

    fn asked(&self) -> Vec<SaveDialog> {
        self.asked.borrow().clone()
    }
}

impl Drop for Dialogs {
    fn drop(&mut self) {
        file_commands::set_dialog_hook(None);
    }
}

fn activate(f: &Fixture, action: &str) {
    WidgetExt::activate_action(&f.state.window, action, None).unwrap();
}

fn active_path(f: &Fixture) -> Option<PathBuf> {
    f.state
        .active_editor()
        .map(|e| e.document().path().to_path_buf())
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    glib::MainContext::default().block_on(f)
}

/// A named pipe would keep the document waiting until another program writes to it (and the
/// window blank at start), and a device is no document: opening either is refused at once, with
/// the reason, and leaves no tab or document behind.
#[cfg(unix)]
fn opening_special_files() {
    use std::os::unix::ffi::OsStrExt as _;
    let f = fixture("special-files", &[("a.tex", "A\n")]);
    let pipe = f.path("pipe.tex");
    let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let result: Rc<RefCell<Option<Result<(), String>>>> = Rc::default();
    for path in [pipe.clone(), PathBuf::from("/dev/null")] {
        result.replace(None);
        let (state, out) = (f.state.clone(), result.clone());
        glib::spawn_future_local(async move {
            let opened = state.open_file(&path).await.map(|_| ());
            out.replace(Some(opened));
        });
        common::pump_until(TIMEOUT, || result.borrow().is_some());
        let error = result.take().unwrap().unwrap_err();
        assert!(
            error.ends_with("it is not a regular file (a named pipe, a socket or a device)"),
            "{error}"
        );
    }
    assert_eq!(f.state.tab_view.n_pages(), 0);
    assert!(f.state.workspace.documents().is_empty());
    // A regular file opens as before.
    f.open("a.tex");
    assert_eq!(f.state.tab_view.n_pages(), 1);
}

fn new_file() {
    let f = fixture("new-file", &[("a.tex", "A\n"), ("old.tex", "old\n")]);
    let dir = normalize(&f.dir);
    std::fs::create_dir_all(dir.join("ch")).unwrap();
    std::fs::write(dir.join("ch/c.tex"), "C\n").unwrap();
    // The first document decides the project root: `dir`.
    f.open("a.tex");
    f.open("ch/c.tex");
    let dialogs = Dialogs::answer(vec![
        Some(dir.join("ch/new.tex")),
        None,
        Some(dir.join("old.tex")),
    ]);
    // In the active document's folder, named `untitled.tex`; the file chosen opens in a tab,
    // empty and saved, and is not on disk yet.
    activate(&f, "win.new-file");
    common::pump_until(TIMEOUT, || active_path(&f) == Some(dir.join("ch/new.tex")));
    assert_eq!(
        dialogs.asked(),
        [SaveDialog {
            title: "New File",
            folder: dir.join("ch"),
            name: "untitled.tex".into(),
        }]
    );
    let new = f.state.active_editor().unwrap();
    assert_eq!(new.document().text(), "");
    assert!(!new.document().is_dirty());
    assert!(!dir.join("ch/new.tex").exists());
    assert_eq!(f.state.tab_view.n_pages(), 3);
    // Its first save creates it.
    new.buffer().insert_at_cursor("\\section{New}\n");
    activate(&f, "win.save");
    common::pump_until(TIMEOUT, || !new.document().is_dirty());
    assert_eq!(read(&dir.join("ch/new.tex")), "\\section{New}\n");

    // Cancelled: nothing happens.
    activate(&f, "win.new-file");
    common::pump_until(TIMEOUT, || dialogs.asked().len() == 2);
    common::pump_for(Duration::from_millis(50));
    assert_eq!(f.state.tab_view.n_pages(), 3);

    // Without a document, in the project root. A file that exists opens as it is.
    for editor in f.state.editors() {
        f.state.close_editor(&editor, true);
    }
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 0);
    activate(&f, "win.new-file");
    common::pump_until(TIMEOUT, || active_path(&f) == Some(dir.join("old.tex")));
    assert_eq!(dialogs.asked()[2].folder, dir);
    assert_eq!(f.state.active_editor().unwrap().document().text(), "old\n");
    assert_eq!(read(&dir.join("old.tex")), "old\n");
}

fn save_as() {
    let f = fixture(
        "save-as",
        &[("a.tex", "one\ntwo\nthree\n"), ("b.tex", "B\n")],
    );
    let dir = normalize(&f.dir);
    let a = f.open("a.tex");
    f.open("b.tex");
    f.state.select_editor(&a);
    let buffer = a.buffer();
    buffer.place_cursor(&buffer.iter_at_line_offset(1, 2).unwrap());
    buffer.insert_at_cursor("X");
    let cursor = a.cursor_offset();
    let dialogs = Dialogs::answer(vec![Some(dir.join("c.tex"))]);
    activate(&f, "win.save-as");
    common::pump_until(TIMEOUT, || active_path(&f) == Some(dir.join("c.tex")));
    assert_eq!(
        dialogs.asked(),
        [SaveDialog {
            title: "Save As",
            folder: dir.clone(),
            name: "a.tex".into(),
        }]
    );
    // The new file has the text with its unsaved change; the old one is as it was on disk, and
    // its document is gone.
    assert_eq!(read(&dir.join("c.tex")), "one\ntwXo\nthree\n");
    assert_eq!(read(&dir.join("a.tex")), "one\ntwo\nthree\n");
    common::pump_until(TIMEOUT, || f.state.tab_view.n_pages() == 2);
    assert!(f.state.workspace.get(&dir.join("a.tex")).is_none());
    // In the old tab's place, selected, the cursor where it was, saved, with an undo history of
    // its own.
    let c = f.state.active_editor().unwrap();
    assert_eq!(
        f.state.tab_view.nth_page(0).child(),
        *c.widget().upcast_ref::<gtk::Widget>()
    );
    assert_eq!(f.selected_title(), "c.tex");
    assert_eq!(c.cursor_offset(), cursor);
    assert!(!c.document().is_dirty());
    assert!(!c.buffer().can_undo());
    // It joins the project index as any file opened does.
    common::pump_until(TIMEOUT, || {
        f.state
            .workspace
            .index
            .borrow()
            .files
            .contains_key(&dir.join("c.tex"))
    });
    // Its own name is a plain save.
    c.buffer().insert_at_cursor("Y");
    block_on(file_commands::save_as(
        &f.state,
        &c,
        &dir.join("c.tex"),
        false,
    ))
    .unwrap();
    common::pump_until(TIMEOUT, || !c.document().is_dirty());
    assert_eq!(read(&dir.join("c.tex")), "one\ntwXYo\nthree\n");
    assert_eq!(f.state.tab_view.n_pages(), 2);
}

/// A file that is not UTF-8 (Latin-1) with a character its encoding lacks cannot be saved as it
/// is. The toast that says so offers to save the file as UTF-8, which keeps the character;
/// from then on the document is a UTF-8 one.
fn save_offers_utf8() {
    let f = fixture("save-utf8", &[]);
    let dir = normalize(&f.dir);
    std::fs::write(dir.join("latin.tex"), b"caf\xe9\n").unwrap();
    let latin = f.open("latin.tex");
    let doc = latin.document().clone();
    assert!(doc.charset().is_some(), "not UTF-8");
    let utf8_buttons = || -> Vec<gtk::Button> {
        descendants(&f.state.toasts)
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Button>().ok())
            .filter(|b| b.label().is_some_and(|l| l.contains("UTF-8")))
            .collect()
    };
    // What the encoding holds is saved in it, and nothing is offered.
    latin.buffer().insert_at_cursor("é");
    f.state.save_document(&doc);
    common::pump_until(TIMEOUT, || !doc.is_dirty());
    assert_eq!(
        std::fs::read(dir.join("latin.tex")).unwrap(),
        b"\xe9caf\xe9\n"
    );
    assert!(utf8_buttons().is_empty());
    // An arrow is not in Latin-1: the save fails, the file stays, and the toast offers UTF-8.
    latin.buffer().insert_at_cursor("→");
    f.state.save_document(&doc);
    common::pump_until(TIMEOUT, || !utf8_buttons().is_empty());
    assert!(doc.is_dirty());
    assert_eq!(
        std::fs::read(dir.join("latin.tex")).unwrap(),
        b"\xe9caf\xe9\n"
    );
    assert!(doc.charset().is_some());
    utf8_buttons()[0].emit_clicked();
    common::pump_until(TIMEOUT, || !doc.is_dirty());
    assert_eq!(
        std::fs::read_to_string(dir.join("latin.tex")).unwrap(),
        "é→café\n"
    );
    assert_eq!(doc.charset(), None, "a UTF-8 document from now on");
    // The next saves are UTF-8 too.
    latin.buffer().insert_at_cursor("ő");
    f.state.save_document(&doc);
    common::pump_until(TIMEOUT, || !doc.is_dirty());
    assert_eq!(
        std::fs::read_to_string(dir.join("latin.tex")).unwrap(),
        "é→őcafé\n"
    );
}

fn save_as_encoding() {
    let f = fixture("save-as-encoding", &[]);
    let dir = normalize(&f.dir);
    std::fs::write(dir.join("crlf.tex"), "one\r\ntwo\r\n").unwrap();
    std::fs::write(dir.join("latin.tex"), b"caf\xe9\n").unwrap();
    // Line breaks as they were.
    let crlf = f.open("crlf.tex");
    crlf.buffer().insert_at_cursor("X");
    block_on(file_commands::save_as(
        &f.state,
        &crlf,
        &dir.join("crlf2.tex"),
        false,
    ))
    .unwrap();
    assert_eq!(
        std::fs::read(dir.join("crlf2.tex")).unwrap(),
        b"Xone\r\ntwo\r\n"
    );
    // The encoding the file was read in, also for the new document's next saves.
    let latin = f.open("latin.tex");
    let charset = latin.document().charset();
    assert!(charset.is_some(), "not UTF-8");
    latin.buffer().insert_at_cursor("é");
    block_on(file_commands::save_as(
        &f.state,
        &latin,
        &dir.join("latin2.tex"),
        false,
    ))
    .unwrap();
    assert_eq!(
        std::fs::read(dir.join("latin2.tex")).unwrap(),
        b"\xe9caf\xe9\n"
    );
    assert_eq!(std::fs::read(dir.join("latin.tex")).unwrap(), b"caf\xe9\n");
    let latin2 = f.state.active_editor().unwrap();
    assert_eq!(latin2.document().path(), dir.join("latin2.tex"));
    assert_eq!(latin2.document().charset(), charset);
    // Without overwriting (`:sav`), a file that exists is refused; with it (`:sav!`, or the
    // dialog, which asked) it is replaced.
    let e = block_on(file_commands::save_as(
        &f.state,
        &latin2,
        &dir.join("crlf.tex"),
        false,
    ))
    .unwrap_err();
    assert!(e.contains("exists"), "{e}");
    assert_eq!(
        std::fs::read(dir.join("crlf.tex")).unwrap(),
        b"one\r\ntwo\r\n"
    );
    assert!(f.state.workspace.get(&dir.join("crlf.tex")).is_none());
    assert_eq!(active_path(&f), Some(dir.join("latin2.tex")));
    block_on(file_commands::save_as(
        &f.state,
        &latin2,
        &dir.join("crlf.tex"),
        true,
    ))
    .unwrap();
    assert_eq!(
        std::fs::read(dir.join("crlf.tex")).unwrap(),
        b"\xe9caf\xe9\n"
    );
}

fn save_as_refusals() {
    let f = fixture(
        "save-as-refusals",
        &[("a.tex", "one\ntwo\n"), ("b.tex", "B\n")],
    );
    let dir = normalize(&f.dir);
    let b = f.open("b.tex");
    let a = f.open("a.tex");
    // Another tab's file, for Save As and for a copy.
    let e = block_on(file_commands::save_as(
        &f.state,
        &a,
        &dir.join("b.tex"),
        true,
    ))
    .unwrap_err();
    assert!(e.contains("open in another tab"), "{e}");
    let e = block_on(file_commands::write_copy(
        &f.state,
        a.document(),
        &dir.join("b.tex"),
        true,
    ))
    .unwrap_err();
    assert!(e.contains("open in another tab"), "{e}");
    assert_eq!(read(&dir.join("b.tex")), "B\n");
    // A closed document that holds only its file (a project-wide replace leaves such ones) is
    // no reason to refuse: it leaves the workspace. One with unsaved changes is.
    std::fs::write(dir.join("e.tex"), "E\n").unwrap();
    let closed = block_on(f.state.workspace.get_or_load(&dir.join("e.tex"))).unwrap();
    closed
        .apply_edits(&[TextEdit::insert(0, "%")], Origin::User)
        .unwrap();
    let e = block_on(file_commands::write_copy(
        &f.state,
        a.document(),
        &dir.join("e.tex"),
        true,
    ))
    .unwrap_err();
    assert!(e.contains("not saved"), "{e}");
    block_on(closed.save()).unwrap();
    block_on(file_commands::write_copy(
        &f.state,
        a.document(),
        &dir.join("e.tex"),
        true,
    ))
    .unwrap();
    assert_eq!(read(&dir.join("e.tex")), "one\ntwo\n");
    assert!(f.state.workspace.get(&dir.join("e.tex")).is_none());

    // Agent changes that are not decided: no Save As (not even its dialog). A copy holds them.
    let reply = block_on(agent_edits::apply(
        &f.state.workspace,
        1,
        EditorRequest::Edit {
            path: "a.tex".into(),
            old_string: "two".into(),
            new_string: "TWO".into(),
            replace_all: false,
        },
    ));
    assert!(!reply.is_error);
    let e = block_on(file_commands::save_as(
        &f.state,
        &a,
        &dir.join("c.tex"),
        false,
    ))
    .unwrap_err();
    assert!(e.contains("not decided"), "{e}");
    let dialogs = Dialogs::answer(vec![Some(dir.join("c.tex"))]);
    activate(&f, "win.save-as");
    common::pump_for(Duration::from_millis(100));
    assert!(dialogs.asked().is_empty());
    assert!(!dir.join("c.tex").exists());
    assert!(Rc::ptr_eq(&f.state.active_editor().unwrap(), &a));
    block_on(file_commands::write_copy(
        &f.state,
        a.document(),
        &dir.join("copy.tex"),
        false,
    ))
    .unwrap();
    assert_eq!(read(&dir.join("copy.tex")), "one\nTWO\n");
    assert!(
        f.state.workspace.get(&dir.join("copy.tex")).is_none(),
        "no document stays for the copy"
    );
    // A copy replaces a file that exists only when asked to (`:w!`).
    let e = block_on(file_commands::write_copy(
        &f.state,
        b.document(),
        &dir.join("copy.tex"),
        false,
    ))
    .unwrap_err();
    assert!(e.contains("exists"), "{e}");
    assert_eq!(read(&dir.join("copy.tex")), "one\nTWO\n");

    // While a turn runs, neither.
    let agent = f.state.agent_controller().unwrap().clone();
    agent.set_state(AgentState::Running { turn: 1 });
    let e = block_on(file_commands::save_as(
        &f.state,
        &b,
        &dir.join("d.tex"),
        false,
    ))
    .unwrap_err();
    assert!(e.contains("still working"), "{e}");
    let e = block_on(file_commands::write_copy(
        &f.state,
        b.document(),
        &dir.join("d.tex"),
        false,
    ))
    .unwrap_err();
    assert!(e.contains("still working"), "{e}");
    assert!(!dir.join("d.tex").exists());
    agent.set_state(AgentState::Idle);
    block_on(file_commands::save_as(
        &f.state,
        &b,
        &dir.join("d.tex"),
        false,
    ))
    .unwrap();
    assert_eq!(read(&dir.join("d.tex")), "B\n");
    assert_eq!(active_path(&f), Some(dir.join("d.tex")));
}

mod regress2_f {
    //! Regression tests for verified area-F defects of the second review round (the M2 shell:
    //! documents, live settings, app and window hooks). Each test reproduces one defect and fails
    //! until it is fixed.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_regress2_f`.
    //!
    //! The `[keys]` defect aborts the process; its tests run the scenario in a child process (this
    //! binary again, with `LEMMA_REGRESS2_F_CHILD=<probe>`) and fail when the child dies. The probe
    //! `leak_workaround` (run by hand) shows that the closed-tab leak goes away when the gutter
    //! renderers are removed, and one frame drawn, before the tab closes.

    use super::common;

    use adw::prelude::*;
    use lemma_agent::EditorRequest;
    use lemma_app::agent_edits;
    use lemma_app::editor::Editor;
    use lemma_app::review_ui::{self, Decision};
    use lemma_app::settings::{self, ConfigFile, SettingsFiles};
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::{Config, KeysCfg};
    use lemma_core::ProjectRoot;
    use std::cell::{Cell, RefCell};
    use std::future::Future;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::{Command, ExitCode};
    use std::rc::Rc;
    use std::time::{Duration, Instant, SystemTime};

    pub(super) const CHILD_ENV: &str = "LEMMA_REGRESS2_F_CHILD";

    pub(super) fn isolate_environment() {
        // Nothing of these tests (or of the `lemma` runs they start) may reach the user's settings,
        // state or data directories.
        let home =
            common::target_tmpdir().join(format!("lemma-regress2-f-xdg-{}", std::process::id()));
        for (var, sub) in [
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CACHE_HOME", "cache"),
        ] {
            let dir = home.join(sub);
            std::fs::create_dir_all(&dir).expect("create a test XDG directory");
            // SAFETY: no other thread exists yet.
            unsafe { std::env::set_var(var, &dir) };
        }
        // SAFETY: as above.
        unsafe { std::env::set_var("LEMMA_CONFIG", "/dev/null") };
    }

    pub(super) const TESTS: &[common::Test] = &[
        // F-2
        (
            "regress2_older_own_write_is_reloaded",
            regress2_older_own_write_is_reloaded,
        ),
        (
            "regress2_closed_doc_older_own_write_reads_disk",
            regress2_closed_doc_older_own_write_reads_disk,
        ),
        // F-3 / F-9
        (
            "regress2_symlinked_config_reloads",
            regress2_symlinked_config_reloads,
        ),
        // F-4 / F-10 / F-17
        (
            "regress2_closed_tab_frees_its_buffer",
            regress2_closed_tab_frees_its_buffer,
        ),
        // F-5 / F-13
        (
            "regress2_pdf_dark_invert_follows_reload",
            regress2_pdf_dark_invert_follows_reload,
        ),
        // F-6
        (
            "regress2_keys_bad_action_name_at_startup",
            regress2_keys_bad_action_name_at_startup,
        ),
        (
            "regress2_keys_bad_action_name_on_reload",
            regress2_keys_bad_action_name_on_reload,
        ),
        // F-7
        (
            "regress2_stale_overwrite_after_discard",
            regress2_stale_overwrite_after_discard,
        ),
        // F-8
        (
            "regress2_overwrite_toasts_do_not_pile_up",
            regress2_overwrite_toasts_do_not_pile_up,
        ),
        // F-11
        (
            "regress2_tab_tooltip_path_with_ampersand",
            regress2_tab_tooltip_path_with_ampersand,
        ),
        // F-14
        (
            "regress2_directory_argument_is_the_root",
            regress2_directory_argument_is_the_root,
        ),
        // Known item: memory (ARCHITECTURE §7)
        (
            "regress2_inactive_window_gives_memory_back",
            regress2_inactive_window_gives_memory_back,
        ),
        (
            "regress2_closed_large_tab_gives_memory_back",
            regress2_closed_large_tab_gives_memory_back,
        ),
    ];

    const TIMEOUT: Duration = Duration::from_secs(20);

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    /// Runs the main context until `done` or `timeout`; returns whether `done` became true.
    fn pump_until_or(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + timeout;
        while !done() {
            if Instant::now() >= deadline {
                return false;
            }
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    // ----- fixture -----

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

        /// Writes `text` to `file` as another program would (`git checkout`), dated `secs` in the
        /// future (modification times are compared in whole seconds).
        fn external_write(&self, file: &str, text: &str, secs: u64) {
            std::fs::write(self.path(file), text).unwrap();
            std::fs::File::options()
                .write(true)
                .open(self.path(file))
                .unwrap()
                .set_modified(SystemTime::now() + Duration::from_secs(secs))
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

    /// The Overwrite buttons of the toast on screen.
    fn overwrite_buttons(state: &WindowState) -> Vec<gtk::Button> {
        descendants(&state.toasts)
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Button>().ok())
            .filter(|b| b.label().is_some_and(|l| l.contains("Overwrite")))
            .collect()
    }

    /// Dismisses the toast on screen with its close button; false when no toast is shown.
    fn dismiss_shown_toast(state: &WindowState) -> bool {
        let close = descendants(&state.toasts)
            .into_iter()
            .filter(|w| w.type_().name() == "AdwToastWidget")
            .flat_map(|toast| descendants(&toast))
            .filter_map(|w| w.downcast::<gtk::Button>().ok())
            .find(|b| b.icon_name().is_some_and(|i| i == "window-close-symbolic"));
        match close {
            Some(button) => {
                button.emit_clicked();
                true
            }
            None => false,
        }
    }

    // ----- F-2: an older own write is not "ours" any more -----

    /// Branch switch: Lemma saves "A base"; `git checkout b` writes "B base" (the editor reloads);
    /// `git checkout a` writes "A base" again. That is a change from what the editor holds, so it must
    /// reload again; the hash of the earlier own write made the file monitor ignore it.
    fn regress2_older_own_write_is_reloaded() {
        let f = fixture("own-write-branch", &[("main.tex", "base\n")]);
        let editor = f.open("main.tex");
        let doc = editor.document().clone();
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.start_iter(), "A ");
        block_on(doc.save()).expect("save A");
        assert_eq!(f.disk("main.tex"), "A base\n");
        common::pump_for(Duration::from_millis(100));
        common::pump_until(TIMEOUT, || lemma_app::agent::watcher::is_idle(&f.state));

        f.external_write("main.tex", "B base\n", 5);
        common::pump_until(TIMEOUT, || doc.text() == "B base\n");
        assert!(!doc.is_dirty());
        common::pump_until(TIMEOUT, || lemma_app::agent::watcher::is_idle(&f.state));

        f.external_write("main.tex", "A base\n", 10);
        let followed = pump_until_or(Duration::from_secs(4), || doc.text() == "A base\n");
        assert!(
            followed,
            "the disk holds {:?} but the clean editor still shows {:?} (no reload, no bar): the \
             file's hash is that of an earlier own write",
            f.disk("main.tex"),
            doc.text()
        );
    }

    /// A closed document whose file was changed back to an earlier own write is stale, and opening
    /// it must show the file: agent edit c1 → C1 (written), Reject (c1 written), another program
    /// writes C1 again.
    fn regress2_closed_doc_older_own_write_reads_disk() {
        let f = fixture(
            "own-write-closed",
            &[("main.tex", "x\n"), ("ch.tex", "c1\nc2\n")],
        );
        let reply = block_on(agent_edits::apply(
            &f.state.workspace,
            1,
            EditorRequest::Edit {
                path: "ch.tex".into(),
                old_string: "c1\n".into(),
                new_string: "C1\n".into(),
                replace_all: false,
            },
        ));
        assert!(!reply.is_error, "{reply:?}");
        let doc = f.state.workspace.get(&f.path("ch.tex")).unwrap();
        assert!(!doc.is_open());
        assert_eq!(f.disk("ch.tex"), "C1\nc2\n");
        review_ui::decide_document(&f.state, &doc, Decision::Reject);
        common::pump_until(TIMEOUT, || f.disk("ch.tex") == "c1\nc2\n");
        common::pump_for(Duration::from_millis(100));
        common::pump_until(TIMEOUT, || lemma_app::agent::watcher::is_idle(&f.state));

        f.external_write("ch.tex", "C1\nc2\n", 5);
        common::pump_for(Duration::from_millis(250));
        common::pump_until(TIMEOUT, || lemma_app::agent::watcher::is_idle(&f.state));
        let editor = f.open("ch.tex");
        assert_eq!(
            editor.document().text(),
            f.disk("ch.tex"),
            "the opened document shows stale text instead of the file on disk"
        );
    }

    // ----- F-3 / F-9: symlinked settings files -----

    /// `~/.config/lemma/config.toml` is a symlink into a dotfiles directory (GNU stow). Vim and
    /// Neovim write a symlinked file in place (backupcopy), which changes the target in the dotfiles
    /// directory: the reload must still happen.
    fn regress2_symlinked_config_reloads() {
        common::require_symlinks();
        let dir = common::temp_dir("settings-symlink");
        let (conf, dots) = (dir.join("conf"), dir.join("dotfiles"));
        std::fs::create_dir_all(&conf).unwrap();
        std::fs::create_dir_all(&dots).unwrap();
        std::fs::write(dots.join("config.toml"), "[editor]\nwrap = true\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dots.join("config.toml"), conf.join("config.toml")).unwrap();
        let files = SettingsFiles::next_to(conf.join("config.toml"));
        let seen: Rc<RefCell<Vec<ConfigFile>>> = Rc::default();
        let sink = seen.clone();
        let watcher = settings::Watcher::start(&files, move |file| sink.borrow_mut().push(file));
        assert_eq!(watcher.len(), 3);
        common::pump_for(Duration::from_millis(200));

        // Control: the link's own directory is watched (a new snippets.toml next to the link).
        std::fs::write(&files.snippets, "").unwrap();
        common::pump_until(TIMEOUT, || seen.borrow().contains(&ConfigFile::Snippets));

        // An in-place write through the link, as Vim does for a symlink.
        let mut file = std::fs::File::options()
            .write(true)
            .truncate(true)
            .open(&files.config)
            .unwrap();
        file.write_all(b"[editor]\nwrap = false\n").unwrap();
        drop(file);
        let reloaded = pump_until_or(Duration::from_secs(3), || {
            seen.borrow().contains(&ConfigFile::Config)
        });
        drop(watcher);
        assert!(
            reloaded,
            "config.toml (a symlink) was written through the link but no reload was scheduled: {:?}",
            seen.borrow()
        );
    }

    // ----- F-4 / F-10 / F-17: a closed tab keeps its view and buffer -----

    /// After its tab closes (and every Rust handle is gone), the editor's view and its buffer, with
    /// the whole text, tags and undo history, must be finalized.
    fn regress2_closed_tab_frees_its_buffer() {
        let f = fixture(
            "closed-tab-leak",
            &[
                ("main.tex", "main\n"),
                ("ch.tex", &"some text\n".repeat(200)),
            ],
        );
        let _main = f.open("main.tex");
        let editor = f.open("ch.tex");
        let drawn = Rc::new(Cell::new(false));
        let flag = drawn.clone();
        editor.after_first_frame(move |_| flag.set(true));
        common::pump_until(TIMEOUT, || drawn.get());
        common::pump_for(Duration::from_millis(50));

        let editor_weak = Rc::downgrade(&editor);
        let doc_weak = Rc::downgrade(editor.document());
        let view_weak = editor.view().downgrade();
        let buffer_weak = editor.buffer().downgrade();
        f.state.close_editor(&editor, true);
        drop(editor);
        let _ = pump_until_or(Duration::from_secs(2), || {
            editor_weak.upgrade().is_none()
                && doc_weak.upgrade().is_none()
                && view_weak.upgrade().is_none()
                && buffer_weak.upgrade().is_none()
        });

        assert!(editor_weak.upgrade().is_none(), "the Editor is kept");
        assert!(doc_weak.upgrade().is_none(), "the Document is kept");
        let (view, buffer) = (view_weak.upgrade(), buffer_weak.upgrade());
        let report = format!(
            "view alive: {} (refs {:?}), buffer alive: {} (refs {:?})",
            view.is_some(),
            view.as_ref().map(|v| v.ref_count()),
            buffer.is_some(),
            buffer.as_ref().map(|b| b.ref_count())
        );
        drop((view, buffer));
        assert!(
            buffer_weak.upgrade().is_none() && view_weak.upgrade().is_none(),
            "the closed tab's view and buffer were never finalized: {report}"
        );

        // Ctrl+W (`win.close-tab`) with no other handle on the editor: it goes while its tab is
        // being detached.
        let editor = f.open("ch.tex");
        let drawn = Rc::new(Cell::new(false));
        let flag = drawn.clone();
        editor.after_first_frame(move |_| flag.set(true));
        common::pump_until(TIMEOUT, || drawn.get());
        let (view_weak, buffer_weak) = (editor.view().downgrade(), editor.buffer().downgrade());
        drop(editor);
        WidgetExt::activate_action(&f.state.window, "win.close-tab", None).unwrap();
        let _ = pump_until_or(Duration::from_secs(2), || {
            f.state.editors().len() == 1
                && buffer_weak.upgrade().is_none()
                && view_weak.upgrade().is_none()
        });
        assert_eq!(f.state.editors().len(), 1, "the tab closed");
        assert!(
            buffer_weak.upgrade().is_none() && view_weak.upgrade().is_none(),
            "the view and buffer of a tab closed with Ctrl+W were never finalized"
        );
    }

    // ----- F-5 / F-13: [pdf] keys and live reload -----

    /// Puts the system style back when the test ends, even when it fails.
    struct StyleGuard;

    impl Drop for StyleGuard {
        fn drop(&mut self) {
            adw::StyleManager::default().set_color_scheme(adw::ColorScheme::Default);
            common::pump_for(Duration::from_millis(50));
        }
    }

    /// With a dark system style, the PDF is inverted (`pdf.dark_invert`, on by default). A reload of
    /// config.toml that turns `dark_invert` off must show the pages normally again.
    fn regress2_pdf_dark_invert_follows_reload() {
        let _guard = StyleGuard;
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);
        let f = fixture("pdf-dark-reload", &[("main.tex", "x\n")]);
        common::pump_until(TIMEOUT, || adw::StyleManager::default().is_dark());
        let pdf = f.state.pdf.get().expect("the PDF controller");
        common::pump_until(TIMEOUT, || pdf.is_dark());

        let mut config = (*f.state.config.get()).clone();
        config.pdf.dark_invert = false;
        f.state.set_config(Rc::new(config));
        common::pump_until(TIMEOUT, || !pdf.is_dark());
        assert!(
            !pdf.is_dark(),
            "config.toml now says dark_invert = false, but the PDF stays inverted"
        );
    }

    // ----- F-6: a malformed [keys] action name aborts -----

    /// Runs this binary with `probe`; returns its exit code (`None`: killed by a signal).
    fn run_probe(probe: &str) -> Option<i32> {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .env(CHILD_ENV, probe)
            .spawn()
            .expect("spawn the child");
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = child.try_wait().expect("wait for the child") {
                println!("  child {probe}: {status}");
                return status.code();
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child {probe} still running after {TIMEOUT:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `[keys] "win.toggle pdf" = "F7"` (a typo: a space) in config.toml at start-up.
    fn regress2_keys_bad_action_name_at_startup() {
        let code = run_probe("keys_startup");
        assert_eq!(
            code,
            Some(0),
            "an invalid [keys] action name at start-up killed the process (GTK aborts in \
             gtk_normalise_detailed_action_name); it must be reported and skipped"
        );
    }

    /// The same typo (`"win.build:"`) saved into config.toml while Lemma runs: the live reload
    /// must report it, not abort with the user's unsaved work.
    fn regress2_keys_bad_action_name_on_reload() {
        let code = run_probe("keys_reload");
        assert_eq!(
            code,
            Some(0),
            "an invalid [keys] action name in a live reload killed the process"
        );
    }

    pub(super) fn run_child(probe: &str) -> ExitCode {
        if gtk::init().is_err() {
            println!("SKIP: no display");
            return ExitCode::SUCCESS;
        }
        sourceview5::init();
        match probe {
            "keys_startup" => {
                let mut keys = KeysCfg::default();
                keys.bindings
                    .insert("win.toggle pdf".to_owned(), "F7".to_owned());
                lemma_app::app::set_accels(&common::application(), &keys);
                println!("  survived set_accels");
            }
            "keys_reload" => {
                let f = fixture("keys-reload", &[("main.tex", "x\n")]);
                let _editor = f.open("main.tex");
                let mut config = (*f.state.config.get()).clone();
                config
                    .keys
                    .bindings
                    .insert("win.build:".to_owned(), "<Control>b".to_owned());
                f.state.set_config(Rc::new(config));
                println!("  survived set_config");
            }
            other => panic!("unknown probe {other}"),
        }
        ExitCode::SUCCESS
    }

    // ----- F-7: a stale Overwrite toast -----

    /// Ctrl+S is refused (the file changed on disk) and the Overwrite toast appears; the user then
    /// closes the tab and discards the changes, and the file changes again. The toast stays, and its
    /// button must not write the discarded text over the newest file.
    fn regress2_stale_overwrite_after_discard() {
        let f = fixture(
            "stale-overwrite",
            &[("main.tex", "original\n"), ("other.tex", "o\n")],
        );
        let _other = f.open("other.tex");
        let editor = f.open("main.tex");
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.start_iter(), "UNWANTED EDIT\n");
        f.external_write("main.tex", "EXTERNAL v1\n", 5);
        f.state.save_document(editor.document());
        common::pump_until(TIMEOUT, || !overwrite_buttons(&f.state).is_empty());

        f.state.close_editor(&editor, true);
        drop(editor);
        common::pump_until(TIMEOUT, || {
            f.state.workspace.get(&f.path("main.tex")).is_none()
        });
        f.external_write("main.tex", "EXTERNAL v2 (newest)\n", 10);
        common::pump_for(Duration::from_millis(100));

        let stale = overwrite_buttons(&f.state);
        println!(
            "  Overwrite toasts still shown after the discard: {}",
            stale.len()
        );
        if let Some(button) = stale.first() {
            button.emit_clicked();
        }
        common::pump_for(Duration::from_millis(250));
        assert_eq!(
            f.disk("main.tex"),
            "EXTERNAL v2 (newest)\n",
            "the stale Overwrite wrote the discarded text over the newest file"
        );
    }

    // ----- F-8: Overwrite toasts pile up -----

    /// Three refused saves of the same document must leave one Overwrite toast, not three queued
    /// ones that each hold back every later toast until dismissed.
    fn regress2_overwrite_toasts_do_not_pile_up() {
        let f = fixture("overwrite-pile", &[("main.tex", "original\n")]);
        let editor = f.open("main.tex");
        let doc = editor.document().clone();
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.start_iter(), "typed\n");
        f.external_write("main.tex", "EXTERNAL\n", 5);
        for _ in 0..3 {
            // Ctrl+S, refused each time.
            f.state.save_document(&doc);
            common::pump_until(TIMEOUT, || !overwrite_buttons(&f.state).is_empty());
            common::pump_for(Duration::from_millis(100));
        }
        assert_eq!(f.disk("main.tex"), "EXTERNAL\n");
        let mut shown = 0;
        while !overwrite_buttons(&f.state).is_empty() && shown < 10 {
            shown += 1;
            assert!(dismiss_shown_toast(&f.state), "a toast with a close button");
            common::pump_for(Duration::from_millis(150));
        }
        assert_eq!(f.state.editors().len(), 1, "the tab is still open");
        assert_eq!(
            shown, 1,
            "the Overwrite toasts for main.tex were shown one after another"
        );
    }

    // ----- F-11: tab tooltips are markup -----

    /// A project in "Smith & Jones": the tab's tooltip (Pango markup in AdwTabPage) must show the
    /// path.
    fn regress2_tab_tooltip_path_with_ampersand() {
        let f = fixture("Smith & Jones", &[("main.tex", "x\n"), ("ch.tex", "y\n")]);
        let _main = f.open("main.tex");
        let _ch = f.open("ch.tex");
        let path = f.path("ch.tex").display().to_string();
        let _ = pump_until_or(Duration::from_secs(2), || {
            descendants(&f.state.tab_bar).into_iter().any(|w| {
                w.type_().name() == "AdwTab" && w.tooltip_text().as_deref() == Some(path.as_str())
            })
        });
        let tabs: Vec<gtk::Widget> = descendants(&f.state.tab_bar)
            .into_iter()
            .filter(|w| w.type_().name() == "AdwTab")
            .collect();
        assert!(!tabs.is_empty(), "the tab bar has tabs");
        let tooltips: Vec<(Option<glib::GString>, Option<glib::GString>)> = tabs
            .iter()
            .map(|t| (t.tooltip_markup(), t.tooltip_text()))
            .collect();
        println!("  (markup, text) of each tab: {tooltips:?}");
        assert!(
            tooltips
                .iter()
                .any(|(_, text)| text.as_deref() == Some(path.as_str())),
            "no tab shows the tooltip {path:?}: the unescaped '&' makes the markup invalid"
        );
    }

    // ----- F-14: a directory as FILE -----

    /// `lemma DIR` (`lemma .`, as with `nvim .`) must make DIR the project root, not fail to open it
    /// with DIR's parent as the root.
    fn regress2_directory_argument_is_the_root() {
        let dir = common::temp_dir("dir-argument");
        let project = dir.join("thesis");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("main.tex"), "x\n").unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_lemma"))
            .arg(&project)
            .args(["--quit-after-ms", "1"])
            .current_dir(&dir)
            .output()
            .expect("run lemma");
        let stderr = String::from_utf8_lossy(&out.stderr);
        print!("{stderr}");
        assert!(
            out.status.success() && !stderr.contains("Is a directory"),
            "`lemma {}` failed ({}): {stderr}",
            project.display(),
            out.status
        );
    }

    // ----- known item: memory -----

    /// A window in the background gives memory back after a while (ARCHITECTURE §7): the PDF cache
    /// keeps only the pages on screen. `trim_memory` does it at once.
    fn regress2_inactive_window_gives_memory_back() {
        let f = fixture("trim-inactive", &[("main.tex", "x\n")]);
        f.state.pdf_pane.set_visible(true);
        let _editor = f.open("main.tex");
        let pdf = f.state.pdf.get().expect("the PDF controller");
        pdf.open(&common::fixtures().join("pdf/stress.pdf"));
        let view = pdf.view().clone();
        let drawn = |view: &lemma_app::pdf::pdf_view::PdfView| {
            let visible = view.visible_pages();
            view.page_count() > 0
                && view.render_scale_q() > 0
                && !visible.is_empty()
                && visible.clone().all(|p| view.is_page_rendered(p))
        };
        common::pump_until(TIMEOUT, || drawn(&view));
        // Scroll through every page so the cache holds many.
        let content = view.layout().unwrap().content_size(view.zoom()).1;
        let step = f64::from(view.height()) * 0.8;
        let mut y = 0.0;
        while y < content {
            view.set_scroll_position(0.0, y);
            common::pump_until(TIMEOUT, || drawn(&view));
            y += step;
        }
        view.set_scroll_position(0.0, 0.0);
        common::pump_until(TIMEOUT, || drawn(&view));
        let full = view.cache_used();
        let visible = view.visible_pages().len();
        let page_bytes = full / view.page_count().max(1) as usize;
        println!(
            "  cache after scrolling: {:.1} MiB for {} pages, {visible} visible",
            full as f64 / f64::from(1 << 20),
            view.page_count()
        );
        assert!(
            full > 4 * visible * page_bytes.max(1),
            "the cache holds many pages"
        );

        // The window goes to the background: another window takes the focus.
        f.state.set_trim_delay(Duration::from_millis(200));
        let other = gtk::Window::builder()
            .application(&common::application())
            .default_width(200)
            .default_height(100)
            .build();
        other.present();
        let inactive = pump_until_or(Duration::from_secs(5), || !f.state.window.is_active());
        println!("  the window became inactive: {inactive}");
        if inactive {
            let trimmed = pump_until_or(Duration::from_secs(5), || view.cache_used() < full / 2);
            assert!(
                trimmed,
                "the background window kept its whole PDF cache: {} bytes",
                view.cache_used()
            );
        }
        other.destroy();
        // At once, through the API.
        f.state.trim_memory();
        assert!(
            view.cache_used() <= visible * page_bytes * 2,
            "the PDF cache keeps more than the pages on screen: {} bytes",
            view.cache_used()
        );
    }

    /// This process's resident memory in kB.
    fn rss_kb() -> i64 {
        std::fs::read_to_string("/proc/self/smaps_rollup")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("Rss:"))
                    .and_then(|v| v.split_whitespace().next()?.parse().ok())
            })
            .unwrap_or(0)
    }

    /// Opening the 60k-line `large.tex` costs tens of MiB; once its tab is closed most of that goes
    /// back to the system (the view and buffer are finalized, and the allocator trims its free
    /// pages). Before, every closed tab kept its view, buffer and the heap they had used.
    ///
    /// The process's memory is a noisy measure: how far the highlighter and the line heights got
    /// while the tab was open changes what opening takes by a third, and about one run in ten gives
    /// back a little less than half. So the tab is opened and closed up to three times, and one time
    /// that gives back more than half is enough; a tab that keeps its view and buffer gives back
    /// next to nothing every time.
    fn regress2_closed_large_tab_gives_memory_back() {
        if !cfg!(target_os = "linux") {
            println!("  SKIP: the memory is measured in Linux's /proc");
            return;
        }
        const ATTEMPTS: usize = 3;
        let large = std::fs::read_to_string(common::fixtures().join("large.tex")).unwrap();
        let f = fixture(
            "closed-large-tab",
            &[("main.tex", "x\n"), ("large.tex", &large)],
        );
        let trim_delay = Duration::from_millis(100);
        f.state.set_closed_tab_trim_delay(trim_delay);
        let _main = f.open("main.tex");
        common::pump_for(Duration::from_millis(150));
        let mut gave_back = false;
        for attempt in 1..=ATTEMPTS {
            // Free heap pages go back to the system (malloc_trim on glibc).
            lemma_app::heap::trim();
            let base = rss_kb();
            let editor = f.open("large.tex");
            let drawn = Rc::new(Cell::new(false));
            let flag = drawn.clone();
            editor.after_first_frame(move |_| flag.set(true));
            common::pump_until(TIMEOUT, || drawn.get());
            common::pump_for(Duration::from_millis(200));
            let open = rss_kb();
            f.state.close_editor(&editor, true);
            drop(editor);
            common::pump_for(trim_delay + Duration::from_millis(200));
            let closed = rss_kb();
            println!(
                "  RSS: +{:.1} MiB with large.tex open, +{:.1} MiB after its tab closed",
                (open - base) as f64 / 1024.0,
                (closed - base) as f64 / 1024.0
            );
            if attempt == 1 {
                assert!(open - base > 8 << 10, "opening large.tex costs memory");
            }
            if (closed - base) * 2 < open - base {
                gave_back = true;
                break;
            }
        }
        assert!(
            gave_back,
            "closing the tab gave back less than half of what opening it took, {ATTEMPTS} times"
        );
    }
}
