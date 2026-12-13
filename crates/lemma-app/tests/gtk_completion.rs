//! The completion provider, its triggers, activation, and Tab precedence (WP2.9a acceptance;
//! ARCHITECTURE §5 "Completion", "Snippets").
//!
//! The project is a copy of `tests/fixtures/proj` (two files, a bibliography and an `.aux`), with
//! `\Z` defined, a figure and a word list added.
//!
//! - **In process:** the proposals in every context, the trigger policy on the scanner's real
//!   contexts, accepting each kind of proposal, Tab precedence 1–4 through the key layer, the
//!   project feed (included files, `.bib`, `.aux`, packages, files other programs change),
//!   `--demo completion`, and the per-keystroke cost (`perf_completion_keystroke`, with
//!   `--ignored`).
//! - **Real input** (`popup_on_real_key_events`, see `broadway_input`): the popup opens while
//!   typing, Enter accepts, Tab moves between the stops GtkSourceView manages, steps out, and
//!   indents, Escape closes, in plain editing and in Vim insert mode.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_completion`.

mod broadway_input;
mod common;

use adw::prelude::*;
use broadway_input::{Browser, CONTROL, SHIFT};
use gtk::gdk;
use lemma_app::editor::completion::{self, Trigger};
use lemma_app::editor::keys::{self, KeyEvent};
use lemma_app::editor::{Editor, VimMode, spell};
use lemma_app::window::WindowState;
use lemma_app::workspace::Workspace;
use lemma_complete::{Insert, Item, ItemKind};
use lemma_config::Config;
use lemma_core::{Origin, ProjectRoot, TextEdit};
use std::cell::Cell;
use std::future::Future;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

const REAL_CHILD: &str = "real_input_completion";
const DEMO_CHILD: &str = "real_display_demo";

fn main() -> ExitCode {
    if broadway_input::is_child() {
        return common::run(&[
            (REAL_CHILD, real_child),
            (DEMO_CHILD, demo_child),
            (typing_tests::REAL_CHILD, typing_tests::real_child),
        ]);
    }
    let mut tests: Vec<common::Test> = vec![
        ("popup_on_real_key_events", popup_on_real_key_events),
        ("proposals_in_every_context", proposals_in_every_context),
        ("the_project_feed_reads_the_project", project_feed),
        (
            "the_project_feed_follows_files_on_disk",
            project_feed_follows_the_disk,
        ),
        (
            "the_project_feed_follows_files_on_disk_at_its_cap",
            project_feed_at_its_cap,
        ),
        (
            "the_project_feed_finds_the_root_of_a_chapter",
            project_feed_from_a_chapter,
        ),
        (
            "the_project_feed_reads_local_packages",
            project_feed_reads_local_packages,
        ),
        (
            "the_project_feed_follows_files_outside_the_folder",
            project_feed_outside_the_folder,
        ),
        (
            "the_project_feed_reads_a_linked_chapter_whose_tab_closed",
            project_feed_linked_chapter_closed,
        ),
        (
            "file_names_latex_misreads_are_not_proposed",
            unsafe_file_names,
        ),
        (
            "file_names_are_named_once_per_document_until_its_includes_change",
            file_names_named_once,
        ),
        ("triggers_on_the_scanners_contexts", triggers),
        ("accepting_each_kind_of_proposal", accepting),
        ("accepted_proposals_rank_higher", recency),
        ("tab_precedence_through_the_key_layer", tab_precedence),
        (
            "tab_is_the_input_methods_while_it_composes",
            tab_while_composing,
        ),
        (
            "word_popups_select_only_unfinished_words",
            word_popups_select_unfinished_words,
        ),
        ("detach_disconnects_everything", detach),
        (
            "end_offers_the_environment_that_is_open",
            end_offers_the_open_environment,
        ),
        (
            "one_reindex_job_per_document_at_a_time",
            reindex_single_flight,
        ),
        (
            "no_completion_or_snippets_outside_latex",
            no_completion_outside_latex,
        ),
        ("demo_completion_shows_the_popup", demo),
    ];
    tests.extend_from_slice(typing_tests::TESTS);
    tests.extend_from_slice(typing_tests::REGRESS_TESTS);
    if std::env::args().any(|a| a == "--ignored" || a == "--include-ignored") {
        tests.push(("perf_completion_keystroke", perf_keystroke));
        tests.push(("perf_completion_end_large_tex", perf_end_large));
        tests.push(("perf_completion_file_names", perf_file_names));
        tests.extend_from_slice(typing_tests::IGNORED);
    }
    common::run(&tests)
}

const TIMEOUT: Duration = Duration::from_secs(10);

fn block_on<F: Future>(f: F) -> F::Output {
    glib::MainContext::default().block_on(f)
}

// ───────────── Fixture ─────────────

struct Fixture {
    state: Rc<WindowState>,
    editor: Rc<Editor>,
    /// The text main.tex was opened with.
    original: String,
}

/// The project: `tests/fixtures/proj` plus `\Z`, a probe line before `\printbibliography`, a
/// figure and a word list.
fn project(name: &str) -> PathBuf {
    let dir = common::temp_dir(name);
    let src = common::fixtures().join("proj");
    std::fs::create_dir_all(dir.join("chapters")).unwrap();
    std::fs::create_dir_all(dir.join("figures")).unwrap();
    let main = std::fs::read_to_string(src.join("main.tex"))
        .unwrap()
        .replace(
            "\\newcommand{\\Hom}",
            "\\newcommand{\\Z}{\\mathbb{Z}}\n\\newcommand{\\Hom}",
        )
        .replace("\\printbibliography", "PROBE\n\\printbibliography");
    std::fs::write(dir.join("main.tex"), main).unwrap();
    for file in ["refs.bib", "main.aux", "chapters/yoneda.tex"] {
        std::fs::copy(src.join(file), dir.join(file)).unwrap();
    }
    std::fs::write(dir.join("figures/plot.pdf"), b"%PDF-1.4\n").unwrap();
    std::fs::write(dir.join("words.txt"), "quasicoherent\nMac Lane\n").unwrap();
    // An unrelated document next to the project: never part of its index.
    std::fs::write(
        dir.join("other.tex"),
        "\\documentclass{article}\n\\newcommand{\\Unrelated}{u}\n\\begin{document}\n\
         \\section{Other}\\label{other:label}\n\\end{document}\n",
    )
    .unwrap();
    dir
}

fn fixture(name: &str, vim: bool) -> Fixture {
    fixture_at(&project(name), "main.tex", vim)
}

/// A window on the project in `dir`, showing `file`.
fn fixture_at(dir: &std::path::Path, file: &str, vim: bool) -> Fixture {
    fixture_with(dir, file, |config| config.editor.vim = vim)
}

/// [`fixture_at`] with `edit` applied to the test configuration.
fn fixture_with(dir: &std::path::Path, file: &str, edit: impl FnOnce(&mut Config)) -> Fixture {
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_cursor_blink(false);
        settings.set_gtk_enable_animations(false);
    }
    let dir = dir.to_path_buf();
    let mut config = Config::default();
    config.build.on_save = false;
    config.build.on_agent_turn_end = false;
    config.spell.word_lists = vec![dir.join("words.txt")];
    // Spell checking (WP2.9b) is not under test here.
    config.spell.enabled = false;
    config.agent.node = "/nonexistent/lemma-test/node".into();
    config.agent.claude = "/nonexistent/lemma-test/claude".into();
    config.agent.adapter_dir = dir.join(".no-adapter");
    edit(&mut config);
    let app = common::application();
    let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
    let state = WindowState::new(&app, Rc::new(config), None, ws, true);
    lemma_app::app::set_accels(&app, &state.config.keys);
    state.window.set_default_size(900, 700);
    state.pdf_pane.set_visible(false);
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    let editor = block_on(state.open_file(&dir.join(file))).expect("open");
    // The view is the window's focus widget. (Not `has_focus`: on the shared Broadway display
    // another test process's window may be the active one.)
    common::pump_until(TIMEOUT, || editor.view().is_focus());
    let original = editor.document().text();
    let f = Fixture {
        state,
        editor,
        original,
    };
    f.settle();
    f
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.window.destroy();
        common::pump_for(Duration::from_millis(20));
    }
}

impl Fixture {
    fn buffer(&self) -> &sourceview5::Buffer {
        self.editor.buffer()
    }

    fn text(&self) -> String {
        self.editor.document().text()
    }

    /// Back to the text main.tex was opened with (ending snippet sessions first).
    fn reset(&self) {
        lemma_app::editor::snippets::end_snippet_sessions(self.editor.view());
        // Not `set_text`: Vim's insert mode keeps a user action open, and `set_text` is an
        // irreversible action.
        let buffer = self.buffer();
        let (mut start, mut end) = buffer.bounds();
        buffer.delete(&mut start, &mut end);
        buffer.insert(&mut start, &self.original);
    }

    /// Waits until the project feed has nothing left to do.
    fn settle(&self) {
        completion::refresh_project(&self.state);
        common::pump_until(TIMEOUT, || !completion::project_busy(&self.state));
    }

    /// The line that holds the probe (`PROBE` at first).
    fn probe_line(&self) -> i32 {
        let text = self.text();
        let at = text.find("\n\\printbibliography").expect("the probe line");
        i32::try_from(text[..at].matches('\n').count()).unwrap()
    }

    /// The probe line's text.
    fn probe_text(&self) -> String {
        let line = usize::try_from(self.probe_line()).unwrap();
        self.text().split('\n').nth(line).unwrap().to_owned()
    }

    /// Makes the probe line `before` + `after` with the cursor between them. Like every edit
    /// that is not typing, it ends the snippet sessions first.
    fn probe(&self, before: &str, after: &str) {
        lemma_app::editor::snippets::end_snippet_sessions(self.editor.view());
        let line = self.probe_line();
        let buffer = self.buffer();
        let mut start = buffer.iter_at_line(line).unwrap();
        let mut end = start;
        if !end.ends_line() {
            end.forward_to_line_end();
        }
        buffer.delete(&mut start, &mut end);
        buffer.insert(&mut start, &format!("{before}{after}"));
        let cursor = buffer
            .iter_at_line_index(line, i32::try_from(before.len()).unwrap())
            .unwrap();
        buffer.place_cursor(&cursor);
    }

    /// The proposals with the cursor after `before` on the probe line.
    fn items(&self, before: &str, after: &str) -> Vec<Item> {
        self.probe(before, after);
        completion::items_at_cursor(&self.state, &self.editor)
    }

    fn labels(&self, before: &str) -> Vec<String> {
        self.items(before, "")
            .into_iter()
            .map(|i| i.label)
            .collect()
    }

    fn cursor_offset(&self) -> i32 {
        let buffer = self.buffer();
        let line = self.probe_line();
        buffer.iter_at_mark(&buffer.get_insert()).offset()
            - buffer.iter_at_line(line).unwrap().offset()
    }

    fn wait(&self, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; probe line {:?}, popup visible {}, shown {:?}, \
                 focus {}",
                self.probe_text(),
                completion::popup_visible(&self.editor),
                labels_of(&completion::shown_items(&self.state, &self.editor)),
                self.editor.view().has_focus()
            );
            common::pump_for(Duration::from_millis(5));
        }
    }

    fn accept(&self, label: &str) {
        let item = completion::items_at_cursor(&self.state, &self.editor)
            .into_iter()
            .find(|i| i.label == label)
            .unwrap_or_else(|| panic!("no proposal {label:?} at {:?}", self.probe_text()));
        completion::accept(&self.state, &self.editor, &item);
        common::pump_for(Duration::from_millis(5));
    }

    /// One key press through the key layer, Vim and the text view's insertion (as M1 tests do).
    fn press(&self, keyval: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        let event = KeyEvent {
            keyval,
            keycode: 0,
            state,
            vim: self.editor.vim().is_some(),
        };
        let result = keys::dispatch(self.editor.view(), &event);
        if result == glib::Propagation::Proceed
            && !state.intersects(gdk::ModifierType::CONTROL_MASK)
        {
            let consumed = self
                .editor
                .vim()
                .is_some_and(|im| common::feed_vim_key(&im, self.editor.view(), keyval, state));
            if !consumed && let Some(c) = keyval.to_unicode().filter(|c| !c.is_control()) {
                self.buffer()
                    .insert_interactive_at_cursor(&c.to_string(), true);
            }
        }
        common::pump_for(Duration::from_millis(2));
        result
    }

    fn type_text(&self, text: &str) {
        for c in text.chars() {
            self.press(broadway_input::keyval(c), gdk::ModifierType::empty());
        }
    }
}

// ───────────── Proposals in every context ─────────────

fn proposals_in_every_context() {
    let f = fixture("contexts", false);
    // Commands in math: `\fr` → `\frac` first, a snippet with two stops.
    let items = f.items("$x = \\fr", "$");
    assert_eq!(items[0].label, "\\frac", "{:?}", labels_of(&items));
    assert!(matches!(items[0].insert, Insert::Snippet(_)));
    assert_eq!(items[0].kind, ItemKind::Command);
    assert!(items.len() <= 50);
    // Text-only commands are hidden in math, shown in text.
    assert!(!f.labels("$\\sectio").contains(&"\\section".to_owned()));
    assert!(f.labels("\\sectio").contains(&"\\section".to_owned()));
    // Commands that belong in text come after the math ones in math (`\frame` after `\frac`,
    // `\cfrac`, `\dfrac`, `\tfrac`, `\frown`, `\mathfrak`), and math-only ones are not offered
    // in text.
    let math = f.labels("$x = \\fr");
    let text_ones = ["\\frame", "\\framebox", "\\footref", "\\figurename"];
    let first_text = math
        .iter()
        .position(|l| text_ones.contains(&l.as_str()))
        .unwrap_or(math.len());
    for name in [
        "\\frac",
        "\\cfrac",
        "\\dfrac",
        "\\tfrac",
        "\\frown",
        "\\mathfrak",
    ] {
        assert!(
            math.iter()
                .position(|l| l == name)
                .is_some_and(|p| p < first_text),
            "{name} before the text commands: {math:?}"
        );
    }
    let text = f.labels("see \\fr");
    assert!(!text.contains(&"\\frac".to_owned()), "{text:?}");
    assert!(text.contains(&"\\frame".to_owned()), "{text:?}");
    // Glyphs: symbols, and the user's `\Z` (ℤ) from the preamble.
    let alpha = f.items("$\\alph", "$");
    assert_eq!(alpha[0].label, "\\alpha");
    assert_eq!(alpha[0].glyph, Some('α'));
    let z = f.items("$\\Z", "$");
    let user_z = z.iter().find(|i| i.label == "\\Z").expect("the user's \\Z");
    assert_eq!(user_z.kind, ItemKind::UserMacro);
    assert_eq!(user_z.glyph, Some('ℤ'));
    // Environments after `\begin{`.
    let envs = f.labels("\\begin{al");
    assert_eq!(&envs[..3], ["align", "align*", "alignat"], "{envs:?}");
    // The project's theorems are environments too.
    assert!(f.labels("\\begin{lem").contains(&"lemma".to_owned()));
    // References: labels of both files with their `.aux` numbers.
    let refs = f.items("see \\ref{", "}");
    let yoneda = refs
        .iter()
        .find(|i| i.label == "lem:yoneda")
        .expect("a label of chapters/yoneda.tex");
    assert_eq!(yoneda.kind, ItemKind::Label);
    let detail = yoneda.detail.as_deref().unwrap_or("");
    assert!(
        detail.contains("2.1") && detail.contains("lemma"),
        "{detail}"
    );
    let eq = f.items("see \\eqref{eq:co", "}");
    assert_eq!(eq[0].label, "eq:cocycle");
    assert!(eq[0].detail.as_deref().unwrap_or("").contains("(1)"));
    // Citations with author and year, also after a comma.
    let cites = f.items("\\cite{", "}");
    let mac_lane = cites
        .iter()
        .find(|i| i.label == "MacLane")
        .expect("MacLane");
    let detail = mac_lane.detail.as_deref().unwrap_or("");
    assert!(
        detail.contains("Mac Lane") && detail.contains("1998"),
        "{detail}"
    );
    assert!(
        f.labels("\\cite{SGA1, Vis")
            .first()
            .is_some_and(|l| l == "Vistoli")
    );
    // Files and packages.
    assert!(
        f.labels("\\includegraphics{")
            .contains(&"figures/plot.pdf".to_owned())
    );
    assert!(
        f.labels("\\input{chap")
            .contains(&"chapters/yoneda".to_owned())
    );
    assert!(
        f.labels("\\usepackage{amsm")
            .contains(&"amsmath".to_owned())
    );
    // An exact line-begin snippet trigger hides everything else.
    let thm = f.items("  thm", "");
    assert_eq!(labels_of(&thm), ["thm"]);
    assert_eq!(thm[0].kind, ItemKind::Snippet);
    // Words in text: the word list and the project's own words; never in math.
    assert!(f.labels("a quasi").contains(&"quasicoherent".to_owned()));
    assert!(f.labels("The Lor").contains(&"Lorem".to_owned()));
    assert!(!f.labels("$quasi").contains(&"quasicoherent".to_owned()));
    // Nothing in comments, and nothing for label definitions.
    assert!(f.items("% \\fr", "").is_empty());
    assert!(f.items("\\label{se", "}").is_empty());
    // A typed text that is exactly a complete proposal is proposed, but not preselected: Enter
    // makes a new line after `\item`.
    let item = f.items("\\item", "");
    assert_eq!(item[0].label, "\\item");
    assert!(completion::show(&f.state, &f.editor));
    assert!(!completion::popup_selects_first(&f.state, &f.editor));
    f.probe("\\ite", "");
    assert!(completion::show(&f.state, &f.editor));
    assert!(completion::popup_selects_first(&f.state, &f.editor));
    completion::hide(&f.state, &f.editor);
}

fn labels_of(items: &[Item]) -> Vec<&str> {
    items.iter().map(|i| i.label.as_str()).collect()
}

/// The feed indexes the included chapter and the bibliography, reads the `.aux`, and loads
/// the packages' command tables; an edit is indexed after a short delay. The chapter's words
/// follow what Lemma saves in it, in its tab or closed, from the next build on.
fn project_feed() {
    let f = fixture("feed", false);
    let index = f.state.workspace.index.borrow();
    assert!(
        index
            .files
            .keys()
            .any(|p| p.ends_with("chapters/yoneda.tex")),
        "{:?}",
        index.files.keys().collect::<Vec<_>>()
    );
    assert_eq!(index.all_bib().len(), 4);
    assert_eq!(
        index.aux.labels.get("thm:fpqc").map(|(n, _)| n.as_str()),
        Some("3.2")
    );
    drop(index);
    let packages = completion::loaded_packages(&f.state);
    for package in ["mathtools", "hyperref", "class-amsart"] {
        assert!(packages.contains(&package), "{package} in {packages:?}");
    }
    // `\coloneqq` comes from mathtools.
    assert!(f.labels("$\\colone").contains(&"\\coloneqq".to_owned()));
    // A new label is proposed once the edit is indexed.
    f.probe("\\label{sec:new}", "");
    f.wait("the edit to be indexed", || {
        !completion::project_busy(&f.state)
            && f.state
                .workspace
                .index
                .borrow()
                .find_label("sec:new")
                .is_some()
    });
    assert!(f.labels("\\ref{sec:n").contains(&"sec:new".to_owned()));
    // A new macro decides `if_undefined` bodies.
    assert!(!completion::macro_defined(&f.state, "Ker"));
    f.probe("\\DeclareMathOperator{\\Ker}{Ker}", "");
    f.wait("the macro to be indexed", || {
        completion::macro_defined(&f.state, "Ker")
    });
    // After a build: the new `.aux` (beside the PDF), the changed bibliography, new files.
    let dir = f.state.workspace.root().path().to_path_buf();
    std::fs::create_dir_all(dir.join(".build")).unwrap();
    let aux =
        std::fs::read_to_string(dir.join("main.aux")).unwrap() + "\\newlabel{sec:new}{{9.9}{7}}\n";
    std::fs::write(dir.join(".build/main.aux"), aux).unwrap();
    let bib = std::fs::read_to_string(dir.join("refs.bib")).unwrap()
        + "\n@book{Lurie, author = {Lurie, Jacob}, title = {Higher Topos Theory}, year = {2009}}\n";
    std::fs::write(dir.join("refs.bib"), bib).unwrap();
    std::fs::write(dir.join("figures/new.png"), b"").unwrap();
    let builds = completion::base_word_builds(&f.state);
    completion::refresh_after_build(&f.state, Some(&dir.join(".build/main.pdf")));
    f.wait("the build's files to be read", || {
        !completion::project_busy(&f.state)
    });
    // No `.tex` file read from disk changed: their words are not collected again.
    assert_eq!(completion::base_word_builds(&f.state), builds);
    let refs = f.items("\\ref{sec:n", "}");
    let new = refs.iter().find(|i| i.label == "sec:new").expect("sec:new");
    assert!(
        new.detail.as_deref().unwrap_or("").contains("9.9"),
        "{new:?}"
    );
    let cites = f.labels("\\cite{Lur");
    assert_eq!(cites.first().map(String::as_str), Some("Lurie"));
    assert!(
        f.labels("\\includegraphics{")
            .contains(&"figures/new.png".to_owned())
    );
    // The chapter read from disk, saved with a new word while open and closed, then saved
    // again while closed (as an agent's edit is): no discovery job reads these texts, yet the
    // next build's pass collects the words of the file as saved.
    let idle =
        || lemma_app::agent::watcher::is_idle(&f.state) && !completion::project_busy(&f.state);
    let chapter_path = dir.join("chapters/yoneda.tex");
    let chapter = block_on(f.state.open_file(&chapter_path)).expect("open the chapter");
    let buffer = chapter.buffer();
    buffer.insert(&mut buffer.end_iter(), "\nA quasitriangular case.\n");
    block_on(chapter.document().save()).unwrap();
    // The file monitor sees the save while the tab is open (Lemma's own write).
    common::pump_for(Duration::from_millis(100));
    common::pump_until(TIMEOUT, idle);
    f.state.close_editor(&chapter, false);
    drop(chapter);
    common::pump_until(TIMEOUT, idle);
    completion::refresh_after_build(&f.state, None);
    f.wait("the word saved in the chapter's tab", || {
        !completion::project_busy(&f.state)
            && f.labels("A quasitri")
                .contains(&"quasitriangular".to_owned())
    });
    let closed = block_on(f.state.workspace.get_or_load(&chapter_path)).unwrap();
    assert!(!closed.is_open());
    let end = closed.text().len();
    closed
        .apply_edits(
            &[TextEdit::insert(end, "A pseudomonotone case.\n")],
            Origin::User,
        )
        .unwrap();
    block_on(closed.save()).unwrap();
    common::pump_for(Duration::from_millis(100));
    common::pump_until(TIMEOUT, idle);
    completion::refresh_after_build(&f.state, None);
    f.wait("the word saved in the closed chapter", || {
        !completion::project_busy(&f.state)
            && f.labels("A pseudomon")
                .contains(&"pseudomonotone".to_owned())
    });
}

/// File arguments propose only names LaTeX reads as file names: not one with `%` (a comment),
/// `#`, a brace or (outside Windows, where it is no separator) a backslash, which would break the
/// document or name another file. Such a file appearing does not list the project's files again.
fn unsafe_file_names() {
    let dir = project("unsafe-file-names");
    let mut odd = vec!["50%.png", "a#b.png", "{x}.png"];
    if cfg!(unix) {
        odd.push("back\\slash.png");
    }
    for name in &odd {
        std::fs::write(dir.join("figures").join(name), b"").unwrap();
    }
    let f = fixture_at(&dir, "main.tex", false);
    let files = f.labels("\\includegraphics{");
    assert!(files.contains(&"figures/plot.pdf".to_owned()), "{files:?}");
    assert!(
        !files
            .iter()
            .any(|f| f.contains(['%', '#', '{', '}']) || f.contains("slash")),
        "{files:?}"
    );
    // A file LaTeX cannot name, created by another program: the list stays as it is.
    let idle =
        || lemma_app::agent::watcher::is_idle(&f.state) && !completion::project_busy(&f.state);
    common::pump_until(TIMEOUT, idle);
    let walks = completion::file_walks(&f.state);
    std::fs::write(dir.join("figures/c%d.png"), b"").unwrap();
    common::pump_for(Duration::from_millis(200));
    common::pump_until(TIMEOUT, idle);
    assert_eq!(completion::file_walks(&f.state), walks);
    // One it can: listed.
    std::fs::write(dir.join("figures/drawn.png"), b"").unwrap();
    f.wait("the new image", || {
        f.labels("\\includegraphics{")
            .contains(&"figures/drawn.png".to_owned())
    });
}

/// Every completion gives the completer the file names its document writes (from the root's
/// directory, or from an import directory: `../img/plot.png` below `\subimport{parts/}`). The
/// directory is worked out once per document: completing again, in another tab, or after a
/// `\label` was typed and the document indexed again, resolves no path on the file system
/// (`workspace::normalizations`). A change to what reaches the document (the `\subimport` made
/// an `\input`) is followed.
fn file_names_named_once() {
    let dir = common::temp_dir("file-names-once");
    std::fs::create_dir_all(dir.join("chapters")).unwrap();
    std::fs::create_dir_all(dir.join("parts")).unwrap();
    std::fs::create_dir_all(dir.join("img")).unwrap();
    std::fs::write(
        dir.join("main.tex"),
        "\\documentclass{book}\n\\usepackage{graphicx,import}\n\\begin{document}\n\
         \\input{chapters/intro}\n\\subimport{parts/}{p}\n\\end{document}\n",
    )
    .unwrap();
    std::fs::write(dir.join("chapters/intro.tex"), "Intro.\n").unwrap();
    std::fs::write(dir.join("parts/p.tex"), "Part.\n").unwrap();
    std::fs::write(dir.join("img/plot.png"), b"").unwrap();
    let f = fixture_at(&dir, "main.tex", false);
    let intro = block_on(f.state.open_file(&dir.join("chapters/intro.tex"))).unwrap();
    let part = block_on(f.state.open_file(&dir.join("parts/p.tex"))).unwrap();
    // A file argument at the end of each document.
    for editor in [&f.editor, &intro, &part] {
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.end_iter(), "\\includegraphics{");
        buffer.place_cursor(&buffer.end_iter());
    }
    f.settle();
    // The names it proposes, and how many paths that resolved on the file system.
    let names = |editor: &Editor| -> (Vec<String>, u64) {
        let before = lemma_app::workspace::normalizations();
        let names = completion::items_at_cursor(&f.state, editor)
            .into_iter()
            .map(|i| i.label)
            .collect();
        (names, lemma_app::workspace::normalizations() - before)
    };
    let has = |editor: &Editor, name: &str| {
        let (names, _) = names(editor);
        names.iter().any(|n| n == name)
    };
    f.wait("the names", || {
        has(&part, "../img/plot.png") && has(&intro, "img/plot.png")
    });
    assert!(has(&f.editor, "img/plot.png"));
    for editor in [&part, &intro, &part, &f.editor, &part] {
        let (_, resolved) = names(editor);
        assert_eq!(resolved, 0, "paths resolved by a completion");
    }
    // A label typed in the chapter: indexed again, the names stay.
    let buffer = intro.buffer();
    buffer.insert(&mut buffer.start_iter(), "\\label{sec:intro}\n");
    common::pump_for(Duration::from_millis(50));
    f.settle();
    assert!(
        f.state
            .workspace
            .index
            .borrow()
            .find_label("sec:intro")
            .is_some()
    );
    for editor in [&intro, &part] {
        let (_, resolved) = names(editor);
        assert_eq!(resolved, 0, "paths resolved after a re-index");
    }
    assert!(has(&part, "../img/plot.png"));
    // The part read through `\input`: from the root's directory.
    let text = f.editor.document().text();
    let at = text.find("\\subimport{parts/}{p}").unwrap();
    f.editor
        .document()
        .apply_edits(
            &[TextEdit {
                range: at..at + "\\subimport{parts/}{p}".len(),
                text: "\\input{parts/p}".into(),
            }],
            Origin::User,
        )
        .unwrap();
    f.wait("the part's names from the root's directory", || {
        !completion::project_busy(&f.state)
            && has(&part, "img/plot.png")
            && !has(&part, "../img/plot.png")
    });
}

/// Files another program writes reach the feed without a build: a citation key added to the
/// bibliography, a label added to the chapter (not open), an image created and one deleted
/// (file arguments). Saving a document (written through a temporary file renamed onto it)
/// does not list the project's files again.
fn project_feed_follows_the_disk() {
    let f = fixture("feed-disk", false);
    let dir = f.state.workspace.root().path().to_path_buf();
    let idle =
        || lemma_app::agent::watcher::is_idle(&f.state) && !completion::project_busy(&f.state);
    common::pump_until(TIMEOUT, idle);
    let walks = completion::file_walks(&f.state);
    f.probe("Saved here.", "");
    block_on(f.editor.document().save()).unwrap();
    common::pump_for(Duration::from_millis(200));
    common::pump_until(TIMEOUT, idle);
    assert_eq!(
        completion::file_walks(&f.state),
        walks,
        "a save lists the files"
    );
    let bib = std::fs::read_to_string(dir.join("refs.bib")).unwrap()
        + "\n@book{Lurie, author = {Lurie, Jacob}, title = {Higher Topos Theory}, year = {2009}}\n";
    std::fs::write(dir.join("refs.bib"), bib).unwrap();
    let builds = completion::base_word_builds(&f.state);
    let chapter = std::fs::read_to_string(dir.join("chapters/yoneda.tex")).unwrap()
        + "\\section{Elsewhere}\\label{sec:elsewhere}\nThe zygomorphic case.\n";
    std::fs::write(dir.join("chapters/yoneda.tex"), &chapter).unwrap();
    std::fs::write(dir.join("figures/drawn.png"), b"").unwrap();
    std::fs::remove_file(dir.join("figures/plot.pdf")).unwrap();
    f.wait("the files written elsewhere", || {
        let index = f.state.workspace.index.borrow();
        index.find_label("sec:elsewhere").is_some()
            && index.all_bib().iter().any(|e| e.key == "Lurie")
    });
    assert!(f.labels("\\cite{Lur").contains(&"Lurie".to_owned()));
    assert!(
        f.labels("\\ref{sec:else")
            .contains(&"sec:elsewhere".to_owned())
    );
    // The chapter's words follow its text; the same text read again collects nothing.
    f.wait("the chapter's new word", || {
        !completion::project_busy(&f.state)
            && f.labels("The zygom").contains(&"zygomorphic".to_owned())
    });
    let builds = completion::base_word_builds(&f.state) - builds;
    assert!(builds >= 1, "{builds} word builds");
    let builds = completion::base_word_builds(&f.state);
    std::fs::write(dir.join("chapters/yoneda.tex"), &chapter).unwrap();
    let chapter_path = lemma_app::workspace::normalize(&dir.join("chapters/yoneda.tex"));
    assert!(completion::disk_changed(&f.state, &chapter_path, false));
    common::pump_until(TIMEOUT, idle);
    assert_eq!(completion::base_word_builds(&f.state), builds);
    f.wait("the new image", || {
        let files = f.labels("\\includegraphics{");
        files.contains(&"figures/drawn.png".to_owned())
            && !files.contains(&"figures/plot.pdf".to_owned())
    });
    assert!(completion::file_walks(&f.state) > walks);
    // The chapters' directory moved out of the project (`mv`): its files get no events of their
    // own, yet their labels and their place in the file list go.
    let outside = common::temp_dir("feed-disk-moved-out");
    std::fs::remove_dir(&outside).unwrap();
    std::fs::rename(dir.join("chapters"), &outside).unwrap();
    f.wait("the chapters moved out", || {
        f.state
            .workspace
            .index
            .borrow()
            .find_label("sec:elsewhere")
            .is_none()
            && !f
                .labels("\\input{")
                .iter()
                .any(|file| file.starts_with("chapters/"))
    });
}

/// At the cap of files read from disk (300, `MAX_DISK_FILES`), a file of the index that another
/// program changes is still read again, and the files past the cap stay out: the file read
/// again does not give its place to them. The 40 packages of the preamble, looked for next to
/// the root, take no place from the chapters either, and after a build the main thread looks
/// them up without the file system (`workspace::normalizations`).
fn project_feed_at_its_cap() {
    let dir = common::temp_dir("feed-cap");
    // 300 includes: `aaa.tex`, whose own includes are past the cap (and listed first, as the
    // index orders its files by path), then 299 chapters.
    let mut main = String::from("\\documentclass{article}\n");
    for package in DISTRIBUTION_PACKAGES {
        main += &format!("\\usepackage{{{package}}}\n");
    }
    main += "\\begin{document}\n\\input{aaa}\n";
    let mut aaa = String::new();
    std::fs::create_dir_all(dir.join("c")).unwrap();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    for i in 0..299 {
        main += &format!("\\input{{c/c{i:03}}}\n");
        let chapter = format!("\\section{{Chapter {i}}}\\label{{c:{i}}}\n");
        std::fs::write(dir.join(format!("c/c{i:03}.tex")), chapter).unwrap();
    }
    for i in 0..5 {
        aaa += &format!("\\input{{sub/s{i}}}\n");
        let sub = format!("\\section{{Sub {i}}}\\label{{s:{i}}}\n");
        std::fs::write(dir.join(format!("sub/s{i}.tex")), sub).unwrap();
    }
    main += "\\end{document}\n";
    std::fs::write(dir.join("main.tex"), main).unwrap();
    std::fs::write(dir.join("aaa.tex"), aaa).unwrap();
    let f = fixture_at(&dir, "main.tex", false);
    // The lint of the opened root too: its findings, shown when chktex is done, resolve paths
    // of their own (counted below if a slow run ends after the build).
    let idle = || {
        lemma_app::agent::watcher::is_idle(&f.state)
            && !completion::project_busy(&f.state)
            && lemma_app::lint::is_idle(&f.state)
    };
    let has = |label: &str| f.state.workspace.index.borrow().find_label(label).is_some();
    common::pump_until(TIMEOUT, idle);
    assert!(has("c:298") && !has("s:0"), "the cap");
    let packages = completion::loaded_packages(&f.state);
    assert!(packages.contains(&"tikz"), "{packages:?}");
    // After a build the packages are looked for again, on the jobs thread: the main thread
    // resolves none of their paths on the file system (it did 52 times).
    let normalized = lemma_app::workspace::normalizations();
    completion::refresh_after_build(&f.state, None);
    common::pump_until(TIMEOUT, idle);
    assert_eq!(lemma_app::workspace::normalizations(), normalized);
    std::fs::write(
        dir.join("c/c150.tex"),
        "\\section{Changed}\\label{c:changed}\n",
    )
    .unwrap();
    f.wait("the chapter changed on disk", || has("c:changed"));
    common::pump_until(TIMEOUT, idle);
    assert!(!has("c:150"));
    assert!((0..5).all(|i| !has(&format!("s:{i}"))), "past the cap");
}

/// Distribution packages loaded by the local-package tests' root: none of them is in its
/// directory.
const DISTRIBUTION_PACKAGES: &[&str] = &[
    "amsmath",
    "amssymb",
    "amsthm",
    "mathtools",
    "hyperref",
    "geometry",
    "graphicx",
    "xcolor",
    "tikz",
    "booktabs",
    "enumitem",
    "caption",
    "subcaption",
    "float",
    "fancyhdr",
    "microtype",
    "babel",
    "fontenc",
    "inputenc",
    "lmodern",
    "csquotes",
    "cleveref",
    "siunitx",
    "listings",
    "xspace",
    "url",
    "setspace",
    "titlesec",
    "array",
    "multirow",
    "longtable",
    "tabularx",
    "makecell",
    "placeins",
    "appendix",
    "bm",
    "cancel",
    "todonotes",
    "mdframed",
    "thmtools",
];

/// Local packages and classes reach the index (`\usepackage{mymacros}` with `mymacros.sty`
/// next to the root, what it loads in turn, the root's `\documentclass` with its `.cls`), so
/// their macros are offered, without their internal `@` names; the 40 packages of the
/// distribution beside them are looked for once, still load their command tables and take
/// nothing from the index. Unloading the package takes its files out of the index again.
fn project_feed_reads_local_packages() {
    let dir = common::temp_dir("feed-packages");
    let mut main = String::from("\\documentclass{mythesis}\n");
    for package in DISTRIBUTION_PACKAGES {
        main += &format!("\\usepackage{{{package}}}\n");
    }
    main += "\\usepackage{mymacros}\n\\begin{document}\nText.\nPROBE\n\\printbibliography\n\
             \\end{document}\n";
    std::fs::write(dir.join("main.tex"), main).unwrap();
    std::fs::write(
        dir.join("mymacros.sty"),
        "\\ProvidesPackage{mymacros}\n\\RequirePackage{myextra}\n\
         \\newcommand{\\my@helper}{x}\n\\newcommand{\\mydef}{\\my@helper}\n",
    )
    .unwrap();
    std::fs::write(dir.join("myextra.sty"), "\\newcommand{\\myextra}{y}\n").unwrap();
    std::fs::write(
        dir.join("mythesis.cls"),
        "\\ProvidesClass{mythesis}\n\\LoadClass{article}\n\\newcommand{\\thesistitle}{t}\n",
    )
    .unwrap();
    let f = fixture_at(&dir, "main.tex", false);
    let indexed = || -> Vec<String> {
        let index = f.state.workspace.index.borrow();
        let mut names: Vec<String> = index
            .files
            .keys()
            .filter_map(|p| p.file_name()?.to_str().map(str::to_owned))
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        indexed(),
        ["main.tex", "myextra.sty", "mymacros.sty", "mythesis.cls"]
    );
    for (typed, macro_name) in [
        ("\\myd", "\\mydef"),
        ("\\myex", "\\myextra"),
        ("\\thesist", "\\thesistitle"),
    ] {
        let labels = f.labels(typed);
        assert!(
            labels.contains(&macro_name.to_owned()),
            "{typed}: {labels:?}"
        );
        assert!(
            !labels.iter().any(|l| l.contains('@')),
            "{typed}: {labels:?}"
        );
    }
    let packages = completion::loaded_packages(&f.state);
    for package in ["mathtools", "hyperref", "tikz", "siunitx", "cleveref"] {
        assert!(packages.contains(&package), "{package} in {packages:?}");
    }
    // Without the package, its files leave the index and its macros the proposals.
    let buffer = f.buffer();
    let text = f.text();
    let at = i32::try_from(text.find("\\usepackage{mymacros}\n").unwrap()).unwrap();
    let (mut start, mut end) = (buffer.iter_at_offset(at), buffer.iter_at_offset(at + 22));
    buffer.delete(&mut start, &mut end);
    f.wait("the package to leave the index", || {
        !completion::project_busy(&f.state) && indexed() == ["main.tex", "mythesis.cls"]
    });
    assert!(!f.labels("\\myd").contains(&"\\mydef".to_owned()));
}

/// Files of the index outside the workspace folder that other programs change reach it
/// without a build, as the files inside do: a central bibliography (`../central/refs.bib`) and
/// a chapter included through `../`, changed, deleted and written again, and a bibliography and
/// a chapter in folders elsewhere that symbolic links in the folder lead to (`refs/lib.bib`,
/// `refs` a link to `../library`; `zotero.bib`, a link to `../library/export.bib`), changed,
/// and the chapter deleted with its folder. The file monitor watches their directories (as they
/// are on disk) for the index only while the index has files there (at most 32 of them), not
/// the folder's own.
fn project_feed_outside_the_folder() {
    common::require_symlinks();
    let base = common::temp_dir("feed-outside");
    let dir = base.join("thesis");
    for sub in ["thesis", "central", "shared", "library", "drafts"] {
        std::fs::create_dir_all(base.join(sub)).unwrap();
    }
    #[cfg(unix)]
    for (link, to) in [
        ("refs", "../library"),
        ("linked", "../drafts"),
        ("zotero.bib", "../library/export.bib"),
    ] {
        std::os::unix::fs::symlink(to, dir.join(link)).unwrap();
    }
    std::fs::write(
        dir.join("main.tex"),
        "\\documentclass{article}\n\\addbibresource{../central/refs.bib}\n\
         \\addbibresource{refs/lib.bib}\n\\addbibresource{zotero.bib}\n\\begin{document}\n\
         \\input{../shared/intro}\n\\input{linked/notes}\nPROBE\n\\printbibliography\n\
         \\end{document}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("central/refs.bib"),
        "@book{Old, title = {Old}, year = {2000}}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("shared/intro.tex"),
        "\\section{Intro}\\label{sec:intro}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("library/lib.bib"),
        "@book{Linked, title = {Linked}, year = {2010}}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("library/export.bib"),
        "@book{Exported, title = {Exported}, year = {2020}}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("drafts/notes.tex"),
        "\\section{Notes}\\label{sec:notes}\n",
    )
    .unwrap();
    let f = fixture_at(&dir, "main.tex", false);
    let base = lemma_app::workspace::normalize(&base);
    let has = |label: &str| f.state.workspace.index.borrow().find_label(label).is_some();
    let cites = || -> Vec<String> {
        let index = f.state.workspace.index.borrow();
        let mut keys: Vec<String> = index.all_bib().iter().map(|e| e.key.clone()).collect();
        keys.sort();
        keys
    };
    assert!(has("sec:intro") && has("sec:notes"));
    assert_eq!(cites(), ["Exported", "Linked", "Old"]);
    let watched = || lemma_app::agent::watcher::watched_outside(&f.state);
    let outside = |dirs: &[&str]| -> Vec<PathBuf> { dirs.iter().map(|d| base.join(d)).collect() };
    assert_eq!(
        watched(),
        outside(&["central", "drafts", "library", "shared"])
    );
    std::fs::write(
        base.join("central/refs.bib"),
        "@book{Old, title = {Old}, year = {2000}}\n@book{New, title = {New}, year = {2026}}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("shared/intro.tex"),
        "\\section{Intro}\\label{sec:outside}\n",
    )
    .unwrap();
    // Exported again by a reference manager, edited elsewhere: through the links.
    std::fs::write(
        base.join("library/lib.bib"),
        "@book{Linked, title = {Linked}, year = {2010}}\n\
         @book{Relinked, title = {Relinked}, year = {2026}}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("library/export.bib"),
        "@book{Exported, title = {Exported}, year = {2020}}\n\
         @book{Reexported, title = {Reexported}, year = {2026}}\n",
    )
    .unwrap();
    std::fs::write(
        base.join("drafts/notes.tex"),
        "\\section{Notes}\\label{sec:renoted}\n",
    )
    .unwrap();
    f.wait("the files outside written elsewhere", || {
        has("sec:outside")
            && !has("sec:intro")
            && has("sec:renoted")
            && !has("sec:notes")
            && cites() == ["Exported", "Linked", "New", "Old", "Reexported", "Relinked"]
    });
    assert!(f.labels("\\cite{Ne").contains(&"New".to_owned()));
    assert!(f.labels("\\cite{Reli").contains(&"Relinked".to_owned()));
    assert!(f.labels("\\cite{Reex").contains(&"Reexported".to_owned()));
    // Deleted, then written again (the `\input` still names it).
    std::fs::remove_file(base.join("shared/intro.tex")).unwrap();
    f.wait("the chapter outside deleted", || !has("sec:outside"));
    std::fs::write(
        base.join("shared/intro.tex"),
        "\\section{Back}\\label{sec:back}\n",
    )
    .unwrap();
    f.wait("the chapter outside written again", || has("sec:back"));
    // Without the `\input`, its directory is no longer watched.
    let buffer = f.buffer();
    let text = f.text();
    let at = i32::try_from(text.find("\\input{../shared/intro}\n").unwrap()).unwrap();
    let (mut start, mut end) = (buffer.iter_at_offset(at), buffer.iter_at_offset(at + 24));
    buffer.delete(&mut start, &mut end);
    f.wait("the directory outside no longer watched", || {
        !has("sec:back") && watched() == outside(&["central", "drafts", "library"])
    });
    // Forty directories outside: the first 32 are watched.
    for i in 0..40 {
        std::fs::create_dir_all(base.join(format!("o{i:02}"))).unwrap();
    }
    let inputs: String = (0..40)
        .map(|i| format!("\\input{{../o{i:02}/c}}\n"))
        .collect();
    let mut at = buffer.iter_at_offset(at);
    buffer.insert(&mut at, &inputs);
    f.wait("32 directories outside watched", || {
        let watched = watched();
        watched.len() == 32
            && watched.first() == Some(&base.join("central"))
            && watched.last() == Some(&base.join("o28"))
    });
    // The folder a link leads to deleted with its files: their paths no longer resolve, yet
    // what they had leaves the index.
    std::fs::remove_dir_all(base.join("drafts")).unwrap();
    f.wait("the linked folder deleted", || !has("sec:renoted"));
    assert!(cites().contains(&"Relinked".to_owned()));
}

/// A chapter included through a symbolic link (`\input{shared/intro}`, `shared` a link to
/// `real`) that is open by its real path when the root is first read (a session restores both
/// tabs) is indexed from its tab, not read through the link. When its tab closes, it is read
/// from disk through the link: its labels stay in the index without a build.
fn project_feed_linked_chapter_closed() {
    common::require_symlinks();
    let dir = common::temp_dir("feed-linked");
    std::fs::create_dir_all(dir.join("real")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("real", dir.join("shared")).unwrap();
    std::fs::write(
        dir.join("main.tex"),
        "\\documentclass{article}\n\\begin{document}\n\\input{shared/intro}\n\
         See \\ref{sec:intro}.\nPROBE\n\\printbibliography\n\\end{document}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("real/intro.tex"),
        "\\section{Intro}\\label{sec:intro}\n",
    )
    .unwrap();
    let dir = lemma_app::workspace::normalize(&dir);
    // The chapter first, then the root.
    let f = fixture_at(&dir, "real/intro.tex", false);
    let _root = block_on(f.state.open_file(&dir.join("main.tex"))).expect("open the root");
    let idle =
        || lemma_app::agent::watcher::is_idle(&f.state) && !completion::project_busy(&f.state);
    let has = |label: &str| f.state.workspace.index.borrow().find_label(label).is_some();
    let indexed = || -> Vec<PathBuf> {
        let index = f.state.workspace.index.borrow();
        let mut keys: Vec<PathBuf> = index.files.keys().cloned().collect();
        keys.sort();
        keys
    };
    common::pump_until(TIMEOUT, || {
        idle() && indexed() == [dir.join("main.tex"), dir.join("real/intro.tex")]
    });
    assert!(has("sec:intro"));
    f.state.close_editor(&f.editor, false);
    common::pump_until(TIMEOUT, || {
        idle() && indexed() == [dir.join("main.tex"), dir.join("shared/intro.tex")]
    });
    assert_eq!(
        indexed(),
        [dir.join("main.tex"), dir.join("shared/intro.tex")],
        "the chapter read through the link once its tab closed"
    );
    assert!(has("sec:intro"));
    lemma_app::labels::check_now(&f.state);
    assert_eq!(lemma_app::labels::undefined(&f.state), []);
}

/// Opening only a chapter: the root next to it is found (it includes the chapter), with its
/// macros, labels, bibliography and `.aux`; the unrelated document beside it stays out.
fn project_feed_from_a_chapter() {
    let f = fixture_at(&project("chapter"), "chapters/yoneda.tex", false);
    let index = f.state.workspace.index.borrow();
    assert!(
        index.files.keys().any(|p| p.ends_with("main.tex")),
        "the root: {:?}",
        index.files.keys().collect::<Vec<_>>()
    );
    assert!(
        !index.files.keys().any(|p| p.ends_with("other.tex")),
        "an unrelated document"
    );
    assert_eq!(index.all_bib().len(), 4);
    assert_eq!(
        index.aux.labels.get("lem:yoneda").map(|(n, _)| n.as_str()),
        Some("2.1")
    );
    drop(index);
    assert!(completion::macro_defined(&f.state, "Hom"));
    assert!(!completion::macro_defined(&f.state, "Unrelated"));
    let buffer = f.buffer();
    buffer.place_cursor(&buffer.end_iter());
    buffer.insert_at_cursor("\\ref{sec:");
    let labels: Vec<String> = completion::items_at_cursor(&f.state, &f.editor)
        .into_iter()
        .map(|i| i.label)
        .collect();
    assert!(labels.contains(&"sec:intro".to_owned()), "{labels:?}");
    assert!(
        !labels.iter().any(|l| l.starts_with("other:")),
        "{labels:?}"
    );
    // File arguments are relative to the root's directory, not the chapter's.
    for (command, file) in [
        ("\\includegraphics{", "figures/plot.pdf"),
        ("\\input{", "chapters/yoneda"),
    ] {
        let buffer = f.buffer();
        buffer.place_cursor(&buffer.end_iter());
        // (The brace closes the argument typed before.)
        buffer.insert_at_cursor(&format!("}}\n{command}"));
        // (The scanner's contexts follow the edit.)
        common::pump_for(Duration::from_millis(5));
        let labels: Vec<String> = completion::items_at_cursor(&f.state, &f.editor)
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert!(labels.iter().any(|l| l == file), "{command}: {labels:?}");
    }
}

// ───────────── Triggers ─────────────

fn triggers() {
    let f = fixture("triggers", false);
    let t = |before: &str, after: &str| {
        f.probe(before, after);
        let c = before.chars().next_back().unwrap();
        completion::trigger_at_cursor(&f.state, &f.editor, c)
    };
    assert_eq!(t("$x + \\", "$"), Some(Trigger::Command));
    assert_eq!(t("$x + \\fr", "$"), Some(Trigger::Command));
    assert_eq!(t("text \\emp", ""), Some(Trigger::Command));
    assert_eq!(t("see \\ref{", "}"), Some(Trigger::Argument));
    assert_eq!(t("see \\ref{eq:", "}"), Some(Trigger::Argument));
    assert_eq!(t("\\cite{SGA1,", "}"), Some(Trigger::Argument));
    assert_eq!(t("\\cite[p.~3]{SGA1, ", "}"), Some(Trigger::Argument));
    assert_eq!(t("\\begin{", "}"), Some(Trigger::Argument));
    assert_eq!(t("\\usepackage{", "}"), Some(Trigger::Argument));
    assert_eq!(
        t("\\includegraphics[width=3cm]{", "}"),
        Some(Trigger::Argument)
    );
    assert_eq!(t("\\input{", "}"), Some(Trigger::Argument));
    // Commands the scanner does not classify, through the word lists' classifiers.
    assert_eq!(t("see \\autoref{", "}"), Some(Trigger::Argument));
    // Words: in text from `completion.min_word` (2) characters on; never in math.
    assert_eq!(t("a t", ""), None);
    assert_eq!(t("a th", ""), Some(Trigger::Word));
    assert_eq!(t("$ab", "$"), None);
    // Never: comments, label definitions, `\frac{`, a line break `\\`, punctuation.
    assert_eq!(t("% \\fr", ""), None);
    assert_eq!(t("\\label{", "}"), None);
    assert_eq!(t("$\\frac{", "}$"), None);
    assert_eq!(t("a\\\\", ""), None);
    assert_eq!(t("word.", ""), None);
    // `completion.auto = false`: no words, but commands and arguments still open the popup.
    let mut config = (*f.state.config.get()).clone();
    config.completion.auto = false;
    f.state.set_config(Rc::new(config));
    assert_eq!(t("a th", ""), None);
    assert_eq!(t("$\\fr", "$"), Some(Trigger::Command));
    assert_eq!(t("\\ref{", "}"), Some(Trigger::Argument));
}

// ───────────── Accepting ─────────────

fn accepting() {
    let f = fixture("accept", false);
    // A command snippet: one undo step, the cursor in the first stop.
    f.probe("$x = \\fr", "$");
    f.accept("\\frac");
    assert_eq!(f.probe_text(), "$x = \\frac{}{}$");
    assert!(completion::snippet_active(&f.state, &f.editor));
    f.type_text("a");
    assert_eq!(f.probe_text(), "$x = \\frac{a}{}$");
    f.buffer().undo();
    f.buffer().undo();
    assert_eq!(
        f.probe_text(),
        "$x = \\fr$",
        "undo gives back the typed text"
    );
    // A command right before its arguments keeps them.
    f.probe("$\\fr", "{a}{b}$");
    f.accept("\\frac");
    assert_eq!(f.probe_text(), "$\\frac{a}{b}$");
    // A plain command.
    f.probe("$\\alph", "$");
    f.accept("\\alpha");
    assert_eq!(f.probe_text(), "$\\alpha$");
    // An environment after `\begin{`: the whole environment when it is not closed further on.
    f.probe("\\begin{al", "");
    f.accept("align");
    let text = f.text();
    assert!(
        text.contains("\\begin{align}\n  \n\\end{align}\n\\printbibliography"),
        "{text}"
    );
    // The cursor waits in the body.
    let cursor = f.buffer().iter_at_mark(&f.buffer().get_insert());
    assert_eq!(cursor.line(), f.probe_line() - 1);
    assert_eq!(cursor.line_offset(), 2);
    // … also when the typing helpers paired the brace.
    f.reset();
    f.probe("\\begin{gat", "}");
    f.accept("gather");
    assert!(f.text().contains("\\begin{gather}\n  \n\\end{gather}\n"));
    // … and just the name (with its brace) when an `\end{align}` follows.
    f.reset();
    f.probe("\\begin{al", "}\n  x\n\\end{align}");
    f.accept("align");
    assert!(f.text().contains("\\begin{align}\n  x\n\\end{align}\n"));
    assert!(!f.text().contains("\\end{align}\n\\end{align}"));
    // … the whole environment inside one of the same name (the outer `\end` is the outer's),
    // and when the only `\end` further on is in a comment.
    f.reset();
    f.probe(
        "\\begin{itemize}\\item a \\begin{it",
        "\\item b\\end{itemize}",
    );
    f.accept("itemize");
    let text = f.text();
    assert_eq!(
        text.matches("\\begin{itemize}").count(),
        text.matches("\\end{itemize}").count(),
        "{text}"
    );
    f.reset();
    let buffer = f.buffer();
    let mut end = buffer.end_iter();
    buffer.insert(&mut end, "% old: \\end{center}\n");
    f.probe("\\begin{cen", "");
    f.accept("center");
    assert!(
        f.text().contains("\\begin{center}\n  \n\\end{center}\n"),
        "{}",
        f.text()
    );
    // `\end{`: the name and the closing brace.
    f.reset();
    f.probe("\\end{equa", "");
    f.accept("equation");
    assert_eq!(f.probe_text(), "\\end{equation}");
    // Labels and citations replace just the item.
    f.probe("see \\ref{sec:in", "}");
    f.accept("sec:intro");
    assert_eq!(f.probe_text(), "see \\ref{sec:intro}");
    f.probe("\\cite{SGA1, Vis", "}");
    f.accept("Vistoli");
    assert_eq!(f.probe_text(), "\\cite{SGA1, Vistoli}");
    // A manual snippet from the popup.
    f.reset();
    f.probe("  th", "");
    f.accept("thm");
    assert!(
        f.text()
            .contains("  \\begin{theorem}\n    \n  \\end{theorem}")
    );
    // A word.
    f.reset();
    f.probe("a quasi", "");
    f.accept("quasicoherent");
    assert_eq!(f.probe_text(), "a quasicoherent");
}

fn recency() {
    let f = fixture("recency", false);
    let score = |f: &Fixture| {
        f.items("$\\fr", "$")
            .iter()
            .find(|i| i.label == "\\frown")
            .map(|i| i.score)
            .expect("\\frown")
    };
    let before = score(&f);
    for _ in 0..2 {
        f.probe("$\\fr", "$");
        f.accept("\\frown");
    }
    assert!(score(&f) > before, "accepting raises the rank");
}

// ───────────── Tab precedence ─────────────

/// Tab in the key layer: 1. an exact manual trigger expands (even with the popup open); 2. in an
/// active snippet the key goes on to GtkSourceView (its next stop); 3. else the cursor steps
/// out past the next closing `}`, `)`, `]` or `$`; 4. else the key goes on (indentation).
fn tab_precedence() {
    for vim in [false, true] {
        let f = fixture(&format!("tab-{vim}"), vim);
        if vim {
            // Insert mode at the end of the probe line.
            f.probe("", "");
            f.press(gdk::Key::A, gdk::ModifierType::SHIFT_MASK);
            assert_eq!(f.editor.vim_status().unwrap().mode, VimMode::Insert);
        }
        let tab = |f: &Fixture| f.press(gdk::Key::Tab, gdk::ModifierType::empty());
        // 1. `thm` at the line start, popup open or not.
        f.probe("  thm", "");
        completion::show(&f.state, &f.editor);
        assert_eq!(tab(&f), glib::Propagation::Stop);
        assert!(
            f.text()
                .contains("  \\begin{theorem}\n    \n  \\end{theorem}")
        );
        assert!(!completion::popup_visible(&f.editor));
        // 2. Inside an active snippet the key goes on to GtkSourceView.
        f.reset();
        f.probe("$\\fr", "$");
        f.accept("\\frac");
        assert!(completion::snippet_active(&f.state, &f.editor));
        assert_eq!(tab(&f), glib::Propagation::Proceed);
        assert_eq!(
            f.press(gdk::Key::ISO_Left_Tab, gdk::ModifierType::SHIFT_MASK),
            glib::Propagation::Proceed
        );
        // 3. No snippet: out past the next closing delimiter on the line.
        f.probe("$\\frac{a", "}{b}$");
        assert!(!completion::snippet_active(&f.state, &f.editor));
        assert_eq!(tab(&f), glib::Propagation::Stop);
        assert_eq!(f.cursor_offset(), "$\\frac{a}".len() as i32);
        assert_eq!(tab(&f), glib::Propagation::Stop);
        assert_eq!(f.cursor_offset(), "$\\frac{a}{b}".len() as i32);
        assert_eq!(tab(&f), glib::Propagation::Stop);
        assert_eq!(f.cursor_offset(), "$\\frac{a}{b}$".len() as i32);
        // Only after some text: with nothing but white space before the cursor, Tab indents
        // (the key goes on), whatever closes later on the line.
        for before in ["", "  ", "\t"] {
            f.probe(before, "\\textbf{x} (y)");
            assert_eq!(tab(&f), glib::Propagation::Proceed, "{before:?}");
            assert_eq!(f.cursor_offset(), before.len() as i32, "{before:?}");
        }
        // A snippet's stop there still takes Tab first: `dm` leaves the cursor in its first
        // stop, an indented line of its own.
        f.probe("", "");
        f.type_text("dm");
        assert!(
            completion::snippet_active(&f.state, &f.editor),
            "{}",
            f.text()
        );
        assert!(f.text().contains("\\[\n  \n\\]"), "{}", f.text());
        assert_eq!(tab(&f), glib::Propagation::Proceed);
        assert!(completion::snippet_active(&f.state, &f.editor));
        f.reset();
        f.probe("$\\frac{a}{b}$", "");
        // 4. Nothing applies: the key goes on (the view indents).
        assert_eq!(tab(&f), glib::Propagation::Proceed);
        f.probe("word", "");
        assert_eq!(tab(&f), glib::Propagation::Proceed);
        // Shift+Tab outside a snippet goes on too (the view unindents).
        assert_eq!(
            f.press(gdk::Key::ISO_Left_Tab, gdk::ModifierType::SHIFT_MASK),
            glib::Propagation::Proceed
        );
        // Ctrl+Tab is not ours.
        assert_eq!(
            f.press(gdk::Key::Tab, gdk::ModifierType::CONTROL_MASK),
            glib::Propagation::Proceed
        );
        if vim {
            // In normal mode Tab is Vim's.
            f.press(gdk::Key::Escape, gdk::ModifierType::empty());
            f.probe("  thm", "");
            assert_eq!(tab(&f), glib::Propagation::Proceed);
            assert!(f.probe_text().ends_with("thm"));
        }
    }
}

/// While the input method composes (preedit text shows), Tab does not step out of a group: the
/// key goes on to the input method, and the cursor stays in the text being composed. No input
/// method runs here, so the test emits the view's `preedit-changed` as one would.
fn tab_while_composing() {
    let f = fixture("tab-preedit", false);
    let view = f.editor.view().clone();
    let preedit = |text: &str| view.emit_by_name::<()>("preedit-changed", &[&text]);
    let tab = |f: &Fixture| f.press(gdk::Key::Tab, gdk::ModifierType::empty());
    f.probe("$\\frac{a", "}{b}$");
    preedit("か");
    let before = f.cursor_offset();
    assert_eq!(tab(&f), glib::Propagation::Proceed);
    assert_eq!(f.cursor_offset(), before);
    assert_eq!(f.probe_text(), "$\\frac{a}{b}$");
    // Composed: Tab steps out again.
    preedit("");
    assert_eq!(tab(&f), glib::Propagation::Stop);
    assert_eq!(f.cursor_offset(), "$\\frac{a}".len() as i32);
}

/// `detach` removes the provider, the key handler and the document observers.
fn detach() {
    let f = fixture("detach", false);
    let layer = f.editor.view().key_layer().expect("a key layer");
    let handlers = layer.len();
    completion::detach(&f.state, &f.editor);
    assert_eq!(layer.len(), handlers - 1);
    // Typing no longer expands anything.
    f.probe("$x", "$");
    f.type_text(" ff");
    assert_eq!(f.probe_text(), "$x ff$");
    assert!(completion::items_at_cursor(&f.state, &f.editor).is_empty());
    // Detaching twice is harmless.
    completion::detach(&f.state, &f.editor);
}

/// `--demo completion` resolves with the popup on screen. It runs on a private Broadway display
/// (see `broadway_input`) without a browser, so frames are drawn (the real-input tests' browser
/// never acknowledges frames) and no other test process shares the screen.
fn demo() {
    broadway_input::run_child(DEMO_CHILD, 3);
}

fn demo_child() {
    let f = fixture("demo", true);
    // The demo places `\fr` at the first math position of the open document.
    block_on(lemma_app::testmode::completion::run_demo(f.state.clone())).expect("the demo");
    assert!(completion::popup_visible(&f.editor));
    let shown = completion::shown_items(&f.state, &f.editor);
    assert_eq!(shown.first().map(|i| i.label.as_str()), Some("\\frac"));
}

// ───────────── Real input ─────────────

fn popup_on_real_key_events() {
    broadway_input::run_child(REAL_CHILD, 2);
}

/// Real key events, synchronized with a probe in the key layer.
struct Real {
    browser: Browser,
    seen: Rc<Cell<u64>>,
}

impl Real {
    fn new(f: &Fixture) -> Self {
        let seen: Rc<Cell<u64>> = Rc::default();
        let count = seen.clone();
        keys::register(f.editor.view(), i32::MAX, move |_, _| {
            count.set(count.get() + 1);
            glib::Propagation::Proceed
        })
        .expect("a key layer");
        Self {
            browser: Browser::connect(),
            seen,
        }
    }

    fn key(&mut self, f: &Fixture, key: gdk::Key, mods: i32) {
        let before = self.seen.get();
        self.browser.key(key, mods);
        f.wait("the key", || self.seen.get() > before);
        common::pump_for(Duration::from_millis(5));
    }

    fn text(&mut self, f: &Fixture, text: &str) {
        for c in text.chars() {
            let (key, mods) = match c {
                '\t' => (gdk::Key::Tab, 0),
                '\n' => (gdk::Key::Return, 0),
                c if c.is_uppercase() => (broadway_input::keyval(c), SHIFT),
                c => (broadway_input::keyval(c), 0),
            };
            self.key(f, key, mods);
        }
    }

    /// Starts typing on the probe line, empty (in Vim: from normal mode with `A`).
    fn start(&mut self, f: &Fixture, before: &str, after: &str) {
        self.key(f, gdk::Key::Escape, 0);
        if f.editor.vim().is_some() {
            f.wait("normal mode", || {
                f.editor.vim_status().unwrap().mode == VimMode::Normal
            });
            f.probe("", "");
            self.key(f, gdk::Key::A, SHIFT);
            f.wait("insert mode", || {
                f.editor.vim_status().unwrap().mode == VimMode::Insert
            });
        }
        f.probe(before, after);
        f.wait("no popup", || !completion::popup_visible(&f.editor));
    }

    fn wait_popup(&self, f: &Fixture, first: &str) {
        f.wait(&format!("the popup with {first:?} first"), || {
            completion::popup_visible(&f.editor)
                && completion::shown_items(&f.state, &f.editor)
                    .first()
                    .is_some_and(|i| i.label == first)
        });
    }
}

fn real_child() {
    let f = fixture("real", false);
    let mut real = Real::new(&f);
    for vim in [false, true] {
        f.state.set_vim_enabled(vim);
        common::pump_for(Duration::from_millis(30));
        real_popup(&f, &mut real, vim);
        real_tab(&f, &mut real);
    }
}

/// The popup opens on its triggers and Enter accepts the first command; Escape closes it.
fn real_popup(f: &Fixture, real: &mut Real, vim: bool) {
    // `\` in math opens it; typing refilters; Enter accepts `\frac`; Tab walks its stops.
    real.start(f, "$x = ", "$");
    real.text(f, "\\fr");
    real.wait_popup(f, "\\frac");
    // A key the open popup refilters on computes the proposals once: GtkSourceView's refilter
    // and the popup's policy after the key share them.
    let before = completion::proposal_computations(&f.state, &f.editor);
    real.text(f, "a");
    f.wait("the refilter", || {
        completion::proposal_computations(&f.state, &f.editor) > before
    });
    common::pump_for(Duration::from_millis(30));
    real.wait_popup(f, "\\frac");
    assert_eq!(
        completion::proposal_computations(&f.state, &f.editor) - before,
        1,
        "proposals computed for one key"
    );
    real.text(f, "\n");
    f.wait("\\frac", || f.probe_text() == "$x = \\frac{}{}$");
    assert!(!completion::popup_visible(&f.editor));
    real.text(f, "a\tb\tc");
    assert_eq!(f.probe_text(), "$x = \\frac{a}{b}c$");
    // Shift+Tab goes back to the previous stop.
    real.start(f, "$", "$");
    real.text(f, "\\fr");
    real.wait_popup(f, "\\frac");
    real.text(f, "\na\tb");
    real.key(f, gdk::Key::ISO_Left_Tab, SHIFT);
    real.text(f, "x");
    assert_eq!(f.probe_text(), "$\\frac{x}{b}$");
    // References open after `{`, citations again after `,`.
    real.start(f, "see ", "");
    real.text(f, "\\ref{sec:i");
    real.wait_popup(f, "sec:intro");
    real.start(f, "", "");
    real.text(f, "\\cite{SGA1,");
    f.wait("the citation popup", || {
        completion::popup_visible(&f.editor)
            && completion::shown_items(&f.state, &f.editor)
                .iter()
                .any(|i| i.label == "Vistoli")
    });
    // Escape closes it (and in Vim leaves insert mode).
    real.key(f, gdk::Key::Escape, 0);
    f.wait("the popup to close", || {
        !completion::popup_visible(&f.editor)
    });
    if vim {
        assert_eq!(f.editor.vim_status().unwrap().mode, VimMode::Normal);
    }
    // Without spell checking a word popup selects nothing: Enter makes a new line.
    real.start(f, "The Lor", "");
    real.text(f, "e");
    f.wait("the word popup", || {
        completion::popup_visible(&f.editor)
            && completion::shown_items(&f.state, &f.editor)
                .iter()
                .any(|i| i.label == "Lorem")
    });
    let line = f.probe_line();
    real.text(f, "\n");
    f.wait("a new line", || f.probe_line() == line + 1);
    assert!(f.text().contains("The Lore\n\n\\printbibliography"));
    // Undo the new line so the probe stays one line.
    real.key(f, gdk::Key::Escape, 0);
    if vim {
        real.text(f, "u");
    } else {
        real.key(f, broadway_input::keyval('z'), CONTROL);
    }
    f.wait("the undo", || f.probe_line() == line);
}

/// Tab precedence on real keys: an exact trigger expands with the popup open, a snippet's stops
/// are walked by GtkSourceView, the cursor steps out of `{…}`, else the view indents.
fn real_tab(f: &Fixture, real: &mut Real) {
    // 1. `thm` at the line start (the popup shows just the snippet).
    real.start(f, "", "");
    real.text(f, "  th");
    real.text(f, "m");
    f.wait("the snippet popup", || completion::popup_visible(&f.editor));
    real.text(f, "\t[Main]");
    assert!(
        f.text()
            .contains("  \\begin{theorem}[Main]\n    \n  \\end{theorem}"),
        "{}",
        f.text()
    );
    // 2. covered in `real_popup` (Tab between `\frac`'s stops).
    // 3. Out of a group without a snippet.
    real.start(f, "$\\frac{a", "}{b}$");
    real.text(f, "\tx");
    assert_eq!(f.probe_text(), "$\\frac{a}x{b}$");
    // 4. Nothing applies: the view indents.
    real.start(f, "word", "");
    real.text(f, "\t");
    f.wait("the indentation", || f.probe_text() != "word");
    assert!(f.probe_text().starts_with("word") && f.probe_text().trim_end() == "word");
    // Only white space before the cursor: the view indents, even before a group.
    real.start(f, "", "\\emph{x}");
    real.text(f, "\t");
    f.wait("the indentation", || f.probe_text() != "\\emph{x}");
    assert_eq!(f.probe_text().trim_start(), "\\emph{x}");
    assert_eq!(f.cursor_offset(), f.probe_text().find('\\').unwrap() as i32);
    real.key(f, gdk::Key::Escape, 0);
}

// ───────────── Performance ─────────────

/// Main-thread time per keystroke with completion and autosnippets on, up to the next frame:
/// the key layer, the insertion (document, scanner, observers), the popup policy, recomputing
/// the proposals as a refilter does, and the view's snapshot. Budget (ARCHITECTURE §7):
/// keystroke to frame ≤ 8 ms p99, checked in release builds.
fn perf_keystroke() {
    let f = fixture("perf", false);
    // A larger document: the fixture's body repeated (about 5k lines).
    let text = f.text();
    let start = text.find("\\section{Introduction}").unwrap();
    let end = text.find("PROBE").unwrap();
    let body = &text[start..end];
    let mut big = text[..end].to_owned();
    while big.lines().count() < 5000 {
        big.push_str(body);
    }
    big.push_str(&text[end..]);
    f.buffer().set_text(&big);
    f.settle();
    // GtkTextView lays out a newly set text in the background, in short idle steps; the first
    // jump to the end of it (the probe line) waits for that. It happens once after a document is
    // loaded, not on a keystroke, so it is done before the measurement.
    f.probe("", "");
    f.editor
        .view()
        .scroll_mark_onscreen(&f.buffer().get_insert());
    common::pump_for(Duration::from_millis(300));
    let script = "We have $x_n \\to \\alpha$ by \\cite{Vistoli} and \\ref{eq:cocycle}, so every \
                  map $f\\colon X \\to Y$ with $a ff b$ is flat. Hence $H^i(X, \\cF) = 0$ for \
                  $i > 0$, as in \\eqref{eq:amitsur}. Lorem ipsum dolor sit amet.";
    let view = f.editor.view().clone();
    // The window's own frames: Broadway renders a whole frame in software (about 50 ms) about
    // once a second, whatever changed. They are reported, not counted: the keystroke's frame is
    // the snapshot of the view below.
    let frame_start: Rc<Cell<Option<Instant>>> = Rc::default();
    let frames: Rc<std::cell::RefCell<Vec<Duration>>> = Rc::default();
    if let Some(clock) = view.frame_clock() {
        let start = frame_start.clone();
        clock.connect_before_paint(move |_| start.set(Some(Instant::now())));
        let (start, frames) = (frame_start.clone(), frames.clone());
        clock.connect_after_paint(move |_| {
            if let Some(t) = start.take() {
                frames.borrow_mut().push(t.elapsed());
            }
        });
    }
    let mut times = Vec::new();
    let mut window_frames = Vec::new();
    // (time, round * 1000 + index, key, [key handling, other main-loop work, proposals, frame])
    let mut slowest: Vec<(Duration, usize, char, [Duration; 4])> = Vec::new();
    let context = glib::MainContext::default();
    for round in 0..3 {
        f.probe(&format!("Round {round}: "), "");
        for (i, c) in script.chars().enumerate() {
            frames.borrow_mut().clear();
            let started = Instant::now();
            f.press(broadway_input::keyval(c), gdk::ModifierType::empty());
            let pressed = Instant::now();
            while context.pending() {
                context.iteration(false);
            }
            let pending = Instant::now();
            let _ = completion::items_at_cursor(&f.state, &f.editor);
            let proposed = Instant::now();
            let snapshot = gtk::Snapshot::new();
            gtk::WidgetPaintable::new(Some(&view)).snapshot(
                &snapshot,
                f64::from(view.width()),
                f64::from(view.height()),
            );
            drop(snapshot.to_node());
            let painted: Duration = frames.borrow().iter().sum();
            window_frames.extend(frames.borrow().iter().copied());
            // `press` pumps for 2 ms after the key: not part of the keystroke's work.
            let took = started
                .elapsed()
                .saturating_sub(Duration::from_millis(2))
                .saturating_sub(painted);
            times.push(took);
            let phases = [
                pressed - started,
                (pending - pressed).saturating_sub(painted),
                proposed - pending,
                proposed.elapsed(),
            ];
            slowest.push((took, round * 1000 + i, c, phases));
        }
    }
    times.sort();
    let p = |q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
    let (p50, p99, max) = (p(0.5), p(0.99), times[times.len() - 1]);
    println!(
        "    keystroke with completion on a {}-line document ({} keys): p50 {p50:?}, p99 \
         {p99:?}, max {max:?}",
        big.lines().count(),
        times.len()
    );
    slowest.sort_by_key(|s| std::cmp::Reverse(s.0));
    println!(
        "    slowest keys (time, round * 1000 + index, key, [key, main loop, proposals, \
         frame]): {:?}",
        &slowest[..3]
    );
    println!("    window frames rendered meanwhile (not counted): {window_frames:?}");
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(p99 <= Duration::from_millis(8), "p99 {p99:?} over 8 ms");
    }
}

/// `\end{` typed by hand near the end of `tests/fixtures/large.tex` (60k lines): the proposals
/// after each key, which look for the environment open at the cursor. `\end{equation` closes an
/// equation opened two lines up; `\end{document`, typed at the top level of the body, finds
/// every environment closed in the whole 256 KiB it looks back at (`\begin{document}` is 60k
/// lines up).
fn perf_end_large() {
    let dir = project("perf-end");
    std::fs::copy(common::fixtures().join("large.tex"), dir.join("large.tex")).unwrap();
    let f = fixture_at(&dir, "large.tex", false);
    let doc = f.editor.document().clone();
    common::pump_until(TIMEOUT, || doc.has_line_states());
    let buffer = f.buffer().clone();
    let at = f.text().rfind("\\end{document}").unwrap();
    buffer.place_cursor(&f.editor.iter_near(at).unwrap());
    buffer.insert_at_cursor("\n\\begin{equation}\n  a = b\n\n");
    // `name` typed after `\end{` ten times on the cursor's line (an empty one): the time of the
    // proposals after each key from the brace on.
    let typed = |name: &str, first: Option<&str>| -> Vec<Duration> {
        let mut times = Vec::new();
        for _ in 0..10 {
            let line = buffer.iter_at_mark(&buffer.get_insert()).line();
            for c in format!("\\end{{{name}").chars() {
                buffer.insert_at_cursor(&c.to_string());
                let started = Instant::now();
                let items = completion::items_at_cursor(&f.state, &f.editor);
                let took = started.elapsed();
                if c != '\\' && argument_typed(&buffer) {
                    times.push(took);
                    if let Some(first) = first {
                        assert_eq!(items.first().map(|i| i.label.as_str()), Some(first));
                    }
                }
            }
            let mut start = buffer.iter_at_line(line).unwrap();
            let mut end = start;
            end.forward_to_line_end();
            buffer.delete(&mut start, &mut end);
        }
        times.sort();
        times
    };
    // In the equation (the empty line before `\end{document}`).
    let mut cursor = buffer.iter_at_mark(&buffer.get_insert());
    cursor.backward_char();
    buffer.place_cursor(&cursor);
    let near = typed("equation", Some("equation"));
    // At the top level (the empty line before `\begin{equation}`).
    buffer.place_cursor(&f.editor.iter_near(at).unwrap());
    let top = typed("document", None);
    let lines = buffer.line_count();
    let p = |times: &[Duration], q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
    for (what, times) in [("an open equation", &near), ("the top level", &top)] {
        println!(
            "    proposals after `\\end{{` in {what} on {lines} lines ({} keys): p50 {:?}, p90 \
             {:?}, max {:?}",
            times.len(),
            p(times, 0.5),
            p(times, 0.9),
            times[times.len() - 1]
        );
    }
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        let (near, top) = (p(&near, 0.9), p(&top, 0.9));
        assert!(near <= Duration::from_millis(3), "p90 {near:?} over 3 ms");
        // ARCHITECTURE §3's 2 ms per key (measured 0.75 ms on an idle machine).
        assert!(
            top <= Duration::from_millis(2),
            "p90 {top:?} over 2 ms at the top level"
        );
    }
}

/// The names of the project's files as each document writes them (`name_files_for`), on a
/// generated book (300 chapters, 3000 images) with a part read through `\subimport`, whose names
/// differ from the root's: what a completion costs right after its chapter was indexed again for
/// a new `\label` (the first completion after it, and the next), and after a switch between the
/// root and the part; and how many paths the main thread resolved on the file system for them.
fn perf_file_names() {
    let dir = common::temp_dir("perf-file-names");
    common::big_project::write(&dir, 300, 66, 100, 1);
    std::fs::create_dir_all(dir.join("img")).unwrap();
    for i in 0..3000 {
        std::fs::write(dir.join(format!("img/f{i:04}.png")), b"").unwrap();
    }
    std::fs::create_dir_all(dir.join("parts")).unwrap();
    std::fs::write(dir.join("parts/p.tex"), "Part.\n").unwrap();
    let main = std::fs::read_to_string(dir.join("main.tex"))
        .unwrap()
        .replace(
            "\\begin{document}",
            "\\usepackage{import}\n\\begin{document}",
        )
        .replace("\\end{document}", "\\subimport{parts/}{p}\n\\end{document}");
    std::fs::write(dir.join("main.tex"), main).unwrap();
    let f = fixture_at(&dir, "main.tex", false);
    let chapter = block_on(f.state.open_file(&dir.join("c/c0150.tex"))).unwrap();
    let part = block_on(f.state.open_file(&dir.join("parts/p.tex"))).unwrap();
    let idle =
        || !completion::project_busy(&f.state) && lemma_app::agent::watcher::is_idle(&f.state);
    completion::refresh_project(&f.state);
    common::pump_until(Duration::from_secs(120), idle);
    // The cursor in a file argument at the end of each document.
    for editor in [&f.editor, &chapter, &part] {
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.end_iter(), "\n\\includegraphics{");
        buffer.place_cursor(&buffer.end_iter());
    }
    common::pump_until(Duration::from_secs(120), idle);
    let labels = |editor: &Editor| -> Vec<String> {
        completion::items_at_cursor(&f.state, editor)
            .into_iter()
            .map(|i| i.label)
            .collect()
    };
    assert!(labels(&f.editor).contains(&"img/f0000.png".to_owned()));
    assert!(labels(&part).contains(&"../img/f0000.png".to_owned()));
    let timed = |editor: &Editor| {
        let started = Instant::now();
        let _ = completion::items_at_cursor(&f.state, editor);
        started.elapsed()
    };
    let ms = |times: &mut Vec<Duration>| {
        times.sort();
        times[times.len() / 2].as_secs_f64() * 1e3
    };
    let (mut first, mut next, mut normalized) = (Vec::new(), Vec::new(), 0);
    for i in 0..15 {
        let buffer = chapter.buffer();
        buffer.insert(&mut buffer.start_iter(), &format!("\\label{{tmp:{i}}}\n"));
        common::pump_for(Duration::from_millis(50));
        common::pump_until(TIMEOUT, || !completion::index_busy(&f.state));
        common::pump_until(TIMEOUT, idle);
        let before = lemma_app::workspace::normalizations();
        first.push(timed(&chapter));
        normalized += lemma_app::workspace::normalizations() - before;
        next.push(timed(&chapter));
    }
    let (mut switched, mut same) = (Vec::new(), Vec::new());
    let before = lemma_app::workspace::normalizations();
    for _ in 0..15 {
        switched.push(timed(&f.editor));
        switched.push(timed(&part));
        same.push(timed(&part));
    }
    let switch_normalized = lemma_app::workspace::normalizations() - before;
    println!(
        "    completion in a chapter after a re-index: first {:.2} ms, next {:.2} ms (medians), \
         {normalized} paths resolved in 15; after a switch between the root and a part {:.2} ms, \
         in the same {:.2} ms, {switch_normalized} paths resolved in 30 switches (load {})",
        ms(&mut first),
        ms(&mut next),
        ms(&mut switched),
        ms(&mut same),
        common::big_project::load()
    );
}

/// True when the cursor is in the argument of `\end{`.
fn argument_typed(buffer: &sourceview5::Buffer) -> bool {
    let cursor = buffer.iter_at_mark(&buffer.get_insert());
    let mut start = cursor;
    start.set_line_offset(0);
    buffer.slice(&start, &cursor, true).contains("\\end{")
}

/// `\end{` closes whatever is open, also an environment that starts math, offered first; a name
/// typed in full is not preselected (Enter makes a new line).
fn end_offers_the_open_environment() {
    let f = fixture("end-open", false);
    for (body, first) in [
        ("\\begin{align}\n  a &= b\n\\end{al", "align"),
        ("\\begin{align*}\n  a &= b\n\\end{", "align*"),
        ("\\begin{equation}\n  a = b\n\\end{eq", "equation"),
        ("\\begin{gather*}\n  a = b\n\\end{ga", "gather*"),
        (
            "\\begin{itemize}\n\\item a\n\\begin{enumerate}\n\\item b\n\\end{",
            "enumerate",
        ),
        (
            "\\begin{itemize}\n\\item a % \\end{itemize}\n\\end{it",
            "itemize",
        ),
    ] {
        f.reset();
        f.probe("", "");
        f.buffer().insert_at_cursor(body);
        common::pump_for(Duration::from_millis(5));
        let labels: Vec<String> = completion::items_at_cursor(&f.state, &f.editor)
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(
            labels.first().map(String::as_str),
            Some(first),
            "{body:?}: {labels:?}"
        );
    }
    // Typed in full: proposed, not preselected.
    f.reset();
    f.probe("", "");
    f.buffer()
        .insert_at_cursor("\\begin{equation}\n  a = b\n\\end{equation");
    common::pump_for(Duration::from_millis(5));
    assert!(completion::show(&f.state, &f.editor));
    assert!(!completion::popup_selects_first(&f.state, &f.editor));
    completion::hide(&f.state, &f.editor);
}

/// With spell checking on, a word popup selects its first row while the word is unfinished
/// (Enter takes `Lorem` after `Lor`), but not after a word the dictionary has (`the`, with
/// `theorem` proposed, or `Lore`): Enter then breaks the line.
fn word_popups_select_unfinished_words() {
    // Whole English words are told by the spell checker.
    if !common::english_dictionary() {
        println!("SKIP: no en_US spelling dictionary installed");
        return;
    }
    let f = fixture_with(&project("word-select"), "main.tex", |config| {
        config.spell.enabled = true;
    });
    f.wait("spell checking", || spell::is_checking(&f.editor));
    // The case that selects follows one that does not, so that its popup, not the last one, set
    // the selection.
    for (before, typed, selects) in [
        ("We study th", "e", false),
        ("The Lo", "r", true),
        ("The Lor", "e", false),
    ] {
        f.probe(before, "");
        f.type_text(typed);
        common::pump_for(Duration::from_millis(5));
        assert_eq!(
            completion::popup_selects_first(&f.state, &f.editor),
            selects,
            "{before}{typed}"
        );
        completion::hide(&f.state, &f.editor);
    }
}

/// Re-indexing runs one job per document at a time: edits made while it runs are indexed once
/// more when it ends, so an older text is never merged after a newer one.
fn reindex_single_flight() {
    let f = fixture("single-flight", false);
    let jobs = |f: &Fixture| -> u32 {
        let state = completion::project_feed_state(&f.state);
        state
            .split_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no job count in {state:?}"))
    };
    assert_eq!(jobs(&f), 0, "settled");
    for k in 0..5 {
        f.probe(&format!("\\label{{flight:{k}}}"), "");
        completion::refresh_project(&f.state);
        assert!(
            jobs(&f) <= 1,
            "{}",
            completion::project_feed_state(&f.state)
        );
    }
    f.wait("the feed to settle", || !completion::project_busy(&f.state));
    let index = f.state.workspace.index.borrow();
    assert!(index.find_label("flight:4").is_some());
    for k in 0..4 {
        assert!(
            index.find_label(&format!("flight:{k}")).is_none(),
            "flight:{k}"
        );
    }
}

/// A file that is not LaTeX (Markdown) gets no completion and no autosnippets, and stays out of
/// the project index.
fn no_completion_outside_latex() {
    let f = fixture("not-latex", false);
    let dir = f.state.workspace.root().path().to_path_buf();
    std::fs::write(dir.join("NOTES.md"), "# Notes\n").unwrap();
    let notes = block_on(f.state.open_file(&dir.join("NOTES.md"))).expect("open");
    common::pump_until(TIMEOUT, || notes.view().is_focus());
    let buffer = notes.buffer();
    buffer.place_cursor(&buffer.end_iter());
    buffer.insert_at_cursor("see \\fr");
    assert!(completion::items_at_cursor(&f.state, &notes).is_empty());
    completion::refresh_project(&f.state);
    f.wait("the feed to settle", || !completion::project_busy(&f.state));
    assert!(
        !f.state
            .workspace
            .index
            .borrow()
            .files
            .keys()
            .any(|p| p.ends_with("NOTES.md"))
    );
    assert!(!completion::snippet_active(&f.state, &notes));
}

mod typing_tests {
    //! Typing helpers (WP2.9b acceptance; ARCHITECTURE §5 "Pairing").
    //!
    //! - **In process**, in plain editing and in Vim insert mode: every rule through the key layer
    //!   (`keys::dispatch`, then Vim, then the text view's insertion, as in `gtk_autosnippets`), the
    //!   cases that must not fire (after `\`, in comments and verbatim, on paste, undo and redo,
    //!   agent edits, in Vim normal mode, after `detach`), each `[typing]` switch with a live config
    //!   reload, the `...` → `\dots` replacement and its undo, and Enter while the completion popup
    //!   is open. `perf_typing_keys` (with `--ignored`) measures the main-thread cost of the helper
    //!   keys on a 5k-line document.
    //! - **Real input** (`typing_helpers_on_real_key_events`, see `broadway_input`): pairs, `$`,
    //!   Backspace, `\end`, `\item` and leaving a list, replacements (in a snippet's stop too), a
    //!   paste, and Enter with the completion popup open, on real key events in plain editing and
    //!   in Vim insert mode.
    //!
    //! In the tables `‸` marks the cursor, and the typed keys use `\n` for Enter and `⌫` for
    //! Backspace.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_typing`.

    use super::{broadway_input, common};

    use adw::prelude::*;
    use broadway_input::{Browser, CONTROL, SHIFT};
    use gtk::gdk;
    use lemma_agent::EditorRequest;
    use lemma_app::editor::keys::{self, KeyEvent};
    use lemma_app::editor::{Editor, VimMode, completion, typing};
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::Config;
    use lemma_core::ProjectRoot;
    use std::cell::Cell;
    use std::future::Future;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    pub const REAL_CHILD: &str = "real_input_typing_helpers";

    pub const TESTS: &[common::Test] = &[
        (
            "typing_helpers_on_real_key_events",
            typing_helpers_on_real_key_events,
        ),
        ("rules_through_the_key_layer_plain", rules_plain),
        ("rules_through_the_key_layer_vim_insert", rules_vim),
        (
            "never_on_paste_undo_agent_edits_or_normal_mode",
            never_on_other_edits,
        ),
        ("each_typing_switch_turns_its_helper_off", switches),
        (
            "replacements_dots_and_one_undo_gives_them_back",
            replacements,
        ),
        (
            "enter_while_the_completion_popup_is_open",
            enter_with_the_popup,
        ),
        ("shift_enter_is_a_plain_line_break", shift_enter),
        ("helpers_inside_an_active_snippet", inside_a_snippet),
        ("detach_removes_the_handler", detach),
    ];
    pub const REGRESS_TESTS: &[common::Test] = regress2_e1::TESTS;
    pub const IGNORED: &[common::Test] = &[
        ("perf_typing_keys", perf_typing_keys),
        ("perf_typing_large_tex", perf_typing_large_tex),
    ];

    const TIMEOUT: Duration = Duration::from_secs(10);
    /// The cursor in the tables.
    const CURSOR: char = '‸';
    /// Backspace in the typed keys.
    const BS: char = '⌫';

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    // ───────────── Fixture ─────────────

    struct Fixture {
        state: Rc<WindowState>,
        editor: Rc<Editor>,
        dir: PathBuf,
    }

    fn config(vim: bool) -> Config {
        let mut config = Config::default();
        config.build.on_save = false;
        config.build.on_agent_turn_end = false;
        config.editor.vim = vim;
        // No word popups unless a test asks for them: Enter would belong to the popup.
        config.completion.auto = false;
        config.spell.word_lists = Vec::new();
        config.spell.enabled = false;
        config.agent.node = "/nonexistent/lemma-test/node".into();
        config.agent.claude = "/nonexistent/lemma-test/claude".into();
        config
    }

    fn fixture(name: &str, vim: bool) -> Fixture {
        fixture_with(name, config(vim))
    }

    fn fixture_with(name: &str, mut config: Config) -> Fixture {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_cursor_blink(false);
            settings.set_gtk_enable_animations(false);
        }
        let dir = common::temp_dir(name);
        std::fs::write(dir.join("main.tex"), "\n").unwrap();
        config.agent.adapter_dir = dir.join(".no-adapter");
        let app = common::application();
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let state = WindowState::new(&app, Rc::new(config), None, ws, true);
        lemma_app::app::set_accels(&app, &state.config.keys);
        state.window.set_default_size(900, 700);
        state.pdf_pane.set_visible(false);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        let editor = block_on(state.open_file(&dir.join("main.tex"))).expect("open");
        common::pump_until(TIMEOUT, || editor.view().has_focus());
        completion::refresh_project(&state);
        common::pump_until(TIMEOUT, || !completion::project_busy(&state));
        Fixture { state, editor, dir }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // An open popup must not outlive its window (under Broadway it can keep the focus).
            completion::hide(&self.state, &self.editor);
            self.state.window.destroy();
            common::pump_for(Duration::from_millis(20));
        }
    }

    impl Fixture {
        fn buffer(&self) -> &sourceview5::Buffer {
            self.editor.buffer()
        }

        fn mode(&self) -> Option<VimMode> {
            self.editor.vim_status().map(|s| s.mode)
        }

        /// The text with [`CURSOR`] at the cursor.
        fn shown(&self) -> String {
            let buffer = self.buffer();
            let cursor = buffer.iter_at_mark(&buffer.get_insert());
            let before = buffer.text(&buffer.start_iter(), &cursor, true);
            let after = buffer.text(&cursor, &buffer.end_iter(), true);
            format!("{before}{CURSOR}{after}")
        }

        /// Puts `marked` (with [`CURSOR`]) in the buffer, the cursor at the mark.
        fn set(&self, marked: &str) {
            let offset = marked.chars().position(|c| c == CURSOR).expect("a cursor");
            let text: String = marked.chars().filter(|&c| c != CURSOR).collect();
            let buffer = self.buffer();
            buffer.set_text(&text);
            let iter = buffer.iter_at_offset(i32::try_from(offset).unwrap());
            buffer.place_cursor(&iter);
            common::pump_for(Duration::from_millis(5));
        }

        fn wait(&self, what: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + TIMEOUT;
            while !done() {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}; text {:?}",
                    self.shown()
                );
                common::pump_for(Duration::from_millis(5));
            }
        }

        /// Opens the completion popup at the cursor. Under Broadway an earlier popup can keep the
        /// keyboard focus, and GtkSourceView then ignores the request: the window
        /// is presented and the view focused first.
        fn show_popup(&self) {
            self.state.window.present();
            self.editor.view().grab_focus();
            self.wait("the focus", || self.editor.view().has_focus());
            assert!(completion::show(&self.state, &self.editor), "proposals");
            self.wait("the popup", || completion::popup_visible(&self.editor));
        }

        fn event(&self, keyval: gdk::Key, state: gdk::ModifierType) -> KeyEvent {
            keys::event_for(&self.editor, keyval, state)
        }

        fn config(&self, edit: impl FnOnce(&mut Config)) {
            let mut config = (*self.state.config.get()).clone();
            edit(&mut config);
            self.state.set_config(Rc::new(config));
        }
    }

    // ───────────── Typing ─────────────

    /// Something that types: real key events or the in-process emulation.
    trait Typist {
        /// Presses `key` with GDK modifiers `state`.
        fn key(&mut self, f: &Fixture, key: gdk::Key, state: gdk::ModifierType);

        /// Types `text` (`\n` = Return, `⌫` = Backspace, `\t` = Tab).
        fn text(&mut self, f: &Fixture, text: &str) {
            for c in text.chars() {
                let key = match c {
                    '\t' => gdk::Key::Tab,
                    '\n' => gdk::Key::Return,
                    BS => gdk::Key::BackSpace,
                    c => broadway_input::keyval(c),
                };
                let state = if c.is_uppercase() {
                    gdk::ModifierType::SHIFT_MASK
                } else {
                    gdk::ModifierType::empty()
                };
                self.key(f, key, state);
            }
        }

        /// Back to Vim's normal mode (Escape); without Vim it just closes the popup.
        fn escape(&mut self, f: &Fixture) {
            self.key(f, gdk::Key::Escape, gdk::ModifierType::empty());
            if f.editor.vim().is_some() {
                f.wait("normal mode", || f.mode() == Some(VimMode::Normal));
            }
        }

        /// Puts `marked` in the buffer and starts typing at its cursor (in Vim: `i`).
        fn start(&mut self, f: &Fixture, marked: &str) {
            self.escape(f);
            f.set(marked);
            if f.editor.vim().is_some() {
                self.key(f, broadway_input::keyval('i'), gdk::ModifierType::empty());
                f.wait("insert mode", || f.mode() == Some(VimMode::Insert));
            }
        }
    }

    /// What GTK does with a key, emulated: the key layer, then Vim, then the text view (characters
    /// typed, Return breaking the line with the line's indentation as auto-indent does, Backspace
    /// deleting a character, Tab indenting by two spaces).
    struct Emulated;

    impl Typist for Emulated {
        fn key(&mut self, f: &Fixture, keyval: gdk::Key, state: gdk::ModifierType) {
            let event = f.event(keyval, state);
            if keys::dispatch(f.editor.view(), &event) == glib::Propagation::Proceed
                && !f.editor.vim_blocks_key(keyval, state)
            {
                let consumed = f
                    .editor
                    .vim()
                    .is_some_and(|im| common::feed_vim_key(&im, f.editor.view(), keyval, state));
                let modified =
                    state.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
                if !consumed && !modified {
                    view_key(f, keyval);
                }
            }
            common::pump_for(Duration::from_millis(2));
        }
    }

    /// The text view's own handling of `keyval` (see [`Emulated`]).
    fn view_key(f: &Fixture, keyval: gdk::Key) {
        let buffer = f.buffer();
        match keyval {
            gdk::Key::Return => {
                let cursor = buffer.iter_at_mark(&buffer.get_insert());
                let mut start = cursor;
                start.set_line_offset(0);
                let line = buffer.text(&start, &cursor, true);
                let indent: String = line.chars().take_while(|c| *c == ' ').collect();
                buffer.insert_interactive_at_cursor(&format!("\n{indent}"), true);
            }
            gdk::Key::BackSpace => {
                let mut cursor = buffer.iter_at_mark(&buffer.get_insert());
                buffer.backspace(&mut cursor, true, true);
            }
            gdk::Key::Tab => {
                buffer.insert_interactive_at_cursor("  ", true);
            }
            k => {
                if let Some(c) = k.to_unicode().filter(|c| !c.is_control()) {
                    buffer.insert_interactive_at_cursor(&c.to_string(), true);
                }
            }
        }
    }

    /// Real key events through the private Broadway daemon; each key waits until the editor's key
    /// layer has seen it (a probe handler counts them).
    struct Real {
        browser: Browser,
        seen: Rc<Cell<u64>>,
    }

    impl Real {
        fn new(f: &Fixture) -> Self {
            let seen: Rc<Cell<u64>> = Rc::default();
            let count = seen.clone();
            keys::register(f.editor.view(), i32::MAX, move |_, _| {
                count.set(count.get() + 1);
                glib::Propagation::Proceed
            })
            .expect("the view has a key layer");
            Self {
                browser: Browser::connect(),
                seen,
            }
        }
    }

    impl Typist for Real {
        fn key(&mut self, f: &Fixture, key: gdk::Key, state: gdk::ModifierType) {
            let mut mods = 0;
            if state.contains(gdk::ModifierType::SHIFT_MASK) {
                mods |= SHIFT;
            }
            if state.contains(gdk::ModifierType::CONTROL_MASK) {
                mods |= CONTROL;
            }
            let before = self.seen.get();
            self.browser.key(key, mods);
            f.wait("the key to arrive", || self.seen.get() > before);
            common::pump_for(Duration::from_millis(5));
        }
    }

    // ───────────── The rules ─────────────

    /// One row: start from `doc`, type `typed`, and the text is `expected` (cursor marked).
    struct Row {
        doc: &'static str,
        typed: &'static str,
        expected: &'static str,
    }

    const fn row(doc: &'static str, typed: &'static str, expected: &'static str) -> Row {
        Row {
            doc,
            typed,
            expected,
        }
    }

    const ROWS: &[Row] = &[
        // Pairs, typed over.
        row("a ‸", "{x}", "a {x}‸"),
        row("a ‸", "(x)", "a (x)‸"),
        row("a ‸", "[x]", "a [x]‸"),
        row("a ‸", "{", "a {‸}"),
        row("‸word", "(", "(‸word"),
        row("a ‸ b)", "(", "a (‸ b)"),
        // In math: `\{\}`, `\left(\right)`, half-open intervals.
        row("$x‸$", " \\{a\\}", "$x \\{a\\}‸$"),
        row("$‸$", "\\left(x)", "$\\left(x\\right)‸$"),
        row("$‸$", "[0,1)", "$[0,1)‸$"),
        row("$‸$", "(0,1]", "$(0,1]‸$"),
        // The smart `$`.
        row("Let ‸", "$x$ be", "Let $x$ be‸"),
        row("costs \\‸", "$", "costs \\$‸"),
        // Not after `\`, not in comments or verbatim.
        row("text \\‸", "{", "text \\{‸"),
        row("‸", "\\[", "\\[‸"),
        row("% note ‸", "{($", "% note {($‸"),
        row(
            "\\begin{verbatim}\n‸\n\\end{verbatim}",
            "{$",
            "\\begin{verbatim}\n{$‸\n\\end{verbatim}",
        ),
        // Backspace on an empty pair.
        row("a ‸", "{⌫", "a ‸"),
        row("a ‸", "$⌫", "a ‸"),
        row("$‸$", "\\left(⌫", "$\\left‸$"),
        row("a {x‸}", "⌫", "a {‸}"),
        // Groups and formulas spanning lines: brackets are counted over the paragraph, and a closer
        // the helper inserted is always typed over (and deleted with its opener).
        row(
            "Text\\footnote{As shown\nin‸}\nNext.",
            " \\cite{X}",
            "Text\\footnote{As shown\nin \\cite{X}‸}\nNext.",
        ),
        row(
            "\\section{A long title\non ‸}\n",
            "\\emph{x}",
            "\\section{A long title\non \\emph{x}‸}\n",
        ),
        row(
            "Text\\footnote{Long note ‸\n}\nNext.",
            "\\cite{a}",
            "Text\\footnote{Long note \\cite{a}‸\n}\nNext.",
        ),
        row(
            "$$\\bigl( a + ‸\n b \\bigr)$$",
            "f(y)",
            "$$\\bigl( a + f(y)‸\n b \\bigr)$$",
        ),
        row("$\\frac{a‸}{}$", "}", "$\\frac{a}‸{}$"),
        // A typo and Backspace take back only what was typed.
        row("Let ‸$x$ be.", "$⌫", "Let ‸$x$ be."),
        row(
            "Text\\footnote{As shown\nin ‸}\nNext.",
            "{⌫",
            "Text\\footnote{As shown\nin ‸}\nNext.",
        ),
        // `\end` on `}` and Enter after `\begin`, with an indented body.
        row("‸", "\\begin{proof}", "\\begin{proof}‸\n\\end{proof}"),
        row(
            "‸",
            "\\begin{theorem}[Main]\nx",
            "\\begin{theorem}[Main]\n  x‸\n\\end{theorem}",
        ),
        row(
            "  ‸",
            "\\begin{align}\n",
            "  \\begin{align}\n    ‸\n  \\end{align}",
        ),
        row(
            "\\begin{proof}\n‸\n\\end{proof}",
            "\\begin{align}",
            "\\begin{proof}\n\\begin{align}‸\n\\end{align}\n\\end{proof}",
        ),
        // `\item` on Enter, and leaving the list on an empty item.
        row(
            "\\begin{itemize}\n  \\item a‸\n\\end{itemize}",
            "\nb",
            "\\begin{itemize}\n  \\item a\n  \\item b‸\n\\end{itemize}",
        ),
        row(
            "‸",
            "\\begin{enumerate}\nfirst\nsecond\n\nNext",
            "\\begin{enumerate}\n  \\item first\n  \\item second\n\\end{enumerate}\nNext‸",
        ),
    ];

    /// Runs the table with `typist`; `label` names the mode in failures.
    fn run_rows(f: &Fixture, typist: &mut dyn Typist, rows: &[Row], label: &str) {
        for row in rows {
            typist.start(f, row.doc);
            typist.text(f, row.typed);
            // The completion popup's idle work and highlighting settle.
            common::pump_for(Duration::from_millis(5));
            assert_eq!(
                f.shown(),
                row.expected,
                "{label}: typing {:?} into {:?}",
                row.typed,
                row.doc
            );
        }
        typist.escape(f);
    }

    fn rules_plain() {
        let f = fixture("rules-plain", false);
        run_rows(&f, &mut Emulated, ROWS, "plain");
    }

    fn rules_vim() {
        let f = fixture("rules-vim", true);
        assert!(f.editor.vim().is_some());
        run_rows(&f, &mut Emulated, ROWS, "vim insert");
    }

    // ───────────── What must not fire ─────────────

    /// Pastes, undo and redo, agent edits and Vim's normal mode never run a helper.
    fn never_on_other_edits() {
        for vim in [false, true] {
            let label = if vim { "vim" } else { "plain" };
            let f = fixture(&format!("never-{label}"), vim);
            let mut typist = Emulated;
            // A paste of `{`, `$` and `\begin{x}`.
            f.editor.view().clipboard().set_text("{$\\begin{x}");
            common::pump_for(Duration::from_millis(20));
            typist.start(&f, "a ‸");
            f.editor.view().emit_paste_clipboard();
            f.wait("the paste", || f.shown() == "a {$\\begin{x}‸");
            common::pump_for(Duration::from_millis(20));
            assert_eq!(
                f.shown(),
                "a {$\\begin{x}‸",
                "{label}: a paste is not typing"
            );

            // Undo and redo replay what was typed, and nothing more.
            typist.start(&f, "x ‸");
            typist.text(&f, "{");
            assert_eq!(f.shown(), "x {‸}");
            typist.escape(&f);
            f.buffer().undo();
            common::pump_for(Duration::from_millis(5));
            assert_eq!(
                f.buffer()
                    .text(&f.buffer().start_iter(), &f.buffer().end_iter(), true),
                "x ",
                "{label}: one undo removes the pair"
            );
            f.buffer().redo();
            common::pump_for(Duration::from_millis(5));
            assert_eq!(
                f.buffer()
                    .text(&f.buffer().start_iter(), &f.buffer().end_iter(), true),
                "x {}",
                "{label}: redo brings back the pair"
            );
            // Deleting the `}` of a `\begin{x}` and undoing it adds no `\end`.
            typist.start(&f, "\\begin{proof}‸");
            typist.text(&f, "⌫");
            assert_eq!(f.shown(), "\\begin{proof‸");
            typist.escape(&f);
            f.buffer().undo();
            common::pump_for(Duration::from_millis(5));
            assert_eq!(
                f.buffer()
                    .text(&f.buffer().start_iter(), &f.buffer().end_iter(), true),
                "\\begin{proof}",
                "{label}: undo is not typing"
            );

            // An agent edit that writes `\begin{x}` and `$`.
            f.set("‸\n");
            let reply = block_on(lemma_app::agent_edits::apply(
                &f.state.workspace,
                1,
                EditorRequest::Write {
                    path: f.dir.join("main.tex"),
                    content: "\\begin{lemma}\nLet $x\n".into(),
                },
            ));
            assert!(!reply.is_error, "{reply:?}");
            common::pump_for(Duration::from_millis(20));
            assert_eq!(f.editor.document().text(), "\\begin{lemma}\nLet $x\n");

            // Vim's normal mode: `{`, `(`, `$` are motions, not typing.
            if vim {
                typist.start(&f, "a ‸b");
                typist.escape(&f);
                for key in ['{', '$', '(', '['] {
                    let event = f.event(broadway_input::keyval(key), gdk::ModifierType::empty());
                    let before = f.shown();
                    let _ = keys::dispatch(f.editor.view(), &event);
                    assert_eq!(f.shown(), before, "normal-mode {key:?} is not typing");
                }
            }
        }
    }

    // ───────────── The switches ─────────────

    /// Each `[typing]` key switches its helper off at once (a live config reload).
    fn switches() {
        let f = fixture("switches", false);
        let mut typist = Emulated;
        let check = |typist: &mut Emulated, doc: &str, typed: &str, expected: &str, what: &str| {
            typist.start(&f, doc);
            typist.text(&f, typed);
            assert_eq!(f.shown(), expected, "{what}");
        };
        // On by default.
        check(&mut typist, "a ‸", "(", "a (‸)", "autopair on");
        f.config(|c| c.typing.autopair = false);
        check(&mut typist, "a ‸", "(", "a (‸", "autopair off");
        check(
            &mut typist,
            "a ‸",
            "{x}",
            "a {x}‸",
            "autopair off: nothing to type over",
        );
        check(&mut typist, "a {‸}", "⌫", "a ‸}", "autopair off: Backspace");
        check(&mut typist, "a ‸", "$", "a $‸$", "smart_dollar still on");
        f.config(|c| c.typing.smart_dollar = false);
        check(&mut typist, "a ‸", "$", "a $‸", "smart_dollar off");
        check(
            &mut typist,
            "‸",
            "\\begin{proof}",
            "\\begin{proof}‸\n\\end{proof}",
            "auto_end on",
        );
        f.config(|c| c.typing.auto_end = false);
        check(
            &mut typist,
            "‸",
            "\\begin{proof}",
            "\\begin{proof}‸",
            "auto_end off",
        );
        check(
            &mut typist,
            "\\begin{proof}‸\n\\end{proof}",
            "\n",
            "\\begin{proof}\n‸\n\\end{proof}",
            "auto_end off: no body indentation",
        );
        let list = "\\begin{itemize}\n  \\item a‸\n\\end{itemize}";
        check(
            &mut typist,
            list,
            "\n",
            "\\begin{itemize}\n  \\item a\n  \\item ‸\n\\end{itemize}",
            "item_on_enter on",
        );
        f.config(|c| c.typing.item_on_enter = false);
        check(
            &mut typist,
            list,
            "\n",
            "\\begin{itemize}\n  \\item a\n  ‸\n\\end{itemize}",
            "item_on_enter off",
        );
        typist.escape(&f);
    }

    /// `[typing] replacements` (off by default): `...` typed in text becomes `\dots`, in plain
    /// editing and in Vim insert mode; one undo (Ctrl+Z, or `u` after `<Esc>`) gives back the
    /// three dots, and typing on adds dots. A space or a line break typed right after that `\dots`
    /// gets `\dots{}` before it, as an undo step of its own.
    fn replacements() {
        for vim in [false, true] {
            let label = if vim { "vim" } else { "plain" };
            let f = fixture(&format!("replacements-{label}"), vim);
            let mut typist = Emulated;
            let check = |typist: &mut Emulated, doc: &str, typed: &str, expected: &str| {
                typist.start(&f, doc);
                typist.text(&f, typed);
                assert_eq!(
                    f.shown(),
                    expected,
                    "{label}: typing {typed:?} into {doc:?}"
                );
            };
            check(&mut typist, "Wait‸", "...", "Wait...‸");
            f.config(|c| c.typing.replacements = true);
            check(&mut typist, "Wait‸", "...", "Wait\\dots‸");
            check(&mut typist, "and so on‸.", "...", "and so on\\dots‸.");
            // Not in math, comments or verbatim, and not after `\.` (the dot accent).
            check(&mut typist, "$x_1, ‸$", "...", "$x_1, ...‸$");
            check(&mut typist, "% ‸", "...", "% ...‸");
            check(
                &mut typist,
                "\\begin{verbatim}\n‸\n\\end{verbatim}",
                "...",
                "\\begin{verbatim}\n...‸\n\\end{verbatim}",
            );
            check(&mut typist, "\\‸", "...", "\\...‸");
            // In a snippet's stop (`\text{…}` in math is text) the session stays (Tab moving on is
            // checked on real keys, in `REAL_REPLACEMENT_ROWS`).
            for (typed, expected) in [
                ("x tta...", "$x \\text{a\\dots‸}$"),
                ("x tt...", "$x \\text{\\dots‸}$"),
            ] {
                typist.start(&f, "$‸$");
                typist.text(&f, typed);
                assert_eq!(f.shown(), expected, "{label}: {typed:?}");
                assert!(
                    completion::snippet_active(&f.state, &f.editor),
                    "{label}: {typed:?} keeps the session"
                );
            }
            // A space or a line break typed right after the replacement's `\dots` stays in the
            // output: `\dots{}` before it (TeX skips the blanks after a control word).
            check(&mut typist, "Wait‸", "... and", "Wait\\dots{} and‸");
            check(&mut typist, "Wait‸", "...\nand", "Wait\\dots{}\nand‸");
            check(&mut typist, "  so‸", "...\nand", "  so\\dots{}\n  and‸");
            check(&mut typist, "Wait‸ there", "... ", "Wait\\dots{} ‸ there");
            // Shift+Enter breaks the line plainly, and the space it makes is kept too.
            typist.start(&f, "Wait‸");
            typist.text(&f, "...");
            typist.key(&f, gdk::Key::Return, gdk::ModifierType::SHIFT_MASK);
            assert_eq!(f.shown(), "Wait\\dots{}\n‸", "{label}: Shift+Enter");
            // In `\text` inside math too (text); never in math, where there was no replacement.
            check(
                &mut typist,
                "$\\text{a‸}$",
                "... b",
                "$\\text{a\\dots{} b‸}$",
            );
            check(&mut typist, "$x‸$", "... y", "$x... y‸$");
            // A space or a line break that already follows the dots, with text after it, gets the
            // braces at once (`three\dots and` printed "three…and"); at the end of a paragraph or of
            // the document they do not matter.
            check(&mut typist, "three‸ and", "...", "three\\dots{}‸ and");
            check(&mut typist, "three‸\nand", "...", "three\\dots{}‸\nand");
            check(
                &mut typist,
                "three‸ % a note\nand",
                "...",
                "three\\dots{}‸ % a note\nand",
            );
            check(
                &mut typist,
                "three‸\n\nNext.",
                "...",
                "three\\dots‸\n\nNext.",
            );
            check(&mut typist, "three‸ ", "...", "three\\dots‸ ");
            check(
                &mut typist,
                "$\\text{a‸ b}$",
                "...",
                "$\\text{a\\dots{}‸ b}$",
            );
            if !vim {
                // One undo gives back the dots, braces and all.
                typist.start(&f, "three‸ and");
                typist.text(&f, "...");
                f.buffer().undo();
                common::pump_for(Duration::from_millis(5));
                assert_eq!(f.shown(), "three...‸ and", "undo gives back the dots");
            }
            // Not after any other character, and not after a `\dots` typed by hand.
            check(&mut typist, "Wait‸", "..., and", "Wait\\dots, and‸");
            check(&mut typist, "Wait‸", "...) and", "Wait\\dots) and‸");
            check(&mut typist, "Wait‸", "\\dots and", "Wait\\dots and‸");
            // Nor after one the cursor left and came back to.
            typist.start(&f, "Wait‸");
            typist.text(&f, "...");
            let at = |n: i32| f.buffer().iter_at_offset(n);
            f.buffer().place_cursor(&at(4));
            common::pump_for(Duration::from_millis(5));
            f.buffer().place_cursor(&at(9));
            typist.text(&f, " and");
            assert_eq!(f.shown(), "Wait\\dots and‸", "{label}: moved away and back");
            // One undo takes the braces back and keeps what was typed.
            typist.start(&f, "Wait‸");
            typist.text(&f, "... ");
            assert_eq!(f.shown(), "Wait\\dots{} ‸");
            if vim {
                typist.escape(&f);
                typist.text(&f, "u");
                f.wait("the undo", || !f.shown().contains('{'));
            } else {
                f.buffer().undo();
                common::pump_for(Duration::from_millis(5));
            }
            assert_eq!(
                f.buffer()
                    .text(&f.buffer().start_iter(), &f.buffer().end_iter(), true),
                "Wait\\dots ",
                "{label}: one undo takes the braces back"
            );
            typist.escape(&f);
            // One undo gives back the dots; a fourth dot then is a dot.
            typist.start(&f, "Wait‸");
            typist.text(&f, "...");
            assert_eq!(f.shown(), "Wait\\dots‸");
            if vim {
                typist.escape(&f);
                typist.text(&f, "u");
                f.wait("the undo", || !f.shown().contains("\\dots"));
                assert_eq!(
                    f.buffer()
                        .text(&f.buffer().start_iter(), &f.buffer().end_iter(), true),
                    "Wait..."
                );
            } else {
                f.buffer().undo();
                common::pump_for(Duration::from_millis(5));
                assert_eq!(f.shown(), "Wait...‸", "{label}: undo gives back the dots");
                typist.text(&f, ".");
                assert_eq!(f.shown(), "Wait....‸", "{label}: a fourth dot");
            }
            typist.escape(&f);
        }
    }

    // ───────────── Enter and the completion popup ─────────────

    /// While the popup is open Enter is the popup's: accepting a proposal adds nothing; a plain
    /// line break the view inserts becomes the helper's result.
    fn enter_with_the_popup() {
        let mut config = config(false);
        config.completion.auto = true;
        let f = fixture_with("popup", config);
        let list = "Lorem ipsum dolor.\n\\begin{itemize}\n  \\item Lor‸\n\\end{itemize}";
        f.set(list);
        completion::refresh_project(&f.state);
        common::pump_until(TIMEOUT, || !completion::project_busy(&f.state));
        // A popup with its first row selected: Enter accepts it (the view gets no line break).
        f.show_popup();
        let event = f.event(gdk::Key::Return, gdk::ModifierType::empty());
        assert_eq!(
            keys::dispatch(f.editor.view(), &event),
            glib::Propagation::Proceed,
            "Enter goes on to the popup"
        );
        let item = completion::shown_items(&f.state, &f.editor)
            .into_iter()
            .find(|i| i.label == "Lorem")
            .expect("Lorem is proposed");
        completion::accept(&f.state, &f.editor, &item);
        completion::hide(&f.state, &f.editor);
        common::pump_for(Duration::from_millis(30));
        assert_eq!(
            f.shown(),
            "Lorem ipsum dolor.\n\\begin{itemize}\n  \\item Lorem‸\n\\end{itemize}"
        );
        // A popup without a selection lets the line break through: it gets its `\item`.
        f.set(list);
        f.show_popup();
        Emulated.key(&f, gdk::Key::Return, gdk::ModifierType::empty());
        common::pump_for(Duration::from_millis(30));
        assert_eq!(
            f.shown(),
            "Lorem ipsum dolor.\n\\begin{itemize}\n  \\item Lor\n  \\item ‸\n\\end{itemize}"
        );
        completion::hide(&f.state, &f.editor);
    }

    /// Inside an active snippet: pairs typed in a stop keep the session (that Tab then moves on to
    /// the next stop is checked on real keys, [`REAL_ROWS`]); Backspace on an empty pair ends it
    /// first (GtkSourceView would rewrite its mirrors).
    fn inside_a_snippet() {
        for vim in [false, true] {
            let label = if vim { "vim" } else { "plain" };
            let f = fixture(&format!("snippet-{label}"), vim);
            let mut typist = Emulated;
            typist.start(&f, "$‸$");
            typist.text(&f, "x ff(a");
            assert_eq!(f.shown(), "$x \\frac{(a‸)}{}$", "{label}");
            assert!(completion::snippet_active(&f.state, &f.editor), "{label}");
            typist.text(&f, ")");
            assert_eq!(f.shown(), "$x \\frac{(a)‸}{}$", "{label}");
            assert!(
                completion::snippet_active(&f.state, &f.editor),
                "{label}: typing a pair keeps the session"
            );
            typist.start(&f, "$‸$");
            typist.text(&f, "x ff");
            assert!(completion::snippet_active(&f.state, &f.editor), "{label}");
            typist.text(&f, "⌫");
            assert_eq!(
                f.shown(),
                "$x \\frac‸{}$",
                "{label}: Backspace on the stop's pair"
            );
            assert!(
                !completion::snippet_active(&f.state, &f.editor),
                "{label}: the session ended"
            );
            typist.text(&f, "x");
            assert_eq!(f.shown(), "$x \\fracx‸{}$", "{label}");
            typist.escape(&f);
        }
    }

    /// Shift+Enter breaks the line without any helper.
    fn shift_enter() {
        let f = fixture("shift-enter", false);
        f.set("\\begin{itemize}\n  \\item a‸\n\\end{itemize}");
        let event = f.event(gdk::Key::Return, gdk::ModifierType::SHIFT_MASK);
        assert_eq!(
            keys::dispatch(f.editor.view(), &event),
            glib::Propagation::Proceed
        );
        assert_eq!(f.shown(), "\\begin{itemize}\n  \\item a‸\n\\end{itemize}");
    }

    /// `detach` removes the key handler; detaching twice is harmless.
    fn detach() {
        let f = fixture("detach", false);
        let layer = f.editor.view().key_layer().expect("a key layer");
        let handlers = layer.len();
        typing::detach(&f.state, &f.editor);
        assert_eq!(layer.len(), handlers - 1);
        let mut typist = Emulated;
        typist.start(&f, "a ‸");
        typist.text(&f, "(");
        assert_eq!(f.shown(), "a (‸");
        typing::detach(&f.state, &f.editor);
        typing::attach(&f.state, &f.editor);
        assert_eq!(layer.len(), handlers);
        typist.text(&f, "(");
        assert_eq!(f.shown(), "a ((‸)");
    }

    /// The keys whose rules look at environments (Enter in prose, `}` completing `\begin{proof`,
    /// Enter after `\begin{proof}`) in the middle of `large.tex`: 60k lines, 10k of them with
    /// `\begin`, `\end` or `\item`. Each key's whole dispatch is measured (the helper and its
    /// edit).
    fn perf_typing_large_tex() {
        let f = fixture("perf-large", false);
        let text = std::fs::read_to_string(common::fixtures().join("large.tex")).unwrap();
        let buffer = f.buffer().clone();
        buffer.set_text(&text);
        let doc = f.editor.document().clone();
        f.wait("the scanner states", || doc.has_line_states());
        // A prose line near the middle.
        let mut line = buffer.line_count() / 2;
        while !doc
            .line_text(line as u32)
            .is_some_and(|l| l.starts_with("Line 3 with math"))
        {
            line += 1;
        }
        let press = |key: gdk::Key| {
            let event = f.event(key, gdk::ModifierType::empty());
            let started = Instant::now();
            let propagation = keys::dispatch(f.editor.view(), &event);
            (started.elapsed(), propagation)
        };
        let settle = || {
            f.wait("the scanner states", || doc.has_line_states());
            common::pump_for(Duration::from_millis(2));
        };
        let at_line_end = |line: i32| {
            let mut iter = buffer.iter_at_line(line).unwrap();
            iter.forward_to_line_end();
            buffer.place_cursor(&iter);
            settle();
        };
        let drop_lines = |from: i32, n: i32| {
            let mut start = buffer.iter_at_line(from).unwrap();
            let mut end = buffer.iter_at_line(from + n).unwrap();
            buffer.delete(&mut start, &mut end);
            settle();
        };
        let (mut prose, mut close, mut enter) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..30 {
            // Enter at the end of a prose line: no helper applies.
            at_line_end(line);
            let (t, p) = press(gdk::Key::Return);
            assert_eq!(p, glib::Propagation::Proceed);
            prose.push(t);
            // `}` completing `\begin{proof` on a line of its own.
            let mut iter = buffer.iter_at_line(line + 1).unwrap();
            buffer.insert(&mut iter, "\\begin{proof\n");
            at_line_end(line + 1);
            let (t, p) = press(gdk::Key::braceright);
            assert_eq!(p, glib::Propagation::Stop);
            close.push(t);
            drop_lines(line + 1, 2);
            // Enter after `\begin{proof}`.
            let mut iter = buffer.iter_at_line(line + 1).unwrap();
            buffer.insert(&mut iter, "\\begin{proof}\n");
            at_line_end(line + 1);
            let (t, p) = press(gdk::Key::Return);
            assert_eq!(p, glib::Propagation::Stop);
            enter.push(t);
            drop_lines(line + 1, 3);
        }
        let mut over = Vec::new();
        for (name, samples) in [
            ("Enter in prose", &mut prose),
            ("`}` completing \\begin{proof", &mut close),
            ("Enter after \\begin{proof}", &mut enter),
        ] {
            samples.sort();
            let (p50, p90) = (samples[samples.len() / 2], samples[samples.len() * 9 / 10]);
            println!("    large.tex, {name}: median {p50:?}, p90 {p90:?}");
            // §7 asks ≤ 2 ms p99 per keystroke up to 10k lines: these keys do not grow with the
            // document, so six times that still fits.
            if !cfg!(debug_assertions) && p90 > Duration::from_millis(2) {
                over.push(format!("{name}: p90 {p90:?}"));
            }
        }
        assert!(over.is_empty(), "{}", over.join("; "));
    }

    // ───────────── Real input ─────────────

    fn typing_helpers_on_real_key_events() {
        broadway_input::run_child(REAL_CHILD, 3);
    }

    /// Rows checked on real key events (a subset of [`ROWS`] covering every helper).
    const REAL_ROWS: &[Row] = &[
        row("a ‸", "{x}", "a {x}‸"),
        // A pair typed in a snippet's stop keeps the snippet: Tab goes on to the next stop.
        row("$‸$", "x ff(a)\tb", "$x \\frac{(a)}{b‸}$"),
        row("$‸$", "\\left(x)", "$\\left(x\\right)‸$"),
        row("$‸$", "[0,1)", "$[0,1)‸$"),
        row("Let ‸", "$x$ be", "Let $x$ be‸"),
        row("% note ‸", "{$", "% note {$‸"),
        row("a ‸", "{⌫", "a ‸"),
        row(
            "‸",
            "\\begin{theorem}[Main]\nx",
            "\\begin{theorem}[Main]\n  x‸\n\\end{theorem}",
        ),
        row(
            "‸",
            "\\begin{enumerate}\nfirst\n\nNext",
            "\\begin{enumerate}\n  \\item first\n\\end{enumerate}\nNext‸",
        ),
    ];

    /// Rows checked on real key events with `[typing] replacements` on: `...` becomes `\dots`, also
    /// in a snippet's stop, whose session goes on (Tab to the snippet's exit).
    const REAL_REPLACEMENT_ROWS: &[Row] = &[
        row("Wait‸", "...", "Wait\\dots‸"),
        row("Wait‸", "... and", "Wait\\dots{} and‸"),
        row("Wait‸", "...\nand", "Wait\\dots{}\nand‸"),
        row("Wait‸", "..., and", "Wait\\dots, and‸"),
        row("$‸$", "x tta...\tb", "$x \\text{a\\dots}b‸$"),
        row("$‸$", "x tt...\tb", "$x \\text{\\dots}b‸$"),
        row("$x‸$", "...", "$x...‸$"),
    ];

    pub fn real_child() {
        let mut config = config(false);
        config.completion.auto = true;
        let f = fixture_with("real", config);
        let mut typist = Real::new(&f);
        for vim in [false, true] {
            f.state.set_vim_enabled(vim);
            common::pump_for(Duration::from_millis(30));
            let label = if vim { "real vim insert" } else { "real plain" };
            run_rows(&f, &mut typist, REAL_ROWS, label);
            f.config(|c| c.typing.replacements = true);
            run_rows(&f, &mut typist, REAL_REPLACEMENT_ROWS, label);
            f.config(|c| c.typing.replacements = false);
            // A paste is not typing: Ctrl+V in plain editing (in Vim insert mode Ctrl+V inserts the
            // next key literally, so the clipboard is pasted as the context menu does).
            f.editor.view().clipboard().set_text("{$");
            common::pump_for(Duration::from_millis(20));
            typist.start(&f, "a ‸");
            if vim {
                f.editor.view().emit_paste_clipboard();
            } else {
                typist.key(
                    &f,
                    broadway_input::keyval('v'),
                    gdk::ModifierType::CONTROL_MASK,
                );
            }
            f.wait("the paste", || f.shown() == "a {$‸");
            common::pump_for(Duration::from_millis(20));
            assert_eq!(f.shown(), "a {$‸", "{label}: a paste");
            // Enter with a word popup open (nothing selected): the line break gets its `\item`.
            typist.start(
                &f,
                "Lorem ipsum dolor.\n\\begin{itemize}\n  \\item ‸\n\\end{itemize}",
            );
            completion::refresh_project(&f.state);
            common::pump_until(TIMEOUT, || !completion::project_busy(&f.state));
            typist.text(&f, "Lor");
            f.wait("the word popup", || completion::popup_visible(&f.editor));
            typist.text(&f, "\n");
            f.wait("the new item", || {
                f.shown().contains("\\item Lor\n  \\item ‸")
            });
            typist.escape(&f);
        }
    }

    // ───────────── Performance ─────────────

    /// Main-thread time of the helper keys (`{`, `}` typed over, `$`, Backspace on a pair, Enter in
    /// a list and in plain text) on a 5k-line document: the key layer, the edit and the document's
    /// observers. Budget (ARCHITECTURE §7): ≤ 2 ms p99 per keystroke, checked in release builds.
    fn perf_typing_keys() {
        let f = fixture("perf", false);
        let paragraph = "Some text with $x^2 + y$ and \\emph{words} in it, \\cite{key}.\n";
        let mut doc = String::from("\\documentclass{article}\n\\begin{document}\n");
        for i in 0..1000 {
            doc.push_str(&format!("\\section{{S{i}}}\n"));
            doc.push_str(paragraph);
            doc.push_str("\\begin{itemize}\n  \\item one\n\\end{itemize}\n");
        }
        doc.push_str("\\begin{itemize}\n  \\item last‸\n\\end{itemize}\nEnd.\n\\end{document}\n");
        let mut samples = Vec::new();
        for round in 0..60 {
            f.set(&doc);
            let mut press = |key: gdk::Key| {
                let event = f.event(key, gdk::ModifierType::empty());
                let started = Instant::now();
                let _ = keys::dispatch(f.editor.view(), &event);
                samples.push(started.elapsed());
            };
            press(gdk::Key::braceleft);
            press(gdk::Key::braceright);
            press(gdk::Key::dollar);
            press(gdk::Key::BackSpace);
            press(gdk::Key::Return);
            if round == 0 {
                assert!(
                    f.shown().contains("\\item last{}\n  \\item ‸"),
                    "{}",
                    f.shown()
                );
            }
            // Plain text far from any list: the backward scan is capped.
            let end = f.buffer().end_iter();
            f.buffer().place_cursor(&end);
            press(gdk::Key::Return);
        }
        samples.sort();
        let p99 = samples[samples.len() * 99 / 100];
        println!(
            "typing keys: {} samples, median {:?}, p99 {p99:?}",
            samples.len(),
            samples[samples.len() / 2]
        );
        if !cfg!(debug_assertions) {
            assert!(p99 <= Duration::from_millis(2), "p99 {p99:?} > 2 ms");
        }
    }

    mod regress2_e1 {
        //! Regression tests for the defects confirmed in the second review round, area E1
        //! (highlighting, spell check, typing helpers). Each test reproduces one finding and fails until
        //! it is fixed.
        //!
        //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_regress2_e1`.

        use super::common;

        use adw::prelude::*;
        use gtk::gdk;
        use lemma_app::editor::highlight::{self, Highlighter};
        use lemma_app::editor::keys;
        use lemma_app::editor::{Editor, completion, spell, typing};
        use lemma_app::window::WindowState;
        use lemma_app::workspace::Workspace;
        use lemma_config::Config;
        use lemma_core::ProjectRoot;
        use std::cell::RefCell;
        use std::path::{Path, PathBuf};
        use std::rc::Rc;
        use std::time::{Duration, Instant};

        pub(super) const TESTS: &[common::Test] = &[
            // E1-5
            (
                "regress2_enter_and_begin_cost_scales_with_document",
                enter_and_begin_cost,
            ),
            // E1-6
            ("regress2_lone_cr_tagging_cost", lone_cr_tagging_cost),
            // E1-7
            (
                "regress2_lone_cr_margin_idle_makes_progress",
                lone_cr_margin_progress,
            ),
            // E1-9
            (
                "regress2_changed_word_list_reread_on_reload",
                word_list_reread_on_reload,
            ),
        ];

        const TIMEOUT: Duration = Duration::from_secs(30);

        fn block_on<F: std::future::Future>(f: F) -> F::Output {
            glib::MainContext::default().block_on(f)
        }

        // ───────────── Fixture ─────────────

        struct Fixture {
            state: Rc<WindowState>,
            editor: Rc<Editor>,
            _dir: PathBuf,
        }

        fn base_config() -> Config {
            let mut config = Config::default();
            config.build.on_save = false;
            config.build.on_agent_turn_end = false;
            config.editor.vim = false;
            config.completion.auto = false;
            config.spell.word_lists = Vec::new();
            config.spell.enabled = false;
            config.agent.node = "/nonexistent/lemma-test/node".into();
            config.agent.claude = "/nonexistent/lemma-test/claude".into();
            config
        }

        fn window(
            name: &str,
            files: &[(&str, &str)],
            mut config: Config,
        ) -> (Rc<WindowState>, PathBuf) {
            if let Some(settings) = gtk::Settings::default() {
                settings.set_gtk_cursor_blink(false);
                settings.set_gtk_enable_animations(false);
            }
            let dir = common::temp_dir(name);
            for (file, text) in files {
                std::fs::write(dir.join(file), text).unwrap();
            }
            config.agent.adapter_dir = dir.join(".no-adapter");
            let app = common::application();
            let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
            let state = WindowState::new(&app, Rc::new(config), None, ws, true);
            lemma_app::app::set_accels(&app, &state.config.keys);
            state.window.set_default_size(900, 700);
            state.pdf_pane.set_visible(false);
            state.window.present();
            common::pump_until(TIMEOUT, || state.window.is_mapped());
            (state, dir)
        }

        /// Opens `path` without `block_on` (which never returns while an idle spins, see E1-7).
        fn open(state: &Rc<WindowState>, path: &Path) -> Rc<Editor> {
            let slot: Rc<RefCell<Option<Rc<Editor>>>> = Rc::default();
            let out = slot.clone();
            let st = state.clone();
            let path = path.to_owned();
            glib::MainContext::default().spawn_local(async move {
                let editor = st.open_file(&path).await.expect("open");
                out.replace(Some(editor));
            });
            common::pump_until(Duration::from_secs(120), || slot.borrow().is_some());
            slot.take().unwrap()
        }

        fn fixture(name: &str, file: &str, text: &str, config: Config) -> Fixture {
            let (state, dir) = window(name, &[(file, text)], config);
            let editor = open(&state, &dir.join(file));
            common::pump_until(TIMEOUT, || editor.view().has_focus());
            completion::refresh_project(&state);
            common::pump_until(TIMEOUT, || !completion::project_busy(&state));
            Fixture {
                state,
                editor,
                _dir: dir,
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                completion::hide(&self.state, &self.editor);
                self.state.window.destroy();
                common::pump_for(Duration::from_millis(20));
            }
        }

        impl Fixture {
            fn buffer(&self) -> &sourceview5::Buffer {
                self.editor.buffer()
            }
        }

        // ───────────── E1-5: Enter and `}` copy and scan the whole document ─────────────

        /// A document of `n` prose lines in a `document` environment.
        fn paper(n: usize) -> String {
            let mut text = String::from("\\documentclass{article}\n\\begin{document}\n");
            for i in 0..n {
                text.push_str(&format!(
                    "Line {i} of the paper, with some words and $x_{{{i}}} + y$ math.\n"
                ));
            }
            text.push_str("\\end{document}\n");
            text
        }

        /// Median and p90 of `samples`.
        fn stats(samples: &mut [Duration]) -> (Duration, Duration) {
            samples.sort();
            let at = |q: f64| samples[((samples.len() as f64 * q) as usize).min(samples.len() - 1)];
            (at(0.5), at(0.9))
        }

        /// The typing helper's own main-thread time for its keys on the fixture's document: the time
        /// of the key in the key layer minus the time of the same edits made straight in the buffer
        /// (which the scanner, the highlighter and GTK cost anyway). The keys: `}` completing
        /// `\begin{proof` near the top, Enter after `\begin{proof}` near the top, and Enter at the end
        /// of a prose line in the middle (no helper applies, nothing is edited).
        fn key_costs(f: &Fixture, rounds: usize) -> [(Duration, Duration); 3] {
            let buffer = f.buffer().clone();
            let doc = f.editor.document().clone();
            let view = f.editor.view().clone();
            let dispatch = |keyval: gdk::Key| {
                let event = keys::event_for(&f.editor, keyval, gdk::ModifierType::empty());
                let t = Instant::now();
                let propagation = keys::dispatch(&view, &event);
                (t.elapsed(), propagation)
            };
            let settle = || {
                common::pump_until(TIMEOUT, || doc.has_line_states());
                common::pump_for(Duration::from_millis(3));
            };
            // Puts `text` as line `line` and the cursor at its end.
            let put_line = |line: i32, text: &str| {
                let mut at = buffer.iter_at_line(line).unwrap();
                buffer.insert(&mut at, &format!("{text}\n"));
                let mut cursor = buffer.iter_at_line(line).unwrap();
                cursor.forward_to_line_end();
                buffer.place_cursor(&cursor);
                settle();
            };
            let drop_lines = |line: i32, n: i32| {
                let mut start = buffer.iter_at_line(line).unwrap();
                let mut end = buffer.iter_at_line(line + n).unwrap();
                buffer.delete(&mut start, &mut end);
                settle();
            };
            // The same insertions at the cursor (in this order, as the helper makes them), straight in
            // the buffer, as one user action.
            let direct = |texts: &[&str]| {
                let t = Instant::now();
                buffer.begin_user_action();
                let offset = buffer.cursor_position();
                for text in texts {
                    buffer.insert(&mut buffer.iter_at_offset(offset), text);
                }
                buffer.place_cursor(&buffer.iter_at_offset(offset + 1));
                buffer.end_user_action();
                t.elapsed()
            };
            let overhead = |key: Duration, edit: Duration| key.saturating_sub(edit);
            let mut close = Vec::new();
            let mut enter_begin = Vec::new();
            let mut enter_prose = Vec::new();
            let line = 4;
            for _ in 0..rounds {
                // `}` completing `\begin{proof` on a line of its own near the top.
                put_line(line, "\\begin{proof");
                let (key, p) = dispatch(gdk::Key::braceright);
                assert_eq!(p, glib::Propagation::Stop, "the helper handles `}}`");
                let added = doc.line_text(line as u32 + 1).unwrap_or_default();
                assert!(added.starts_with("\\end{proof}"), "{added:?}");
                drop_lines(line, 2);
                put_line(line, "\\begin{proof");
                // The helper's two edits: `\end{proof}` at the line end, then the `}` before it.
                let edit = direct(&["\n\\end{proof}", "}"]);
                close.push(overhead(key, edit));
                drop_lines(line, 2);

                // Enter after `\begin{proof}`.
                put_line(line, "\\begin{proof}");
                let (key, p) = dispatch(gdk::Key::Return);
                assert_eq!(p, glib::Propagation::Stop, "the helper handles Enter");
                let body = doc.line_text(line as u32 + 1).unwrap_or_default();
                let body = body.trim_end_matches('\n').to_owned();
                drop_lines(line, 3);
                put_line(line, "\\begin{proof}");
                let edit = direct(&[&format!("\n{body}\n\\end{{proof}}")]);
                enter_begin.push(overhead(key, edit));
                drop_lines(line, 3);

                // Enter at the end of a prose line in the middle: no helper applies.
                let middle = buffer.line_count() / 2;
                let mut cursor = buffer.iter_at_line(middle).unwrap();
                cursor.forward_to_line_end();
                buffer.place_cursor(&cursor);
                settle();
                let (key, p) = dispatch(gdk::Key::Return);
                assert_eq!(
                    p,
                    glib::Propagation::Proceed,
                    "no helper for Enter in prose"
                );
                enter_prose.push(key);
            }
            [
                stats(&mut close),
                stats(&mut enter_begin),
                stats(&mut enter_prose),
            ]
        }

        fn enter_and_begin_cost() {
            let rounds = 21;
            let small = paper(500);
            let large = paper(9_990);
            let f = fixture("e1-5-small", "main.tex", &small, base_config());
            let small_costs = key_costs(&f, rounds);
            drop(f);
            let f = fixture("e1-5-large", "main.tex", &large, base_config());
            let large_costs = key_costs(&f, rounds);
            // For the record: Enter in prose with the typing helpers detached.
            typing::detach(&f.state, &f.editor);
            let detached = {
                let mut samples: Vec<Duration> = (0..rounds)
                    .map(|_| {
                        let event = keys::event_for(
                            &f.editor,
                            gdk::Key::Return,
                            gdk::ModifierType::empty(),
                        );
                        let t = Instant::now();
                        let _ = keys::dispatch(f.editor.view(), &event);
                        t.elapsed()
                    })
                    .collect();
                stats(&mut samples)
            };
            println!("    Enter in prose on 9992 lines, typing helpers detached: {detached:?}");
            let names = [
                "`}` completing \\begin{proof}",
                "Enter after \\begin{proof}",
                "Enter in prose",
            ];
            let mut wrong = Vec::new();
            for (i, name) in names.iter().enumerate() {
                let (s50, s90) = small_costs[i];
                let (l50, l90) = large_costs[i];
                println!(
                    "    {name}, the helper's own time: 502 lines median {s50:?} p90 {s90:?}; 9992 lines \
                     median {l50:?} p90 {l90:?}"
                );
                // Work that does not depend on the document's size: 20 times the lines may cost a
                // little more, not 20 times as much.
                if l50 > s50 * 3 + Duration::from_micros(300) {
                    wrong.push(format!(
                        "{name}: median {l50:?} on 9992 lines against {s50:?} on 502 lines"
                    ));
                }
                // §7: ≤ 2 ms p99 per keystroke at ≤ 10k lines (checked in release builds).
                if !cfg!(debug_assertions) && l90 > Duration::from_millis(2) {
                    wrong.push(format!(
                        "{name}: p90 {l90:?} on 9992 lines, above the §7 budget of 2 ms"
                    ));
                }
            }
            assert!(
                wrong.is_empty(),
                "the typing helpers' work per key grows with the document:\n{}",
                wrong.join("\n")
            );
        }

        // ───────────── E1-6 / E1-7: a lone CR makes tagging O(file size) per range ─────────────

        fn hl(editor: &Editor) -> Rc<Highlighter> {
            highlight::highlighter(editor).expect("the editor is highlighted")
        }

        /// Whether every line of the window is tagged with its current tokens.
        fn window_tagged(h: &Highlighter) -> bool {
            h.window()
                .is_some_and(|w| w.tagged.clone().all(|line| h.is_current(line)))
        }

        /// Pumps the main loop until the window is tagged; returns the highlighter's work meanwhile, or
        /// `None` after `timeout`.
        fn settle_tagging(h: &Highlighter, timeout: Duration) -> Option<Duration> {
            let work = h.work_time();
            let deadline = Instant::now() + timeout;
            let context = glib::MainContext::default();
            // Let the scroll's idles get queued first.
            context.iteration(false);
            while !window_tagged(h) {
                if Instant::now() >= deadline {
                    return None;
                }
                context.iteration(false);
            }
            // And whatever is still queued.
            while context.pending() && Instant::now() < deadline {
                context.iteration(false);
            }
            Some(h.work_time() - work)
        }

        /// Scrolls `editor` so that line `line` is at the top.
        fn scroll_to(editor: &Editor, line: u32) {
            let doc = editor.document();
            let iter = doc.iter_at_byte(doc.line_index().line_start(line)).unwrap();
            let (y, _) = editor.view().line_yrange(&iter);
            editor.view().vadjustment().unwrap().set_value(f64::from(y));
        }

        fn large_tex() -> String {
            std::fs::read_to_string(common::fixtures().join("large.tex")).unwrap()
        }

        fn lone_cr_tagging_cost() {
            // 20k lines (2.3 MB), each with many token kinds (so many tags per line), in a small font
            // without wrapping (so many lines on screen).
            let mut text = String::from("\\documentclass{article}\n\\begin{document}\n");
            for i in 0..20_000 {
                text.push_str(&format!(
                    "\\section{{T}} \\begin{{x}}\\end{{x}} A~\\ref{{a{i}}} \\cite{{b}} \\label{{c}} \
                     \\input{{d}} \\usepackage{{e}} \\hypersetup{{k=v}} \\verb|v| \\emph{{w}} \
                     $x^2 \\alpha$ % c\n"
                ));
            }
            text.push_str("\\end{document}\n");
            let mut config = base_config();
            config.editor.font = "Monospace 4".into();
            config.editor.wrap = false;
            let (state, dir) = window("e1-6", &[("main.tex", &text)], config);
            lemma_app::editor::install_css(&gdk::Display::default().unwrap(), &state.config.editor);
            let editor = open(&state, &dir.join("main.tex"));
            common::pump_until(TIMEOUT * 4, || {
                editor.view().height() > 0 && editor.document().has_line_states()
            });
            let h = hl(&editor);
            settle_tagging(&h, TIMEOUT).expect("the first window is tagged");
            let lines = editor.document().line_index().line_count();
            // The pass over the visible lines after a scroll (before the next frame, no time budget).
            let visible_pass = |line: u32| {
                scroll_to(&editor, line);
                let work = h.work_time();
                h.flush_visible();
                let visible = h.window().map(|w| w.visible).unwrap_or_default();
                (h.work_time() - work, visible)
            };
            // Without a lone CR: a scroll to untagged lines near the end.
            let (plain, plain_lines) = visible_pass(lines * 85 / 100);
            settle_tagging(&h, TIMEOUT).expect("tagged");
            // One lone CR near the top (an agent edit or a paste can bring one in).
            let buffer = editor.buffer();
            let mut at = buffer.iter_at_line_offset(5, 2).unwrap();
            buffer.insert(&mut at, "\r");
            assert_ne!(
                buffer.line_count() as u32,
                editor.document().line_index().line_count()
            );
            h.flush_visible();
            common::pump_for(Duration::from_millis(200));
            // The cost of one copy of the text, for scale.
            let copy = (0..5)
                .map(|_| {
                    let t = Instant::now();
                    let _ = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
                    t.elapsed()
                })
                .min()
                .unwrap();
            let (with_cr, cr_lines) = visible_pass(lines * 95 / 100);
            state.window.destroy();
            common::pump_for(Duration::from_millis(20));
            println!(
                "    visible pass after a scroll near the end of a 30k-line document: plain {plain:?} \
                 (lines {plain_lines:?}); after one lone CR {with_cr:?} (lines {cr_lines:?}); one copy \
                 of the text {copy:?}"
            );
            // A few copies of the text per pass are acceptable (the document's own byte offsets cost
            // one each in this mode); a conversion from the start of the text for every tag range of
            // every line is not.
            assert!(
                with_cr < plain * 3 + copy * 6 + Duration::from_millis(5),
                "after one lone CR, the visible pass after a scroll took {with_cr:?} instead of \
                 {plain:?} (one copy of the text: {copy:?})"
            );
        }

        fn lone_cr_margin_progress() {
            // A 9 MB file (large.tex four times) with one lone CR near the top.
            let large = large_tex();
            let mut text = String::with_capacity(large.len() * 4 + 8);
            for _ in 0..4 {
                text.push_str(&large);
            }
            let at = text.match_indices('\n').nth(9).unwrap().0;
            text.insert_str(at, " x\ry");
            let (state, dir) = window("e1-7", &[("big.tex", &text)], base_config());
            drop(text);
            let editor = open(&state, &dir.join("big.tex"));
            common::pump_until(Duration::from_secs(300), || {
                editor.view().height() > 0 && editor.document().has_line_states()
            });
            let h = hl(&editor);
            let buffer = editor.buffer().clone();
            assert_ne!(
                buffer.line_count() as u32,
                editor.document().line_index().line_count(),
                "GTK counts the lone CR as a line break"
            );
            let copy = (0..5)
                .map(|_| {
                    let t = Instant::now();
                    let _ = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
                    t.elapsed()
                })
                .min()
                .unwrap();
            // The main loop runs for a while: the window should get tagged, and the background idle
            // should then stop.
            let settled = settle_tagging(&h, Duration::from_secs(20));
            let work = h.work_time();
            let all_tagged = || {
                h.window()
                    .is_some_and(|w| w.tagged.clone().all(|l| h.is_current(l)))
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            common::pump_until(Duration::from_secs(3), || {
                all_tagged() || Instant::now() >= deadline
            });
            let idle_work = h.work_time() - work;
            let window = h.window();
            let untagged = window.as_ref().map_or(0, |w| {
                w.tagged.clone().filter(|&l| !h.is_current(l)).count()
            });
            state.window.destroy();
            common::pump_for(Duration::from_millis(20));
            println!(
                "    9 MB file with one lone CR (one copy of the text: {copy:?}): window {window:?}, \
                 {untagged} lines untagged after 20 s, highlighter work in 2 more seconds {idle_work:?}"
            );
            assert!(
                settled.is_some() && untagged == 0,
                "the background idle tagged nothing in 20 s ({untagged} window lines untagged)"
            );
        }

        // ───────────── E1-9: changed word lists are not read again on a reload ─────────────

        fn word_list_reread_on_reload() {
            if !common::english_dictionary() {
                println!("SKIP: no en_US spelling dictionary installed");
                return;
            }
            let (state, dir) = window(
                "e1-9",
                &[("main.tex", "Qqwalpha and Qqwbeta here.\n")],
                base_config(),
            );
            let list = dir.join("words.txt");
            std::fs::write(&list, "Qqwalpha\n").unwrap();
            let mut config = (*state.config.get()).clone();
            config.spell.enabled = true;
            config.spell.language = "en_US".into();
            config.spell.word_lists = vec![list.clone()];
            state.set_config(Rc::new(config));
            let editor = block_on(state.open_file(&dir.join("main.tex"))).expect("open");
            let buffer = editor.buffer();
            buffer.place_cursor(&buffer.end_iter());
            let flagged = || {
                let mut words = spell::misspelled(&editor);
                words.sort();
                words
            };
            common::pump_until(TIMEOUT, || {
                spell::is_checking(&editor) && flagged() == ["Qqwbeta"]
            });
            // The user adds the word to the list (in Neovim), then changes a setting: the config is
            // reloaded.
            std::fs::write(&list, "Qqwalpha\nQqwbeta\n").unwrap();
            let mut config = (*state.config.get()).clone();
            config.editor.math_tint = config.editor.math_tint.wrapping_add(1) % 100;
            state.set_config(Rc::new(config));
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && !flagged().is_empty() {
                common::pump_for(Duration::from_millis(20));
            }
            let after_reload = flagged();
            // A second tab opened now reads the changed list.
            std::fs::write(dir.join("other.tex"), "Qqwbeta again.\n").unwrap();
            let other = block_on(state.open_file(&dir.join("other.tex"))).expect("open");
            other.buffer().place_cursor(&other.buffer().end_iter());
            common::pump_until(TIMEOUT, || spell::is_checking(&other));
            common::pump_for(Duration::from_millis(100));
            let in_other = spell::misspelled(&other);
            let in_first = flagged();
            state.window.destroy();
            common::pump_for(Duration::from_millis(20));
            println!(
                "    after the reload: {after_reload:?}; a tab opened later: {in_other:?}, the first \
                 tab then: {in_first:?}"
            );
            assert!(
                after_reload.is_empty(),
                "a word added to a word list is still flagged after a config reload: {after_reload:?}"
            );
            assert!(
                in_first.is_empty(),
                "two tabs disagree: the new tab accepts the word, the first still flags {in_first:?}"
            );
        }
    }
}
