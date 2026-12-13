//! WP3.2: the label tools (`labels.rs`) — undefined and unused names (following edits, saves
//! and files other programs change), find references, rename as reviewable hunks — and the
//! inline equation numbers (`editor/annotations.rs`), on the project fixture of
//! `tests/labels_common`.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_labels`.
//! `LEMMA_TEST_SNAPSHOTS=dir` saves `j-references`, `j-rename`, `j-unused` and
//! `j-problems-references` (each `-light.png` and `-dark.png`) there.

mod common;
mod labels_common {
    //! The project fixture of WP3.2's tests (`gtk_goto.rs`, `gtk_labels.rs`): a small LaTeX project
    //! with references of every kind, a chapter file, a bibliography, a local package, an image and
    //! a built `.aux`, plus planted errors (an undefined reference and citation, an unused label
    //! and entry).

    #![allow(dead_code)]

    use crate::common;
    use adw::prelude::*;
    use lemma_app::editor::{Editor, completion};
    use lemma_app::testmode;
    use lemma_app::window::WindowState;
    use lemma_app::workspace::{Workspace, normalize};
    use lemma_config::Config;
    use lemma_core::ProjectRoot;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::Duration;

    pub const TIMEOUT: Duration = Duration::from_secs(20);

    pub const MAIN: &str = "\\documentclass{article}\n\
    \\usepackage{amsmath,amsthm}\n\
    \\usepackage{mydefs}\n\
    \\newcommand{\\cF}{\\mathcal{F}}\n\
    \\DeclareMathOperator{\\Hom}{Hom}\n\
    \\newtheorem{theorem}{Theorem}[section]\n\
    \\addbibresource{refs.bib}\n\
    \\begin{document}\n\
    \\section{Intro}\\label{sec:intro}\n\
    See Theorem~\\ref{thm:main}, \\eqref{eq:one}, \\cref{sec:intro,eq:one} and \\crefrange{eq:one}{eq:two}.\n\
    Cite \\cite{knuth, missing} and \\ref{sec:ch}; also $\\eqref{eq:two}$.\n\
    \\begin{theorem}[Main]\\label{thm:main}\n\
    Statement $\\cF \\cong \\Hom(A,B)$ and \\mydef.\n\
    \\end{theorem}\n\
    \\begin{equation}\\label{eq:one}\n\
    a = b\n\
    \\end{equation}\n\
    \\begin{align}\n\
    c &= d \\label{eq:two}\n\
    \\end{align}\n\
    \\input{chapters/ch1}\n\
    \\includegraphics[width=2cm]{fig}\n\
    % \\ref{sec:commented}\n\
    \\ref{sec:undefined}\n\
    \\end{document}\n";

    pub const CHAPTER: &str = "\\section{Chapter}\\label{sec:ch}\n\
    Back to Theorem~\\ref{thm:main} and \\eqref{eq:one}.\n\
    \\label{unused:one}\n";

    pub const BIB: &str = "@book{knuth,\n\
      author = {Knuth, Donald E.},\n\
      title = {The \\TeX book},\n\
      year = {1984}\n\
    }\n\
    @article{spare, author = {Nobody}, title = {Unused}, year = {2000}}\n";

    pub const AUX: &str = "\\relax\n\
    \\newlabel{sec:intro}{{1}{1}}\n\
    \\newlabel{thm:main}{{1.1}{1}}\n\
    \\newlabel{eq:one}{{1}{1}}\n\
    \\newlabel{eq:two}{{2}{2}}\n\
    \\newlabel{sec:ch}{{2}{2}}\n";

    pub fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    pub struct Fixture {
        pub state: Rc<WindowState>,
        pub dir: PathBuf,
    }

    /// The project in a fresh directory and a window on it (Vim, spelling and builds on save off).
    pub fn fixture(name: &str) -> Fixture {
        fixture_with(name, |_| {})
    }

    pub fn fixture_with(name: &str, configure: impl FnOnce(&mut Config)) -> Fixture {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_cursor_blink(false);
            settings.set_gtk_enable_animations(false);
        }
        let dir = common::temp_dir(name);
        let files: &[(&str, &[u8])] = &[
            ("main.tex", MAIN.as_bytes()),
            ("chapters/ch1.tex", CHAPTER.as_bytes()),
            ("refs.bib", BIB.as_bytes()),
            ("main.aux", AUX.as_bytes()),
            ("mydefs.sty", b"\\newcommand{\\mydef}{x}\n"),
            ("fig.png", b"\x89PNG\r\n\x1a\nnot really"),
        ];
        for (file, bytes) in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let mut config = Config::default();
        config.build.on_save = false;
        config.editor.vim = false;
        config.spell.enabled = false;
        config.preview.delay_ms = 60;
        configure(&mut config);
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let state = WindowState::new(&common::application(), Rc::new(config), None, ws, true);
        state.window.set_default_size(1000, 700);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        Fixture { state, dir }
    }

    impl Fixture {
        /// Opens `file` in a tab, laid out and drawn.
        pub fn open(&self, file: &str) -> Rc<Editor> {
            let editor = block_on(self.state.open_file(&self.dir.join(file))).expect("open");
            let view = editor.view().clone();
            common::pump_until(TIMEOUT, || view.is_mapped() && view.height() > 0);
            assert!(block_on(testmode::wait_for_frames(&self.state.window, 1)));
            let doc = editor.document().clone();
            common::pump_until(TIMEOUT, || doc.has_line_states());
            editor
        }

        pub fn path(&self, file: &str) -> PathBuf {
            normalize(&self.dir.join(file))
        }

        /// Waits until the project index has the chapter, the bibliography and the `.aux` numbers,
        /// and the label checks ran on it.
        pub fn wait_index(&self) {
            completion::refresh_project(&self.state);
            let state = self.state.clone();
            let chapter = self.path("chapters/ch1.tex");
            common::pump_until(TIMEOUT, || {
                let index = state.workspace.index.borrow();
                !completion::project_busy(&state)
                    && index.files.keys().any(|p| normalize(p) == chapter)
                    && !index.bibs.is_empty()
                    && !index.aux.labels.is_empty()
            });
            lemma_app::labels::check_now(&self.state);
        }

        /// Waits for the checks that edits or saves scheduled.
        pub fn wait_checks(&self) {
            let state = self.state.clone();
            common::pump_until(TIMEOUT, || {
                !lemma_app::labels::check_pending(&state) && !completion::project_busy(&state)
            });
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.state.window.destroy();
            common::pump_for(Duration::from_millis(20));
        }
    }

    /// The byte offset of the first `needle` in `editor`'s text, plus `delta`.
    pub fn offset_of(editor: &Editor, needle: &str, delta: usize) -> usize {
        editor
            .document()
            .text()
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is in the text"))
            + delta
    }

    /// The byte offset of the first `needle` in `text`, plus `delta`.
    pub fn find(text: &str, needle: &str, delta: usize) -> usize {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is in the text"))
            + delta
    }

    /// The texts of every label inside `widget`, in order.
    pub fn texts(widget: &gtk::Widget) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            out.push(label.text().to_string());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            out.extend(texts(&c));
            child = c.next_sibling();
        }
        out
    }

    /// The texts of a widget, joined.
    pub fn text_of(widget: &gtk::Widget) -> String {
        texts(widget).join("\n")
    }

    /// A file's text on disk.
    pub fn disk(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// With `LEMMA_TEST_SNAPSHOTS=dir`: saves the window in light and dark as `dir/<name>-light.png`
    /// and `dir/<name>-dark.png`, after `show()` (called again for each, after the scheme changed)
    /// put up what to see.
    pub fn snapshots(f: &Fixture, name: &str, mut show: impl FnMut()) {
        let Ok(dir) = std::env::var("LEMMA_TEST_SNAPSHOTS") else {
            return;
        };
        for (scheme, suffix) in [
            (adw::ColorScheme::ForceLight, "light"),
            (adw::ColorScheme::ForceDark, "dark"),
        ] {
            adw::StyleManager::default().set_color_scheme(scheme);
            show();
            assert!(block_on(testmode::wait_for_frames(&f.state.window, 2)));
            let shot = Path::new(&dir).join(format!("{name}-{suffix}.png"));
            block_on(testmode::snapshot_next_frame(&f.state.window, &shot)).unwrap();
            println!("  saved {}", shot.display());
        }
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::Default);
    }

    /// A copy of `tests/fixtures/proj` (with its PDF and SyncTeX file) and a window on it, its PDF
    /// shown.
    pub fn proj_fixture(name: &str) -> Fixture {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_cursor_blink(false);
            settings.set_gtk_enable_animations(false);
        }
        let dir = common::temp_dir(name);
        copy_dir(&common::fixtures().join("proj"), &dir);
        let mut config = Config::default();
        config.build.on_save = false;
        config.editor.vim = false;
        config.spell.enabled = false;
        config.preview.delay_ms = 60;
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let state = WindowState::new(&common::application(), Rc::new(config), None, ws, true);
        state.window.set_default_size(1100, 760);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        Fixture { state, dir }
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
}

use adw::prelude::*;
use labels_common::{
    AUX, BIB, CHAPTER, Fixture, MAIN, TIMEOUT, block_on, disk, find, fixture, offset_of, snapshots,
};
use lemma_app::editor::{Editor, annotations, completion, goto};
use lemma_app::labels::{self, Finding, NameKind};
use lemma_app::review_ui::{self, Decision, GroupKind};
use lemma_app::workspace::normalize;
use lemma_core::{DiagSource, Origin, TextEdit};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let mut tests: Vec<common::Test> = vec![
        ("undefined_references_and_citations", undefined),
        (
            "undefined_follows_edits_saves_and_bibliographies",
            undefined_follows,
        ),
        (
            "undefined_shows_without_waiting_for_the_words",
            undefined_soon_after_typing,
        ),
        (
            "undefined_follows_files_changed_on_disk",
            undefined_follows_files_on_disk,
        ),
        (
            "undefined_checks_look_again_only_at_what_changed",
            undefined_checks_what_changed,
        ),
        (
            "undefined_references_wait_for_every_file_past_the_cap",
            undefined_past_the_cap,
        ),
        (
            "bibliographies_are_the_files_the_build_reads",
            bibliographies_as_the_build_reads_them,
        ),
        ("problems_page_references_section_and_fix", problems_page),
        (
            "problems_keep_the_lines_of_a_file_edited_before_its_tab",
            problems_of_a_file_opened_later,
        ),
        ("unused_labels_and_entries_on_demand", unused),
        ("find_references_lists_uses_across_the_project", references),
        ("find_references_of_a_citation_key", cite_references),
        (
            "rename_applies_reviewable_hunks_and_reject_restores",
            rename,
        ),
        ("rename_per_hunk_and_unsaved_documents", rename_per_hunk),
        ("rename_popover_checks_the_name", rename_popover),
        ("popovers_go_with_their_tab", popovers_close_with_tab),
        (
            "equation_numbers_from_aux_and_following_edits",
            equation_numbers,
        ),
        (
            "equation_numbers_go_on_the_lines_gtk_breaks",
            equation_numbers_on_gtk_lines,
        ),
    ];
    tests.extend_from_slice(goto_tests::TESTS);
    if std::env::args().any(|a| a == "--ignored") {
        tests.push(("perf_equation_numbers_large_tex", perf_equation_numbers));
        tests.push(("perf_undefined_check_big_project", perf_check_big_project));
        tests.push(("perf_equation_numbers_follow_lines", perf_numbers_follow));
        tests.push((
            "perf_undefined_references_many_files",
            perf_undefined_many_files,
        ));
    }
    common::run(&tests)
}

fn names(findings: &[Finding]) -> Vec<(String, u32, NameKind)> {
    findings
        .iter()
        .map(|f| (f.name.clone(), f.line, f.kind))
        .collect()
}

/// Inserts `text` before the first `needle` of `editor`'s text.
fn insert_before(editor: &Editor, needle: &str, text: &str) {
    let buffer = editor.buffer();
    let mut at = editor.iter_near(offset_of(editor, needle, 0)).unwrap();
    buffer.insert(&mut at, text);
}

// ----- undefined and unused -----

fn undefined() {
    let f = fixture("labels-undefined");
    let editor = f.open("main.tex");
    f.wait_index();
    // The planted errors: an undefined reference and an unknown citation key; the commented
    // reference does not count.
    assert!(labels::cites_checked(&f.state));
    assert_eq!(
        names(&labels::undefined(&f.state)),
        vec![
            ("missing".to_owned(), 10, NameKind::Cite),
            ("sec:undefined".to_owned(), 23, NameKind::Label),
        ]
    );
    // Underlined exactly, in the editor.
    let text = editor.document().text();
    let mut underlined = labels::underlined(&editor);
    underlined.sort_by_key(|r| r.start);
    let missing = find(&text, "missing}", 0);
    let undefined = find(&text, "sec:undefined", 0);
    assert_eq!(
        underlined,
        vec![
            missing..missing + "missing".len(),
            undefined..undefined + "sec:undefined".len()
        ]
    );
    // Problems with source Labels, 1-based lines.
    let problems = labels::published(&f.state);
    assert!(problems.iter().all(|p| p.source == DiagSource::Labels));
    assert!(problems.iter().all(|p| p.path == f.path("main.tex")));
    assert_eq!(
        problems
            .iter()
            .map(|p| (p.line, p.message.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (Some(11), "Undefined citation ‘missing’"),
            (Some(24), "Undefined reference ‘sec:undefined’"),
        ]
    );
}

fn undefined_follows() {
    let f = fixture("labels-undefined-follows");
    let editor = f.open("main.tex");
    f.wait_index();
    // Defining the label: once the project index caught up, it is no longer undefined.
    insert_before(
        &editor,
        "\\end{document}",
        "\\section{Late}\\label{sec:undefined}\n",
    );
    f.wait_checks();
    assert_eq!(
        names(&labels::undefined(&f.state)),
        vec![("missing".to_owned(), 10, NameKind::Cite)]
    );
    let text = editor.document().text();
    let missing = find(&text, "missing}", 0);
    assert_eq!(
        labels::underlined(&editor),
        vec![missing..missing + "missing".len()]
    );
    // A new reference to nothing is found too.
    insert_before(
        &editor,
        "\\end{document}",
        "See \\cref{sec:intro, sec:nowhere}.\n",
    );
    f.wait_checks();
    let found = names(&labels::undefined(&f.state));
    assert!(
        found
            .iter()
            .any(|(n, _, k)| n == "sec:nowhere" && *k == NameKind::Label),
        "{found:?}"
    );
    let text = editor.document().text();
    let nowhere = find(&text, "sec:nowhere", 0);
    assert!(labels::underlined(&editor).contains(&(nowhere..nowhere + "sec:nowhere".len())));
    // The bibliography gains the key and is saved in Lemma: the citation is defined.
    let bib = f.open("refs.bib");
    let bib_buffer = bib.buffer();
    let mut end = bib_buffer.end_iter();
    bib_buffer.insert(&mut end, "@misc{missing, title = {Found}}\n");
    block_on(bib.document().save()).unwrap();
    common::pump_until(TIMEOUT, || {
        !labels::check_pending(&f.state)
            && !labels::undefined(&f.state)
                .iter()
                .any(|f| f.name == "missing")
    });
    // A bibliography that cannot be read: citations are not checked at all.
    f.state.workspace.index.borrow_mut().bibs.clear();
    labels::check_now(&f.state);
    assert!(!labels::cites_checked(&f.state));
    assert!(
        labels::undefined(&f.state)
            .iter()
            .all(|f| f.kind == NameKind::Label)
    );
}

/// The checks wait for the project index only, not for the project's words (rebuilt 1.5 s after
/// the index changed): a reference to nothing is underlined about half a second after typing
/// stops, while the words still wait.
fn undefined_soon_after_typing() {
    let f = fixture("labels-undefined-soon");
    let editor = f.open("main.tex");
    f.wait_index();
    f.wait_checks();
    let before = labels::checks_done(&f.state);
    insert_before(&editor, "\\end{document}", "See \\ref{nope}.\n");
    let typed = Instant::now();
    common::pump_until(TIMEOUT, || {
        labels::undefined(&f.state)
            .iter()
            .any(|finding| finding.name == "nope")
    });
    let elapsed = typed.elapsed();
    let feed = completion::project_feed_state(&f.state);
    println!("    undefined after {elapsed:?} ({feed})");
    assert!(labels::checks_done(&f.state) > before);
    assert!(
        feed.contains("words timer true"),
        "the check waited for the words: {feed}"
    );
    let text = editor.document().text();
    let nope = find(&text, "nope}", 0);
    assert!(labels::underlined(&editor).contains(&(nope..nope + "nope".len())));
    if !cfg!(debug_assertions) {
        assert!(elapsed < Duration::from_millis(1200), "{elapsed:?}");
    }
}

/// The proposals after `before`, typed on a line of its own before `\end{document}` (then
/// removed again).
fn proposals_after(f: &Fixture, editor: &Editor, before: &str) -> Vec<String> {
    let line = format!("{before}\n");
    insert_before(editor, "\\end{document}", &line);
    let buffer = editor.buffer();
    let at = offset_of(editor, &line, before.len());
    buffer.place_cursor(&editor.iter_near(at).unwrap());
    // (The scanner's contexts follow the edit.)
    common::pump_for(Duration::from_millis(5));
    let labels = completion::items_at_cursor(&f.state, editor)
        .into_iter()
        .map(|item| item.label)
        .collect();
    let start = offset_of(editor, &line, 0);
    let mut a = editor.iter_near(start).unwrap();
    let mut b = editor.iter_near(start + line.len()).unwrap();
    buffer.delete(&mut a, &mut b);
    labels
}

/// Other programs change the files the project index read from disk, without a build or an
/// edit in Lemma: the chapter (not open) gains the label that was undefined, the bibliography
/// the missing key (as a reference manager exports it), a file an `\input` named before it
/// existed is written, and a deleted chapter takes its labels along. The checks, the Problems
/// page and completion follow.
fn undefined_follows_files_on_disk() {
    let f = fixture("labels-undefined-disk");
    let editor = f.open("main.tex");
    f.wait_index();
    assert_eq!(
        names(&labels::undefined(&f.state)),
        vec![
            ("missing".to_owned(), 10, NameKind::Cite),
            ("sec:undefined".to_owned(), 23, NameKind::Label),
        ]
    );
    std::fs::write(
        f.path("chapters/ch1.tex"),
        format!("{CHAPTER}\\section{{Late}}\\label{{sec:undefined}}\n"),
    )
    .unwrap();
    std::fs::write(
        f.path("refs.bib"),
        format!("{BIB}@misc{{missing, title = {{Found}}, year = {{2026}}}}\n"),
    )
    .unwrap();
    common::pump_until(TIMEOUT, || labels::undefined(&f.state).is_empty());
    assert!(labels::cites_checked(&f.state));
    assert!(labels::published(&f.state).is_empty());
    assert!(proposals_after(&f, &editor, "\\cite{").contains(&"missing".to_owned()));
    assert!(proposals_after(&f, &editor, "\\ref{").contains(&"sec:undefined".to_owned()));
    // An `\input` of a file that does not exist yet, then the file.
    insert_before(
        &editor,
        "\\end{document}",
        "\\input{chapters/ch2}\nSee \\ref{sec:two}.\n",
    );
    common::pump_until(TIMEOUT, || {
        labels::undefined(&f.state)
            .iter()
            .any(|finding| finding.name == "sec:two")
    });
    std::fs::write(
        f.path("chapters/ch2.tex"),
        "\\section{Two}\\label{sec:two}\n",
    )
    .unwrap();
    common::pump_until(TIMEOUT, || labels::undefined(&f.state).is_empty());
    // The chapter deleted: what only it defined is undefined again (`sec:ch` stays defined by
    // the `.aux`).
    std::fs::remove_file(f.path("chapters/ch1.tex")).unwrap();
    common::pump_until(TIMEOUT, || {
        names(&labels::undefined(&f.state))
            == vec![("sec:undefined".to_owned(), 23, NameKind::Label)]
    });
    let chapter = f.path("chapters/ch1.tex");
    assert!(
        !f.state
            .workspace
            .index
            .borrow()
            .files
            .keys()
            .any(|p| normalize(p) == chapter)
    );
    // The bibliography, open in a tab, deleted by another program and saved again from its
    // tab: Lemma's own write, yet the index reads it again, as it could not before.
    let bib = block_on(f.state.open_file(&f.path("refs.bib"))).expect("open");
    std::fs::remove_file(f.path("refs.bib")).unwrap();
    common::pump_until(TIMEOUT, || !labels::cites_checked(&f.state));
    block_on(bib.document().save()).unwrap();
    common::pump_until(TIMEOUT, || labels::cites_checked(&f.state));
}

/// biblatex's `\addbibresource` names its file in full: biber (its default backend) reads
/// `\addbibresource{refs}` from a file named `refs`, and stops with "Cannot find 'refs'!" when
/// there is only `refs.bib`; BibTeX's `\bibliography{refs}` reads `refs.bib`. Completion and the
/// citation checks read the file the build reads: `refs.bib` is not taken for
/// `\addbibresource{refs}` (which would hide the mistake: its keys completed, its citations
/// found), and a file named `refs` is read (and followed when another program changes it).
fn bibliographies_as_the_build_reads_them() {
    let f = fixture("labels-bib-names");
    let editor = f.open("main.tex");
    f.wait_index();
    assert!(labels::cites_checked(&f.state));
    let replace = |old: &str, new: &str| {
        let at = offset_of(&editor, old, 0);
        editor
            .document()
            .apply_edits(
                &[TextEdit {
                    range: at..at + old.len(),
                    text: new.to_owned(),
                }],
                Origin::User,
            )
            .unwrap();
    };
    let read = |file: &str| {
        let path = f.path(file);
        f.state.workspace.index.borrow().bibs.contains_key(&path)
    };
    let settled = || {
        completion::refresh_project(&f.state);
        f.wait_checks();
    };
    // biber reads `refs`, which does not exist: no citation is checked, none completes.
    replace("\\addbibresource{refs.bib}", "\\addbibresource{refs}");
    settled();
    common::pump_until(TIMEOUT, || !read("refs.bib"));
    labels::check_now(&f.state);
    assert!(!labels::cites_checked(&f.state));
    assert!(
        labels::undefined(&f.state)
            .iter()
            .all(|finding| finding.kind == NameKind::Label)
    );
    assert!(!proposals_after(&f, &editor, "\\cite{").contains(&"knuth".to_owned()));
    // A file named `refs`: read, and its changes followed.
    std::fs::write(f.path("refs"), BIB).unwrap();
    common::pump_until(TIMEOUT, || read("refs") && labels::cites_checked(&f.state));
    assert!(proposals_after(&f, &editor, "\\cite{").contains(&"knuth".to_owned()));
    assert!(
        labels::undefined(&f.state)
            .iter()
            .any(|finding| finding.name == "missing")
    );
    std::fs::write(
        f.path("refs"),
        format!("{BIB}@misc{{missing, title = {{Found}}, year = {{2026}}}}\n"),
    )
    .unwrap();
    common::pump_until(TIMEOUT, || {
        !labels::undefined(&f.state)
            .iter()
            .any(|finding| finding.name == "missing")
    });
    // BibTeX adds `.bib`: `\bibliography{refs}` reads `refs.bib`.
    replace("\\addbibresource{refs}", "\\bibliography{refs}");
    settled();
    common::pump_until(TIMEOUT, || read("refs.bib") && !read("refs"));
    labels::check_now(&f.state);
    assert!(labels::cites_checked(&f.state));
    assert!(
        labels::undefined(&f.state)
            .iter()
            .any(|finding| finding.name == "missing")
    );
}

/// A check looks again only at what the project index replaced since the last one: after prose
/// typed (the index keeps the file's entry) at nothing, after a reference added at its file,
/// after a label added at its file and at the files that refer to it.
fn undefined_checks_what_changed() {
    let f = fixture("labels-undefined-incremental");
    let editor = f.open("main.tex");
    let chapter = f.open("chapters/ch1.tex");
    f.wait_index();
    f.wait_checks();
    let state = f.state.clone();
    // Waits for the check an edit scheduled: (checks skipped, files looked at) since `before`.
    let after = |before: (u64, u64)| {
        let checks = labels::checks_done(&state);
        common::pump_until(TIMEOUT, || labels::checks_done(&state) > checks);
        f.wait_checks();
        (
            labels::checks_skipped(&state) - before.0,
            labels::files_checked(&state) - before.1,
        )
    };
    let counts = || {
        (
            labels::checks_skipped(&state),
            labels::files_checked(&state),
        )
    };
    let before = counts();
    insert_before(&editor, "Statement $", "A claim. ");
    assert_eq!(after(before), (1, 0), "prose typed");
    let before = counts();
    let end = chapter.document().text().len();
    chapter
        .buffer()
        .insert(&mut chapter.iter_near(end).unwrap(), "\\ref{sec:later}\n");
    assert_eq!(after(before), (0, 1), "a reference");
    assert!(
        labels::undefined(&f.state)
            .iter()
            .any(|u| u.name == "sec:later")
    );
    let before = counts();
    insert_before(
        &editor,
        "\\end{document}",
        "\\section{Later}\\label{sec:later}\n",
    );
    assert_eq!(
        after(before),
        (0, 2),
        "a label, and the file referring to it"
    );
    assert_eq!(
        names(&labels::undefined(&f.state)),
        vec![
            ("missing".to_owned(), 10, NameKind::Cite),
            ("sec:undefined".to_owned(), 23, NameKind::Label),
        ]
    );
}

/// A project that includes more files than a window reads from disk (`completion::
/// MAX_DISK_FILES`): a reference to a label in a file past the cap would look undefined, so
/// no reference is checked (citations still are) until the project fits again.
fn undefined_past_the_cap() {
    let f = fixture("labels-undefined-cap");
    std::fs::remove_file(f.dir.join("main.aux")).unwrap();
    let chapters = completion::MAX_DISK_FILES + 5;
    std::fs::create_dir_all(f.dir.join("c")).unwrap();
    let mut main =
        String::from("\\documentclass{book}\n\\addbibresource{refs.bib}\n\\begin{document}\n");
    for i in 0..chapters {
        main += &format!("\\input{{c/c{i:03}}}\n");
        // Each chapter refers to the next one (the last one to one that stays below).
        let next = if i + 1 < chapters { i + 1 } else { 20 };
        let text = format!("\\chapter{{C{i}}}\\label{{ch:{i}}}\nSee \\ref{{ch:{next}}}.\n");
        std::fs::write(f.dir.join(format!("c/c{i:03}.tex")), text).unwrap();
    }
    main += "\\ref{nowhere} \\cite{knuth, missing}\n\\end{document}\n";
    std::fs::write(f.dir.join("main.tex"), &main).unwrap();
    let last = u32::try_from(3 + chapters).unwrap();
    let editor = f.open("main.tex");
    completion::refresh_project(&f.state);
    let state = f.state.clone();
    common::pump_until(Duration::from_secs(120), || {
        !completion::project_busy(&state)
            && state.workspace.index.borrow().files.len() > completion::MAX_DISK_FILES
    });
    labels::check_now(&f.state);
    assert!(completion::index_capped(&f.state));
    assert!(!labels::labels_checked(&f.state) && labels::cites_checked(&f.state));
    assert_eq!(
        names(&labels::undefined(&f.state)),
        vec![("missing".to_owned(), last, NameKind::Cite)]
    );
    // Ten chapters fewer: they leave the index, the five past the cap are read, and the
    // references are checked again.
    let start = offset_of(&editor, "\\input{c/c000}", 0);
    let end = offset_of(&editor, "\\input{c/c010}", 0);
    editor.buffer().delete(
        &mut editor.iter_near(start).unwrap(),
        &mut editor.iter_near(end).unwrap(),
    );
    common::pump_until(Duration::from_secs(120), || {
        let index = state.workspace.index.borrow();
        !completion::project_busy(&state)
            && index.find_label("ch:304").is_some()
            && index.find_label("ch:0").is_none()
    });
    f.wait_checks();
    assert!(!completion::index_capped(&f.state));
    assert!(labels::labels_checked(&f.state));
    assert_eq!(
        names(&labels::undefined(&f.state)),
        vec![
            ("missing".to_owned(), last - 10, NameKind::Cite),
            ("nowhere".to_owned(), last - 10, NameKind::Label),
        ]
    );
}

/// A chapter's undefined reference, published while the chapter was neither open nor in the
/// workspace, keeps its line on the Problems page when the chapter is edited without a tab (as
/// an agent's edit loads it) and then opened: the edit leaves the finding as it was, so the
/// check does not publish it again, and the tab's panel had no lines to follow it with.
fn problems_of_a_file_opened_later() {
    let f = fixture("labels-problems-later");
    let chapter = f.path("chapters/ch1.tex");
    std::fs::write(&chapter, format!("{CHAPTER}See \\ref{{sec:nowhere}}.\n")).unwrap();
    let _main = f.open("main.tex");
    f.wait_index();
    f.wait_checks();
    let panel = f.state.build.get().unwrap().diagnostics();
    let line = || {
        panel
            .findings(DiagSource::Labels)
            .iter()
            .find(|x| x.problem.message.contains("sec:nowhere"))
            .map(|x| x.problem.line)
    };
    assert_eq!(line(), Some(Some(4)));
    let doc = block_on(f.state.workspace.get_or_load(&chapter)).expect("the chapter");
    let end = doc.text().len();
    doc.apply_edits(
        &[TextEdit::insert(end, "% a note\n")],
        Origin::Agent { call: 1 },
    )
    .expect("valid edit");
    f.wait_checks();
    let _chapter = f.open("chapters/ch1.tex");
    f.wait_checks();
    assert_eq!(
        line(),
        Some(Some(4)),
        "the finding's line once the tab is open"
    );
}

fn problems_page() {
    let f = fixture("labels-problems-page");
    let editor = f.open("main.tex");
    f.wait_index();
    let panel = f.state.build.get().unwrap().diagnostics();
    // The References section of the Problems page, with the names' columns.
    let findings = panel.findings(DiagSource::Labels);
    assert_eq!(
        findings
            .iter()
            .map(|f| (f.problem.line, f.problem.message.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (Some(11), "Undefined citation ‘missing’"),
            (Some(24), "Undefined reference ‘sec:undefined’"),
        ]
    );
    assert_eq!(findings[1].columns, Some(5..18));
    assert!(panel.shows_filter_bar());
    // WP3.10: in the sidebar's width every filter keeps its whole label (equal widths cut
    // "References" to "Refe…" next to All, Build and Lint).
    f.state.sidebar.split.set_show_sidebar(true);
    f.state.sidebar.show_page(lemma_app::window::PAGE_PROBLEMS);
    let filter_labels = || {
        let mut labels = Vec::new();
        let mut stack = vec![f.state.sidebar.problems.clone().upcast::<gtk::Widget>()];
        let mut in_group = Vec::new();
        while let Some(w) = stack.pop() {
            let mut child = w.first_child();
            while let Some(c) = child {
                child = c.next_sibling();
                stack.push(c);
            }
            if w.is::<adw::ToggleGroup>() {
                in_group.push(w);
            }
        }
        for group in in_group {
            let mut stack = vec![group];
            while let Some(w) = stack.pop() {
                let mut child = w.first_child();
                while let Some(c) = child {
                    child = c.next_sibling();
                    stack.push(c);
                }
                if let Ok(label) = w.downcast::<gtk::Label>() {
                    labels.push(label);
                }
            }
        }
        labels
    };
    common::pump_until(TIMEOUT, || {
        filter_labels()
            .iter()
            .any(|l| l.label() == "References" && l.is_mapped())
    });
    assert!(block_on(lemma_app::testmode::wait_for_frames(
        &f.state.window,
        1
    )));
    for label in filter_labels() {
        assert!(
            !label.layout().is_ellipsized(),
            "the filter {:?} is cut to {} px",
            label.label(),
            label.width()
        );
    }
    snapshots(&f, "j-problems-references", || {
        f.state.sidebar.show_page(lemma_app::window::PAGE_PROBLEMS);
    });
    // A typo: its row offers the label of the closest name, applied as a change to review.
    insert_before(&editor, "\\end{document}", "See \\eqref{eq:onee}.\n");
    f.wait_checks();
    let findings = panel.findings(DiagSource::Labels);
    let typo = findings
        .iter()
        .position(|f| f.problem.message.contains("eq:onee"))
        .expect("the typo is a problem");
    let actions = panel.finding_actions(DiagSource::Labels, typo);
    let labels: Vec<&str> = actions.iter().map(|a| a.label.as_str()).collect();
    assert_eq!(labels, ["Use ‘eq:one’", "Unused Labels and Entries…"]);
    panel.run_finding_action(DiagSource::Labels, typo, 0);
    let main = editor.document().clone();
    common::pump_until(TIMEOUT, || main.text().contains("See \\eqref{eq:one}."));
    review_ui::recompute_if_stale(&main);
    let summary = review_ui::review_summary(&f.state);
    assert_eq!(summary.hunks, 1);
    assert_eq!(summary.groups[0].label, "Fix eq:onee → eq:one");
    f.wait_checks();
    assert!(
        !panel
            .findings(DiagSource::Labels)
            .iter()
            .any(|f| f.problem.message.contains("eq:onee"))
    );
    // A name with nothing close: only the list of unused names.
    let undefined = panel
        .findings(DiagSource::Labels)
        .iter()
        .position(|f| f.problem.message.contains("sec:undefined"))
        .unwrap();
    let actions = panel.finding_actions(DiagSource::Labels, undefined);
    assert_eq!(actions.len(), 1);
    panel.run_finding_action(DiagSource::Labels, undefined, 0);
    common::pump_until(TIMEOUT, || labels::unused_dialog(&f.state).is_some());
    labels::close_unused(&f.state);
    // Everything fixed: the section goes.
    insert_before(&editor, "\\end{document}", "\\label{sec:undefined}\n");
    let bib = f.open("refs.bib");
    let bib_buffer = bib.buffer();
    let mut end = bib_buffer.end_iter();
    bib_buffer.insert(&mut end, "@misc{missing, title = {Found}}\n");
    block_on(bib.document().save()).unwrap();
    common::pump_until(TIMEOUT, || {
        !labels::check_pending(&f.state) && panel.findings(DiagSource::Labels).is_empty()
    });
}

fn unused() {
    let f = fixture("labels-unused");
    let editor = f.open("main.tex");
    f.wait_index();
    let found = block_on(labels::unused(&f.state));
    assert_eq!(
        found
            .iter()
            .map(|f| (f.name.as_str(), f.kind))
            .collect::<Vec<_>>(),
        vec![("unused:one", NameKind::Label), ("spare", NameKind::Cite)]
    );
    assert_eq!(normalize(&found[0].path), f.path("chapters/ch1.tex"));
    assert_eq!(found[0].line, 2);
    assert_eq!(normalize(&found[1].path), f.path("refs.bib"));
    // Never underlined.
    let text = editor.document().text();
    assert!(
        labels::underlined(&editor)
            .iter()
            .all(|r| &text[r.clone()] != "spare")
    );
    // Listed on demand (`win.unused-labels`); choosing a row goes there.
    WidgetExt::activate_action(&f.state.window, "win.unused-labels", None).unwrap();
    common::pump_until(TIMEOUT, || labels::unused_dialog(&f.state).is_some());
    assert_eq!(labels::unused_rows(&f.state), found);
    snapshots(&f, "j-unused", || {
        labels::close_unused(&f.state);
        labels::show_unused(&f.state);
        common::pump_until(TIMEOUT, || labels::unused_dialog(&f.state).is_some());
    });
    assert!(labels::activate_unused(&f.state, 0));
    let chapter = f.path("chapters/ch1.tex");
    common::pump_until(TIMEOUT, || {
        f.state
            .active_editor()
            .is_some_and(|e| normalize(e.document().path()) == chapter)
    });
    common::pump_until(TIMEOUT, || labels::unused_dialog(&f.state).is_none());
    let active = f.state.active_editor().unwrap();
    assert_eq!(
        active.cursor_offset(),
        offset_of(&active, "\\label{unused:one}", 0)
    );
    // `\nocite{*}` uses every entry.
    f.state.select_editor(&editor);
    insert_before(&editor, "\\end{document}", "\\nocite{*}\n");
    let found = block_on(labels::unused(&f.state));
    assert!(found.iter().all(|f| f.kind == NameKind::Label), "{found:?}");
}

// ----- find references -----

fn references() {
    let f = fixture("labels-references");
    let editor = f.open("main.tex");
    f.wait_index();
    // On the label itself.
    editor.place_cursor_at(offset_of(&editor, "\\label{eq:one}", 9));
    labels::find_references(&f.state);
    common::pump_until(TIMEOUT, || labels::references_popover(&f.state).is_some());
    let rows = labels::reference_rows(&f.state);
    let main = f.path("main.tex");
    let chapter = f.path("chapters/ch1.tex");
    let listed: Vec<(bool, u32, bool)> = rows
        .iter()
        .map(|r| (normalize(&r.path) == main, r.line, r.definition))
        .collect();
    assert_eq!(
        listed,
        vec![
            (true, 9, false),
            (true, 9, false),
            (true, 9, false),
            (true, 14, true),
            (false, 1, false),
        ],
        "the active file first, each by position"
    );
    assert_eq!(normalize(&rows[4].path), chapter);
    assert_eq!(
        rows[4].text,
        "Back to Theorem~\\ref{thm:main} and \\eqref{eq:one}."
    );
    let popover = labels::references_popover(&f.state).unwrap();
    assert!(popover.is_visible());
    assert!(popover.has_css_class("lemma-references"));
    snapshots(&f, "j-references", || {
        labels::close_references(&f.state);
        editor.place_cursor_at(offset_of(&editor, "\\label{eq:one}", 9));
        labels::find_references(&f.state);
        common::pump_until(TIMEOUT, || labels::references_popover(&f.state).is_some());
    });
    // The chapter's use: it opens there; Back returns.
    let from = editor.cursor_offset();
    assert!(labels::activate_reference(&f.state, 4));
    assert!(labels::references_popover(&f.state).is_none());
    common::pump_until(TIMEOUT, || {
        f.state
            .active_editor()
            .is_some_and(|e| normalize(e.document().path()) == chapter)
    });
    let active = f.state.active_editor().unwrap();
    assert_eq!(
        active.cursor_offset(),
        offset_of(&active, "{eq:one}", 1),
        "at the name"
    );
    assert!(goto::back(&f.state));
    common::pump_until(TIMEOUT, || {
        f.state
            .active_editor()
            .is_some_and(|e| Rc::ptr_eq(&e, &editor) && e.cursor_offset() == from)
    });
    // From a reference (the cursor right after the name works too).
    editor.place_cursor_at(offset_of(&editor, "\\ref{thm:main}", 13));
    labels::find_references(&f.state);
    common::pump_until(TIMEOUT, || labels::references_popover(&f.state).is_some());
    assert_eq!(labels::reference_rows(&f.state).len(), 3);
    labels::close_references(&f.state);
    assert!(labels::references_popover(&f.state).is_none());
    // Nothing at the cursor: no list.
    editor.place_cursor_at(offset_of(&editor, "Statement", 2));
    labels::find_references(&f.state);
    common::pump_for(Duration::from_millis(200));
    assert!(labels::references_popover(&f.state).is_none());
}

fn cite_references() {
    let f = fixture("labels-cite-references");
    let editor = f.open("main.tex");
    f.wait_index();
    editor.place_cursor_at(offset_of(&editor, "{knuth,", 2));
    WidgetExt::activate_action(&f.state.window, "win.find-references", None).unwrap();
    common::pump_until(TIMEOUT, || labels::references_popover(&f.state).is_some());
    let rows = labels::reference_rows(&f.state);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(!rows[0].definition);
    assert_eq!(rows[0].line, 10);
    assert!(rows[1].definition, "the entry");
    assert_eq!(normalize(&rows[1].path), f.path("refs.bib"));
    assert_eq!(rows[1].text, "@book{knuth,");
}

// ----- rename -----

fn rename() {
    let f = fixture("labels-rename");
    let editor = f.open("main.tex");
    f.wait_index();
    let main = editor.document().clone();
    let chapter = f.path("chapters/ch1.tex");
    let outcome = block_on(labels::rename(&f.state, "thm:main", "thm:central")).unwrap();
    assert_eq!(outcome.places, 3);
    assert_eq!(outcome.files, 2);
    let renamed_main = MAIN.replace("thm:main", "thm:central");
    let renamed_chapter = CHAPTER.replace("thm:main", "thm:central");
    assert_eq!(main.text(), renamed_main);
    let chapter_doc = f
        .state
        .workspace
        .get(&chapter)
        .expect("the chapter is loaded");
    assert!(
        !chapter_doc.is_open(),
        "the chapter was not opened in a tab"
    );
    assert_eq!(chapter_doc.text(), renamed_chapter);
    // Saved (both files had no unsaved changes).
    common::pump_until(TIMEOUT, || {
        disk(&f.path("main.tex")) == renamed_main && disk(&chapter) == renamed_chapter
    });
    // Reviewable hunks in both files, one named group; the banner names it.
    review_ui::recompute_if_stale(&main);
    review_ui::recompute_if_stale(&chapter_doc);
    assert_eq!(review_ui::hunk_count(&main), 2);
    assert_eq!(review_ui::hunk_count(&chapter_doc), 1);
    let summary = review_ui::review_summary(&f.state);
    assert_eq!(summary.groups.len(), 1);
    assert_eq!(summary.groups[0].kind, GroupKind::Turn(outcome.turn));
    assert_eq!(summary.groups[0].label, "Rename thm:main → thm:central");
    if let Some(review) = f.state.review.get() {
        review.refresh();
    }
    let banner = f.state.banner.title();
    assert!(banner.contains("Rename thm:main → thm:central"), "{banner}");
    // The project index follows (the chapter is indexed again from what was saved): nothing
    // new is undefined.
    f.wait_checks();
    labels::check_now(&f.state);
    let undefined: Vec<String> = labels::undefined(&f.state)
        .into_iter()
        .map(|f| f.name)
        .collect();
    assert_eq!(undefined, ["missing", "sec:undefined"]);
    // Reject restores everything, in the buffers and on disk.
    let decided = review_ui::decide_turn(&f.state, outcome.turn, Decision::Reject);
    assert_eq!(decided.decided, 3);
    assert_eq!(main.text(), MAIN);
    assert_eq!(chapter_doc.text(), CHAPTER);
    common::pump_until(TIMEOUT, || {
        disk(&f.path("main.tex")) == MAIN && disk(&chapter) == CHAPTER
    });
    assert_eq!(review_ui::review_summary(&f.state).hunks, 0);
    // Refused names change nothing.
    for new in ["eq:one", "has space", "a,b", "thm:main", ""] {
        assert!(
            block_on(labels::rename(&f.state, "thm:main", new)).is_err(),
            "{new:?}"
        );
    }
    assert_eq!(main.text(), MAIN);
}

fn rename_per_hunk() {
    let f = fixture("labels-rename-hunks");
    let editor = f.open("main.tex");
    f.wait_index();
    let main = editor.document().clone();
    let chapter = f.path("chapters/ch1.tex");
    // main.tex has unsaved changes: they stay unsaved; the chapter is saved.
    let buffer = editor.buffer();
    buffer.insert(&mut buffer.start_iter(), "% unsaved\n");
    assert!(main.is_dirty());
    let outcome = block_on(labels::rename(&f.state, "eq:one", "eq:first")).unwrap();
    assert_eq!((outcome.places, outcome.files), (5, 2));
    assert!(main.is_dirty(), "unsaved changes stay unsaved");
    assert_eq!(disk(&f.path("main.tex")), MAIN, "not saved");
    common::pump_until(TIMEOUT, || {
        disk(&chapter) == CHAPTER.replace("eq:one", "eq:first")
    });
    // Accept main.tex's hunks, reject the chapter's: each file decides on its own.
    let chapter_doc = f.state.workspace.get(&chapter).unwrap();
    review_ui::recompute_if_stale(&main);
    review_ui::recompute_if_stale(&chapter_doc);
    review_ui::decide_document(&f.state, &main, Decision::Accept);
    review_ui::decide_document(&f.state, &chapter_doc, Decision::Reject);
    assert_eq!(
        main.text(),
        format!("% unsaved\n{}", MAIN.replace("eq:one", "eq:first"))
    );
    assert_eq!(chapter_doc.text(), CHAPTER);
    common::pump_until(TIMEOUT, || disk(&chapter) == CHAPTER);
    assert_eq!(review_ui::review_summary(&f.state).hunks, 0);
}

fn rename_popover() {
    let f = fixture("labels-rename-popover");
    let editor = f.open("main.tex");
    f.wait_index();
    // F2 on a reference: the popover asks for the new name, the part after the prefix
    // selected.
    editor.place_cursor_at(offset_of(&editor, "\\eqref{eq:one}", 9));
    WidgetExt::activate_action(&f.state.window, "win.rename-label", None).unwrap();
    common::pump_until(TIMEOUT, || labels::rename_popover(&f.state).is_some());
    let entry = labels::rename_entry(&f.state).unwrap();
    assert_eq!(entry.text(), "eq:one");
    assert_eq!(entry.selection_bounds(), Some((3, 6)));
    common::pump_until(TIMEOUT, || {
        labels::rename_status(&f.state).as_deref() == Some("5 places in 2 files")
    });
    snapshots(&f, "j-rename", || {
        labels::close_rename(&f.state);
        editor.place_cursor_at(offset_of(&editor, "\\eqref{eq:one}", 9));
        labels::rename_label(&f.state);
        common::pump_until(TIMEOUT, || {
            labels::rename_status(&f.state).as_deref() == Some("5 places in 2 files")
        });
    });
    let entry = labels::rename_entry(&f.state).unwrap();
    // Names that cannot be used are explained and refused.
    entry.set_text("eq:two");
    let status = labels::rename_status(&f.state).unwrap();
    assert!(status.contains("already a label"), "{status}");
    assert!(entry.has_css_class("error"));
    assert!(!labels::submit_rename(&f.state, "eq:two"));
    assert!(labels::rename_popover(&f.state).is_some());
    entry.set_text("eq one");
    assert_eq!(
        labels::rename_status(&f.state).as_deref(),
        Some("A label cannot contain spaces")
    );
    entry.set_text("eq:first");
    assert_eq!(
        labels::rename_status(&f.state).as_deref(),
        Some("5 places in 2 files")
    );
    assert!(!entry.has_css_class("error"));
    // Enter: the popover goes and the rename becomes hunks.
    entry.emit_activate();
    assert!(labels::rename_popover(&f.state).is_none());
    let main = editor.document().clone();
    common::pump_until(TIMEOUT, || {
        main.text() == MAIN.replace("eq:one", "eq:first")
    });
    common::pump_until(TIMEOUT, || review_ui::review_summary(&f.state).hunks == 3);
    // Not on a label, on a citation key: no popover.
    editor.place_cursor_at(offset_of(&editor, "Statement", 2));
    labels::rename_label(&f.state);
    editor.place_cursor_at(offset_of(&editor, "{knuth,", 2));
    labels::rename_label(&f.state);
    common::pump_for(Duration::from_millis(50));
    assert!(labels::rename_popover(&f.state).is_none());
    // Closing it changes nothing.
    editor.place_cursor_at(offset_of(&editor, "\\label{thm:main}", 9));
    labels::rename_label(&f.state);
    common::pump_until(TIMEOUT, || labels::rename_popover(&f.state).is_some());
    labels::close_rename(&f.state);
    assert!(labels::rename_popover(&f.state).is_none());
    assert_eq!(main.text(), MAIN.replace("eq:one", "eq:first"));
}

fn popovers_close_with_tab() {
    let f = fixture("labels-popovers-tab");
    let editor = f.open("main.tex");
    f.wait_index();
    editor.place_cursor_at(offset_of(&editor, "\\label{eq:one}", 9));
    labels::find_references(&f.state);
    common::pump_until(TIMEOUT, || labels::references_popover(&f.state).is_some());
    let popover = labels::references_popover(&f.state).unwrap();
    let view = editor.view().downgrade();
    f.state.close_editor(&editor, true);
    drop(editor);
    common::pump_for(Duration::from_millis(100));
    assert!(labels::references_popover(&f.state).is_none());
    assert!(popover.parent().is_none(), "no popover stays on the view");
    common::pump_until(TIMEOUT, || view.upgrade().is_none());
}

// ----- equation numbers -----

fn equation_numbers() {
    let f = fixture("labels-eqnumbers");
    let editor = f.open("main.tex");
    f.wait_index();
    assert_eq!(
        annotations::shown(&editor),
        vec![
            (8, "§1".to_owned()),
            (11, "1.1".to_owned()),
            (14, "(1)".to_owned()),
            (18, "(2)".to_owned()),
        ]
    );
    // The chapter's section.
    let chapter = f.open("chapters/ch1.tex");
    assert_eq!(annotations::shown(&chapter), vec![(0, "§2".to_owned())]);
    f.state.select_editor(&editor);
    // Lines inserted above move the numbers before the next frame is laid out (before any
    // check): the line changes until then (two inserts here) add them again once.
    let lines = |editor: &Editor| {
        annotations::shown(editor)
            .iter()
            .map(|(l, _)| *l)
            .collect::<Vec<_>>()
    };
    let rebuilds = annotations::rebuilds(&editor);
    let buffer = editor.buffer();
    buffer.insert(&mut buffer.start_iter(), "% a\n");
    buffer.insert(&mut buffer.start_iter(), "% b\n");
    assert_eq!(lines(&editor), vec![8, 11, 14, 18], "not inside the change");
    let clock = f.state.window.frame_clock().unwrap();
    let at_layout: Rc<std::cell::RefCell<Option<Vec<u32>>>> = Rc::default();
    let (seen, laid_out) = (at_layout.clone(), editor.clone());
    let id = clock.connect_layout(move |_| {
        seen.borrow_mut().get_or_insert_with(|| lines(&laid_out));
    });
    editor.view().queue_draw();
    common::pump_until(TIMEOUT, || at_layout.borrow().is_some());
    clock.disconnect(id);
    assert_eq!(at_layout.take(), Some(vec![10, 13, 16, 20]));
    assert_eq!(annotations::rebuilds(&editor), rebuilds + 1);
    // Lines inserted below every number move none.
    let end = offset_of(&editor, "\\end{document}", 0);
    editor
        .buffer()
        .insert(&mut editor.iter_near(end).unwrap(), "% c\n");
    common::pump_for(Duration::from_millis(20));
    assert_eq!(annotations::rebuilds(&editor), rebuilds + 1);
    // Typing on a labelled line keeps its number.
    insert_before(&editor, "\\label{eq:one}", " ");
    assert_eq!(annotations::shown(&editor)[2], (16, "(1)".to_owned()));
    // A new build: new numbers from the `.aux` (read again by the project index).
    std::fs::write(
        f.path("main.aux"),
        AUX.replace("{thm:main}{{1.1}{1}}", "{thm:main}{{2.1}{3}}")
            .replace("{eq:one}{{1}{1}}", "{eq:one}{{7}{3}}"),
    )
    .unwrap();
    completion::refresh_after_build(&f.state, None);
    let state = f.state.clone();
    common::pump_until(TIMEOUT, || {
        !completion::project_busy(&state)
            && state
                .workspace
                .index
                .borrow()
                .aux
                .labels
                .get("eq:one")
                .is_some_and(|(n, _)| n == "7")
    });
    labels::check_now(&f.state);
    assert_eq!(
        annotations::shown(&editor),
        vec![
            (10, "§1".to_owned()),
            (13, "2.1".to_owned()),
            (16, "(7)".to_owned()),
            (20, "(2)".to_owned()),
        ]
    );
    // `[editor] equation_numbers = false` hides them; back on, they return.
    let mut config = (*f.state.config.get()).clone();
    config.editor.equation_numbers = false;
    f.state.set_config(Rc::new(config.clone()));
    assert!(annotations::shown(&editor).is_empty());
    assert!(annotations::shown(&chapter).is_empty());
    config.editor.equation_numbers = true;
    f.state.set_config(Rc::new(config));
    assert_eq!(annotations::shown(&editor).len(), 4);
    assert_eq!(annotations::shown(&chapter).len(), 1);
}

/// GTK also ends a line after a lone `\r` and after U+2029, where the text's (`\n`) lines go on:
/// a number is drawn on the GTK line where its line starts, and moves when such a break is
/// typed or deleted above it.
fn equation_numbers_on_gtk_lines() {
    let f = fixture("labels-eqnumbers-gtk-lines");
    f.state.pdf_pane.set_visible(false);
    let editor = f.open("main.tex");
    f.wait_index();
    let lines = || {
        annotations::shown(&editor)
            .iter()
            .map(|(l, _)| *l as i32)
            .collect::<Vec<_>>()
    };
    let numbers = [8, 11, 14, 18];
    assert_eq!(lines(), numbers);
    assert_eq!(annotations::shown_gtk_lines(&editor), numbers);
    let buffer = editor.buffer();
    buffer.insert(&mut buffer.start_iter(), "%\r");
    common::pump_for(Duration::from_millis(20));
    assert_eq!(lines(), numbers, "the text's lines are the same");
    assert_eq!(annotations::shown_gtk_lines(&editor), [9, 12, 15, 19]);
    // Where GtkSourceView draws them: a number's pill at the right end of its GTK line.
    let view = editor.view().clone();
    let shot = f.dir.join("numbers.png");
    block_on(lemma_app::testmode::snapshot_next_frame(&view, &shot)).unwrap();
    let texture = gtk::gdk::Texture::from_filename(&shot).unwrap();
    let mut downloader = gtk::gdk::TextureDownloader::new(&texture);
    downloader.set_format(gtk::gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = downloader.download_bytes();
    let width = view.width();
    let pixel = |x: i32, y: i32| &bytes[y as usize * stride + x as usize * 4..][..3];
    // The background, from the empty bottom margin.
    let background = pixel(width - 1, texture.height() - 1);
    let has_pill = |line: i32| {
        let (y, height) = view.line_yrange(&buffer.iter_at_line(line).unwrap());
        let (_, top) = view.buffer_to_window_coords(gtk::TextWindowType::Widget, 0, y);
        (top.max(0)..(top + height).min(texture.height())).any(|row| {
            (width - 90..width).any(|x| {
                let p = pixel(x, row);
                (0..3).any(|c| p[c].abs_diff(background[c]) > 30)
            })
        })
    };
    assert_eq!(
        [9, 12, 15, 19].map(has_pill),
        [true; 4],
        "the numbers' GTK lines"
    );
    assert_eq!(
        [8, 14, 18].map(has_pill),
        [false; 3],
        "the lines above them"
    );
    // A break between the second and the third number, then none before the first.
    insert_before(&editor, "Statement", "\u{2029}");
    common::pump_for(Duration::from_millis(20));
    assert_eq!(annotations::shown_gtk_lines(&editor), [9, 12, 16, 20]);
    let start = buffer.start_iter();
    let mut end = start;
    end.forward_chars(2);
    buffer.delete(&mut buffer.start_iter(), &mut end);
    common::pump_for(Duration::from_millis(20));
    assert_eq!(annotations::shown_gtk_lines(&editor), [8, 11, 15, 19]);
    // A refresh reads the same.
    labels::check_now(&f.state);
    assert_eq!(lines(), numbers);
    assert_eq!(annotations::shown_gtk_lines(&editor), [8, 11, 15, 19]);
}

/// `tests/fixtures/large.tex` with a label in each of its 2500 theorems besides the 2500 of its
/// sections, a preamble defining the theorems, and an `.aux` that numbers all 5000, open in a
/// window of the fixture `name` and indexed, with its numbers shown: the fixture, the editor and
/// the count of numbers.
fn numbered_large_tex(name: &str) -> (Fixture, Rc<Editor>, usize) {
    let large = std::fs::read_to_string(common::fixtures().join("large.tex")).unwrap();
    let mut text = String::with_capacity(large.len() + (64 << 10));
    let mut theorems = 0;
    for line in large.split_inclusive('\n') {
        text.push_str(line);
        if line == "\\usepackage{amsmath}\n" {
            text.push_str("\\newtheorem{theorem}{Theorem}[section]\n\\newtheorem{lemma}{Lemma}\n");
        } else if line == "\\begin{theorem}\n" {
            text.push_str(&format!("\\label{{thm:{theorems}}}\n"));
            theorems += 1;
        }
    }
    let mut aux = String::from("\\relax\n");
    let mut numbered = 0;
    for (at, _) in text.match_indices("\\label{") {
        let name = &text[at + 7..at + 7 + text[at + 7..].find('}').unwrap()];
        aux.push_str(&format!("\\newlabel{{{name}}}{{{{{numbered}}}{{1}}}}\n"));
        numbered += 1;
    }
    let f = fixture(name);
    std::fs::write(f.path("main.tex"), &text).unwrap();
    std::fs::write(f.path("main.aux"), &aux).unwrap();
    let editor = f.open("main.tex");
    completion::refresh_project(&f.state);
    let state = f.state.clone();
    let main = f.path("main.tex");
    common::pump_until(Duration::from_secs(60), || {
        let index = state.workspace.index.borrow();
        !completion::project_busy(&state)
            && index.aux.labels.len() >= numbered
            && index
                .files
                .iter()
                .any(|(p, file)| normalize(p) == main && file.labels.len() >= numbered)
    });
    labels::check_now(&f.state);
    assert_eq!(
        annotations::shown(&editor).len(),
        numbered,
        "{theorems} theorems"
    );
    (f, editor, numbered)
}

/// The inline equation numbers of `tests/fixtures/large.tex` (60k lines) numbered as
/// [`numbered_large_tex`] does: what one refresh costs when the numbers changed (the text read
/// again, every label looked up and named), and the main loop's work after a new undefined
/// reference is underlined.
fn perf_equation_numbers() {
    let (f, editor, numbered) = numbered_large_tex("labels-perf-numbers");
    let state = f.state.clone();
    #[cfg(not(debug_assertions))]
    const RUNS: usize = 9;
    #[cfg(debug_assertions)]
    const RUNS: usize = 2;
    let mut times = Vec::new();
    for i in 0..RUNS {
        // A number that is new to the refresh: everything is computed again.
        let mut index = f.state.workspace.index.borrow_mut();
        std::sync::Arc::make_mut(&mut index.aux)
            .labels
            .insert(format!("perf:{i}"), ("1".to_owned(), "1".to_owned()));
        drop(index);
        let started = Instant::now();
        annotations::refresh(&f.state, &editor);
        times.push(started.elapsed());
    }
    assert_eq!(annotations::shown(&editor).len(), numbered);
    times.sort();
    let median = times[times.len() / 2];
    // A new undefined reference: the underlines are removed where they are, not from the whole
    // text (an underline changes the text's size: GTK would lay all of it out again).
    let context = glib::MainContext::default();
    let drain = || {
        let started = Instant::now();
        while context.pending() {
            context.iteration(false);
        }
        started.elapsed()
    };
    drain();
    let at = offset_of(&editor, "\\end{document}", 0);
    editor.buffer().insert(
        &mut editor.iter_near(at).unwrap(),
        "\\ref{perf:undefined}\n",
    );
    common::pump_until(Duration::from_secs(60), || {
        labels::undefined(&state)
            .iter()
            .any(|u| u.name == "perf:undefined")
    });
    let underlined = drain();
    assert_eq!(labels::underlined(&editor).len(), 1);
    println!(
        "    equation numbers of {numbered} labels on {} lines: refresh median {median:?}, max \
         {:?}; a new undefined reference underlined, then the main loop {underlined:?}",
        editor.buffer().line_count(),
        times[times.len() - 1]
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(median <= Duration::from_millis(15), "{median:?}");
        assert!(underlined <= Duration::from_millis(50), "{underlined:?}");
    }
}

/// The 5000 equation numbers of [`numbered_large_tex`] following line changes above them: what
/// a line break costs the main thread inside the change (as in a key's handler), and with what
/// is ready to run after it (the numbers have moved then), and ten line changes made at once (a
/// replacement, Vim's `.`) with what is ready to run after them; 9 of each, on the CPU.
fn perf_numbers_follow() {
    let (_f, editor, numbered) = numbered_large_tex("labels-perf-follow");
    let context = glib::MainContext::default();
    let drain = || {
        while context.pending() {
            context.iteration(false);
        }
    };
    let first_number = || annotations::shown(&editor)[0].0;
    let buffer = editor.buffer();
    #[cfg(not(debug_assertions))]
    const RUNS: usize = 9;
    #[cfg(debug_assertions)]
    const RUNS: usize = 2;
    let (mut handler, mut frame, mut many) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..RUNS {
        drain();
        // A line break at the end of the first line, above every number.
        let at = editor.document().line_index().line_range(0).end;
        let before = first_number();
        let mut work = Duration::ZERO;
        handler.push(common::big_project::on_cpu(|| {
            buffer.insert(&mut editor.iter_near(at).unwrap(), "\n");
        }));
        work += handler[handler.len() - 1];
        work += common::big_project::on_cpu(drain);
        assert_eq!(first_number(), before + 1);
        frame.push(work);
        // Ten lines added one by one in one action.
        let before = first_number();
        let start = editor.document().line_index().line_start(1);
        many.push(common::big_project::on_cpu(|| {
            buffer.begin_user_action();
            for _ in 0..10 {
                buffer.insert(&mut editor.iter_near(start).unwrap(), "% a line\n");
            }
            buffer.end_user_action();
            drain();
        }));
        assert_eq!(first_number(), before + 10);
    }
    let [handler, frame, many] = [handler, frame, many].map(|mut times| {
        let shown = common::big_project::median_max(&mut times);
        (times[times.len() / 2], shown)
    });
    println!(
        "    {numbered} numbers: a line break {} in the change, {} until the next frame; ten \
         line changes at once {}; load {}",
        handler.1,
        frame.1,
        many.1,
        common::big_project::load()
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budgets are checked in release)");
        return;
    }
    assert!(handler.0 <= Duration::from_millis(1), "{:?}", handler.0);
    assert!(many.0 <= Duration::from_millis(10), "{:?}", many.0);
}

/// The label checks on a generated book (`common::big_project`: 300 chapters, 20k labels, 30k
/// references, 40k citations, a 10k-entry bibliography and a `.aux` that numbers every label),
/// with the root and a chapter open: what the check that runs once typing stopped and the
/// chapter was indexed again costs the main thread (with the equation numbers of both editors;
/// the time it waited for a CPU left out), for prose (its index entry comes back the same),
/// Enter (the chapter's labels move down a line), a new `\ref`, a new `\label` and a reference
/// to nothing (underlined and published), 7 of each at different places.
fn perf_check_big_project() {
    let f = fixture("labels-perf-big");
    std::fs::remove_file(f.path("main.aux")).unwrap();
    #[cfg(not(debug_assertions))]
    const CHAPTERS: usize = 300;
    #[cfg(debug_assertions)]
    const CHAPTERS: usize = 20;
    #[cfg(not(debug_assertions))]
    const SAMPLES: usize = 7;
    #[cfg(debug_assertions)]
    const SAMPLES: usize = 2;
    let big = common::big_project::write(&f.dir, CHAPTERS, 66, 10_000, 1);
    let _main = f.open("main.tex");
    let chapter = f.open(&format!("c/c{:04}.tex", CHAPTERS / 2));
    completion::refresh_project(&f.state);
    let state = f.state.clone();
    common::pump_until(Duration::from_secs(300), || {
        let index = state.workspace.index.borrow();
        !completion::project_busy(&state)
            && index.files.len() > big.chapters
            && !index.bibs.is_empty()
            && index.aux.labels.len() >= big.labels
    });
    labels::check_now(&f.state);
    f.wait_checks();
    assert!(labels::undefined(&f.state).is_empty());
    println!("    {big:?}");
    let mut line = 40;
    let mut report = Vec::new();
    for (kind, insert) in [
        ("prose", " word"),
        ("Enter", "\n"),
        ("\\ref", " \\ref{ch:3}"),
        ("\\label", "\\label{perf:new:#}"),
        ("undefined \\ref", " \\ref{perf:nowhere:#}"),
    ] {
        let mut times = Vec::new();
        let mut attempts = 0;
        while times.len() < SAMPLES {
            attempts += 1;
            assert!(attempts < 30, "the scheduled check kept running first");
            line = common::big_project::prose_line(&chapter.document().text(), line as usize + 3);
            let doc = chapter.document();
            let end = doc.line_index().line_range(line).end;
            let buffer = chapter.buffer();
            let mut at = chapter.iter_near(end).unwrap();
            buffer.insert(&mut at, &insert.replace('#', &attempts.to_string()));
            let checks = labels::checks_done(&f.state);
            // The chapter is indexed again 300 ms after the change; the check would run 450 ms
            // after it.
            common::pump_until(TIMEOUT, || !completion::index_busy(&state));
            if labels::checks_done(&f.state) != checks {
                f.wait_checks();
                continue;
            }
            times.push(common::big_project::on_cpu(|| labels::check_now(&f.state)));
            f.wait_checks();
        }
        report.push((kind, common::big_project::median_max(&mut times), times));
    }
    let undefined = labels::undefined(&f.state).len();
    assert!(
        undefined >= SAMPLES,
        "the references to nothing: {undefined}"
    );
    for (kind, times, _) in &report {
        println!("    check after {kind}: median/max {times}");
    }
    println!("    load {}", common::big_project::load());
    if cfg!(debug_assertions) {
        println!("    (debug build: the budgets are checked in release)");
        return;
    }
    for (kind, _, times) in &report {
        let median = times[times.len() / 2];
        let budget = Duration::from_millis(if *kind == "prose" { 1 } else { 8 });
        assert!(median <= budget, "{kind}: median {median:?}");
    }
}

/// Chapters and undefined references per chapter of [`perf_undefined_many_files`].
const PERF_CHAPTERS: usize = 40;
const PERF_UNDEFINED: usize = 10;

/// A project whose 40 chapters cite 10 undefined labels each (402 findings with the fixture's
/// two). Enter at the start of one chapter moves its findings: prints the main loop's longest
/// step and its work in all from the key until the check that follows ran and a frame was
/// drawn, with the Problems page hidden and shown (medians and maxima of 5). Release builds
/// check that the longest step takes at most 100 ms with the page shown and 60 ms with it
/// hidden (measured 53 ms and 26 ms at a load of 10-15, 25 ms and 13 ms at 6; 4.0 s and 28 ms
/// when every check gave the panel every file's findings, one file at a time, and each refilled
/// the whole section).
fn perf_undefined_many_files() {
    let f = fixture("labels-perf-undefined");
    let inputs: String = (0..PERF_CHAPTERS)
        .map(|k| format!("\\input{{chapters/p{k}}}\n"))
        .collect();
    let main = MAIN.replace("\\end{document}\n", &format!("{inputs}\\end{{document}}\n"));
    std::fs::write(f.dir.join("main.tex"), main).unwrap();
    for k in 0..PERF_CHAPTERS {
        let text: String = (0..PERF_UNDEFINED)
            .map(|j| format!("Part {k}, see \\ref{{undef:{k}:{j}}} here.\nMore text.\n"))
            .collect();
        std::fs::write(f.dir.join(format!("chapters/p{k}.tex")), text).unwrap();
    }
    let editor = f.open("chapters/p20.tex");
    f.wait_index();
    let state = f.state.clone();
    let expected = PERF_CHAPTERS * PERF_UNDEFINED + 2;
    common::pump_until(Duration::from_secs(60), || {
        labels::check_now(&state);
        !completion::project_busy(&state) && labels::undefined(&state).len() == expected
    });
    let clock = f.state.window.frame_clock().unwrap();
    let painted = Rc::new(std::cell::Cell::new(0u64));
    let count = painted.clone();
    let handler = clock.connect_after_paint(move |_| count.set(count.get() + 1));
    let buffer = editor.buffer();
    let measure = |shown: bool| -> (Vec<Duration>, Vec<Duration>) {
        if shown {
            lemma_app::diagnostics_panel::reveal(&f.state);
        } else {
            f.state.sidebar.show_page(lemma_app::window::PAGE_OUTLINE);
        }
        assert!(block_on(lemma_app::testmode::wait_for_frames(
            &f.state.window,
            1
        )));
        #[cfg(not(debug_assertions))]
        const RUNS: usize = 5;
        #[cfg(debug_assertions)]
        const RUNS: usize = 1;
        let (mut longest, mut total) = (Vec::new(), Vec::new());
        for _ in 0..RUNS {
            common::pump_for(Duration::from_millis(100));
            let checks = labels::checks_done(&state);
            buffer.insert(&mut buffer.start_iter(), "\n");
            let (mut step, mut work) = (Duration::ZERO, Duration::ZERO);
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut frame = None;
            while frame.is_none_or(|n| painted.get() <= n) {
                assert!(Instant::now() < deadline, "no check or frame");
                let t = common::timed_iteration();
                step = step.max(t);
                work += t;
                if frame.is_none() && labels::checks_done(&state) > checks {
                    frame = Some(painted.get());
                    f.state.window.queue_draw();
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            longest.push(step);
            total.push(work);
        }
        longest.sort();
        total.sort();
        (longest, total)
    };
    let (hidden, hidden_work) = measure(false);
    let (shown, shown_work) = measure(true);
    clock.disconnect(handler);
    assert_eq!(labels::undefined(&state).len(), expected);
    let ms = |d: &Duration| format!("{:.1}", d.as_secs_f64() * 1000.0);
    let mid = hidden.len() / 2;
    let last = hidden.len() - 1;
    println!(
        "    {expected} undefined references in {} files, Enter in one: longest main-loop step \
         (median, max): page hidden {} / {} ms (work {} ms), shown {} / {} ms (work {} ms)",
        PERF_CHAPTERS + 1,
        ms(&hidden[mid]),
        ms(&hidden[last]),
        ms(&hidden_work[mid]),
        ms(&shown[mid]),
        ms(&shown[last]),
        ms(&shown_work[mid])
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(
            hidden[mid] <= Duration::from_millis(60),
            "hidden: {hidden:?}"
        );
        assert!(shown[mid] <= Duration::from_millis(100), "shown: {shown:?}");
    }
}

mod goto_tests {
    //! WP3.2: go to definition (the resolvers in `editor::goto`) and the hovers (the providers in
    //! `editor::hover`) for references, citations, included files, local packages, images and user
    //! macros, on the project fixture of `tests/labels_common`.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_goto`.
    //! `LEMMA_TEST_SNAPSHOTS=dir` saves `j-hover-crop`, `j-hover-source`, `j-hover-cite` and
    //! `j-hover-macro` (each `-light.png` and `-dark.png`) there.

    use super::{common, labels_common};

    use adw::prelude::*;
    use labels_common::{
        Fixture, block_on, find, fixture, fixture_with, offset_of, proj_fixture, snapshots, text_of,
    };
    use lemma_app::editor::goto::{self, GotoTarget};
    use lemma_app::editor::hover::{self, HoverContent, HoverCtx};
    use lemma_app::editor::{Editor, TexView, TextPoint, Trigger};
    use lemma_app::workspace::normalize;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Duration;

    pub const TESTS: &[common::Test] = &[
        ("goto_targets_of_every_kind", targets),
        ("goto_on_the_command_name_and_not_elsewhere", command_names),
        ("goto_follows_live_text_and_closed_files", live_and_closed),
        ("goto_definition_back_and_ctrl_click", navigation),
        ("goto_image_asks_the_system_viewer", image),
        (
            "hover_reference_shows_number_page_and_source",
            hover_reference,
        ),
        (
            "hover_reference_to_a_closed_file_reads_it",
            hover_closed_file,
        ),
        ("hover_label_citation_and_missing_names", hover_names),
        ("hover_user_macro_definition_and_math", hover_macro),
        ("hover_popover_shows_the_reference", hover_popover),
        (
            "hover_popover_goes_with_its_view",
            popover_goes_with_its_view,
        ),
        ("hover_reference_shows_the_pdf_crop", hover_crop),
    ];

    /// The target at the first `needle` (plus `delta`) of `editor`.
    fn target(editor: &Editor, needle: &str, delta: usize) -> Option<GotoTarget> {
        goto::resolve_at(editor, offset_of(editor, needle, delta), Trigger::Keyboard)
    }

    /// `GotoTarget::File` at the first `needle` (plus `delta`) of the file `path`'s text.
    fn file_target(path: PathBuf, text: &str, needle: &str, delta: usize) -> GotoTarget {
        GotoTarget::File {
            offset: find(text, needle, delta),
            path,
        }
    }

    fn targets() {
        let f = fixture("goto-targets");
        let editor = f.open("main.tex");
        f.wait_index();
        let main = f.path("main.tex");
        let text = editor.document().text();
        let at_label =
            |name: &str| file_target(main.clone(), &text, &format!("\\label{{{name}}}"), 7);
        // References of every form go to the `\label` (the open document: an offset).
        assert_eq!(
            target(&editor, "\\ref{thm:main}", 5),
            Some(at_label("thm:main"))
        );
        assert_eq!(
            target(&editor, "\\eqref{eq:one}", 7),
            Some(at_label("eq:one"))
        );
        assert_eq!(
            target(&editor, "\\cref{sec:intro,eq:one}", 16),
            Some(at_label("eq:one")),
            "second name of a list"
        );
        assert_eq!(
            target(&editor, "\\cref{sec:intro,eq:one}", 6),
            Some(at_label("sec:intro"))
        );
        assert_eq!(
            target(&editor, "{eq:one}{eq:two}", 9),
            Some(at_label("eq:two")),
            "the range's second argument"
        );
        assert_eq!(
            target(&editor, "$\\eqref{eq:two}$", 8),
            Some(at_label("eq:two")),
            "a reference in math"
        );
        // A label of a file that is not open: its line, as the project index gives it.
        assert_eq!(
            target(&editor, "\\ref{sec:ch}", 5),
            Some(GotoTarget::Line {
                path: f.path("chapters/ch1.tex"),
                line: 0,
                find: Some("\\label{sec:ch}".into()),
            })
        );
        // A citation key goes to its entry.
        assert_eq!(
            target(&editor, "{knuth, missing}", 2),
            Some(GotoTarget::Line {
                path: f.path("refs.bib"),
                line: 0,
                find: Some("knuth".into()),
            })
        );
        // Files: the chapter, a local package, the bibliography; an image is External.
        assert_eq!(
            target(&editor, "\\input{chapters/ch1}", 9),
            Some(GotoTarget::File {
                path: f.path("chapters/ch1.tex"),
                offset: 0
            })
        );
        assert_eq!(
            target(&editor, "\\usepackage{mydefs}", 13),
            Some(GotoTarget::File {
                path: f.path("mydefs.sty"),
                offset: 0
            })
        );
        assert_eq!(
            target(&editor, "\\addbibresource{refs.bib}", 17),
            Some(GotoTarget::File {
                path: f.path("refs.bib"),
                offset: 0
            })
        );
        assert_eq!(
            target(&editor, "{fig}", 2),
            Some(GotoTarget::External {
                path: f.path("fig.png")
            })
        );
        // User macros go to their definition.
        assert_eq!(
            target(&editor, "$\\cF \\cong", 2),
            Some(file_target(main.clone(), &text, "{\\cF}", 1))
        );
        assert_eq!(
            target(&editor, "\\Hom(A,B)", 2),
            Some(file_target(main.clone(), &text, "{\\Hom}", 1))
        );
        // Nothing: a package of the distribution, a LaTeX command, an undefined or commented
        // reference, a label itself, plain text.
        assert_eq!(target(&editor, "\\usepackage{amsmath", 13), None);
        assert_eq!(target(&editor, "\\section{Intro}", 2), None);
        assert_eq!(target(&editor, "\\ref{sec:undefined}", 6), None);
        assert_eq!(target(&editor, "% \\ref{sec:commented}", 9), None);
        assert_eq!(target(&editor, "\\label{thm:main}", 8), None);
        assert_eq!(target(&editor, "Statement", 2), None);
        // A macro of the local package `mydefs.sty` (not open): its definition there.
        assert_eq!(
            target(&editor, "\\mydef.", 2),
            Some(GotoTarget::Line {
                path: f.path("mydefs.sty"),
                line: 0,
                find: Some("\\mydef".into()),
            })
        );
    }

    fn command_names() {
        let f = fixture("goto-command-names");
        let editor = f.open("main.tex");
        f.wait_index();
        let text = editor.document().text();
        let main = f.path("main.tex");
        // On `\eqref`'s letters (and its backslash) the first name of its argument counts.
        for delta in [0, 1, 3, 5] {
            assert_eq!(
                target(&editor, "\\eqref{eq:one}", delta),
                Some(file_target(main.clone(), &text, "\\label{eq:one}", 7)),
                "delta {delta}"
            );
        }
        // On its brace, F12 looks at the character before: the command.
        editor.place_cursor_at(offset_of(&editor, "\\eqref{eq:one}", 6));
        assert_eq!(
            goto::resolve_at_cursor(&editor),
            Some(file_target(main.clone(), &text, "\\label{eq:one}", 7))
        );
        // `\cite[…]{…}` skips its optional argument; `\input` gives its file.
        let line = "\\cite{knuth, missing}";
        assert!(matches!(
            target(&editor, line, 2),
            Some(GotoTarget::Line { find: Some(k), .. }) if k == "knuth"
        ));
        assert!(matches!(
            target(&editor, "\\input{chapters", 3),
            Some(GotoTarget::File { .. })
        ));
        // The point after the name, at the cursor: F12 at the end of a typed name.
        let after = offset_of(&editor, "\\ref{thm:main}", 13);
        editor.place_cursor_at(after);
        assert_eq!(
            goto::resolve_at_cursor(&editor),
            Some(file_target(main.clone(), &text, "\\label{thm:main}", 7))
        );
    }

    fn live_and_closed() {
        let f = fixture("goto-live");
        let editor = f.open("main.tex");
        f.wait_index();
        // Lines inserted above the label: the target follows the live text at once (before the
        // project index re-reads the document).
        let buffer = editor.buffer();
        buffer.insert(&mut buffer.start_iter(), "% one\n% two\n");
        let text = editor.document().text();
        assert_eq!(
            target(&editor, "\\ref{thm:main}", 5),
            Some(file_target(
                f.path("main.tex"),
                &text,
                "\\label{thm:main}",
                7
            ))
        );
        // A label typed just now, not indexed yet, is found in the open documents.
        let end = buffer.end_iter().offset();
        let mut iter = buffer.iter_at_offset(end);
        buffer.insert(&mut iter, "\\label{typed:new} \\ref{typed:new}\n");
        let text = editor.document().text();
        assert_eq!(
            target(&editor, "\\ref{typed:new}", 6),
            Some(file_target(
                f.path("main.tex"),
                &text,
                "\\label{typed:new}",
                7
            ))
        );
        // The chapter, once open, is resolved in its live text too.
        let chapter = f.open("chapters/ch1.tex");
        f.state.select_editor(&editor);
        let chapter_text = chapter.document().text();
        assert_eq!(
            target(&editor, "\\ref{sec:ch}", 5),
            Some(file_target(
                f.path("chapters/ch1.tex"),
                &chapter_text,
                "\\label{sec:ch}",
                7
            ))
        );
        // From the chapter back into the root.
        let main_text = editor.document().text();
        assert_eq!(
            target(&chapter, "\\ref{thm:main}", 5),
            Some(file_target(
                f.path("main.tex"),
                &main_text,
                "\\label{thm:main}",
                7
            ))
        );
    }

    fn navigation() {
        let f = fixture("goto-navigation");
        let editor = f.open("main.tex");
        f.wait_index();
        // F12 on `\ref{sec:ch}`: the chapter opens at its label.
        let at = offset_of(&editor, "\\ref{sec:ch}", 6);
        editor.place_cursor_at(at);
        assert!(goto::goto_definition(&f.state));
        let chapter = f.path("chapters/ch1.tex");
        common::pump_until(labels_common::TIMEOUT, || {
            f.state
                .active_editor()
                .is_some_and(|e| normalize(e.document().path()) == chapter)
        });
        let active = f.state.active_editor().unwrap();
        assert_eq!(
            active.cursor_offset(),
            offset_of(&active, "\\label{sec:ch}", 0),
            "the line's `\\label{{sec:ch}}`"
        );
        // Back returns to the reference.
        assert!(goto::back(&f.state));
        common::pump_until(labels_common::TIMEOUT, || {
            f.state
                .active_editor()
                .is_some_and(|e| Rc::ptr_eq(&e, &editor) && e.cursor_offset() == at)
        });
        // Ctrl+click on a citation key: the bibliography opens at the entry's key.
        let key = offset_of(&editor, "{knuth,", 2);
        assert!(goto::ctrl_click(&f.state, &editor, key));
        let bib = f.path("refs.bib");
        common::pump_until(labels_common::TIMEOUT, || {
            f.state
                .active_editor()
                .is_some_and(|e| normalize(e.document().path()) == bib)
        });
        let bib_editor = f.state.active_editor().unwrap();
        assert_eq!(
            bib_editor.cursor_offset(),
            offset_of(&bib_editor, "knuth", 0)
        );
        // Once the bibliography is open, its live text gives the entry.
        f.state.select_editor(&editor);
        assert_eq!(
            target(&editor, "{knuth,", 2),
            Some(GotoTarget::File {
                path: bib.clone(),
                offset: offset_of(&bib_editor, "knuth", 0)
            })
        );
        // Ctrl+click elsewhere is an ordinary click.
        assert!(!goto::ctrl_click(
            &f.state,
            &editor,
            offset_of(&editor, "Statement", 1)
        ));
        // Ctrl+hover underlines exactly the name.
        let main_text = editor.document().text();
        let name = find(&main_text, "{thm:main}", 1);
        let view = editor.view();
        common::pump_until(labels_common::TIMEOUT, || {
            view.is_mapped() && editor.view().height() > 0
        });
        editor
            .view()
            .scroll_to_iter(&mut editor.iter_near(name).unwrap(), 0.0, true, 0.0, 0.5);
        assert!(block_on(lemma_app::testmode::wait_for_frames(
            &f.state.window,
            2
        )));
        let rect = view.iter_location(&editor.iter_near(name + 2).unwrap());
        let (x, y) = view.buffer_to_window_coords(
            gtk::TextWindowType::Widget,
            rect.x() + rect.width() / 2,
            rect.y() + rect.height() / 2,
        );
        goto::pointer_moved(&editor, f64::from(x), f64::from(y), true);
        assert_eq!(goto::link_range(view), Some(name..name + "thm:main".len()));
        goto::pointer_moved(&editor, f64::from(x), f64::from(y), false);
        assert_eq!(goto::link_range(view), None);
    }

    fn image() {
        let f = fixture("goto-image");
        let editor = f.open("main.tex");
        f.wait_index();
        let opened: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
        let seen = opened.clone();
        goto::set_launch_hook(
            &f.state,
            Some(Box::new(move |path| {
                seen.borrow_mut().push(path.to_path_buf());
                true
            })),
        );
        editor.place_cursor_at(offset_of(&editor, "{fig}", 2));
        assert!(goto::goto_definition(&f.state));
        common::pump_until(labels_common::TIMEOUT, || !opened.borrow().is_empty());
        assert_eq!(*opened.borrow(), vec![f.path("fig.png")]);
        // The editor stays where it was.
        assert!(
            f.state
                .active_editor()
                .is_some_and(|e| Rc::ptr_eq(&e, &editor))
        );
    }

    // ----- hovers -----

    /// What the providers answer at the first `needle` (plus `delta`) of `editor`.
    fn hover_at(
        editor: &Editor,
        needle: &str,
        delta: usize,
        trigger: Trigger,
    ) -> Option<HoverContent> {
        let at = TextPoint::new(editor.document(), offset_of(editor, needle, delta)).unwrap();
        hover::query(editor.view(), &HoverCtx::new(at, trigger))
    }

    /// The text of a content, waiting for a pending one.
    fn content_text(content: HoverContent) -> String {
        match content {
            HoverContent::Markup(m) => pango::parse_markup(&m, '\0')
                .map(|(_, text, _)| text.to_string())
                .unwrap_or(m),
            HoverContent::Widget(w) => text_of(&w),
            HoverContent::Pending(future) => match block_on(future) {
                Some(content) => content_text(content),
                None => String::new(),
            },
        }
    }

    /// What WP3.2's provider alone answers at the first `needle` (plus `delta`) of `editor`.
    fn own_hover(
        f: &Fixture,
        editor: &Editor,
        needle: &str,
        delta: usize,
        trigger: Trigger,
    ) -> Option<HoverContent> {
        let at = TextPoint::new(editor.document(), offset_of(editor, needle, delta)).unwrap();
        lemma_app::labels::resolve::hover_content(&f.state, &HoverCtx::new(at, trigger))
    }

    fn hover_text(editor: &Editor, needle: &str, delta: usize) -> String {
        content_text(
            hover_at(editor, needle, delta, Trigger::Pointer)
                .unwrap_or_else(|| panic!("a hover at {needle:?}")),
        )
    }

    fn hover_reference() {
        let f = fixture("hover-reference");
        let editor = f.open("main.tex");
        f.wait_index();
        // Number, title and page from the `.aux`, then the first three lines of the environment.
        let text = hover_text(&editor, "\\ref{thm:main}", 6);
        assert!(text.contains("Theorem 1.1"), "{text}");
        assert!(text.contains("Main"), "{text}");
        assert!(
            text.contains("\\begin{theorem}[Main]\\label{thm:main}"),
            "{text}"
        );
        assert!(
            text.contains("Statement $\\cF \\cong \\Hom(A,B)$"),
            "{text}"
        );
        assert!(text.contains("\\end{theorem}"), "{text}");
        assert!(text.contains("Page 1 · main.tex:12"), "{text}");
        // An equation is numbered in parentheses; its title (the section) is left out.
        let text = hover_text(&editor, "\\eqref{eq:one}", 8);
        assert!(text.contains("Equation (1)"), "{text}");
        assert!(!text.contains("Intro"), "{text}");
        assert!(text.contains("a = b"), "{text}");
        // `\eqref` in math shows the reference (before the math preview).
        let text = hover_text(&editor, "$\\eqref{eq:two}$", 9);
        assert!(text.contains("Equation (2)"), "{text}");
        assert!(text.contains("c &= d \\label{eq:two}"), "{text}");
        assert!(text.contains("Page 2"), "{text}");
        // A section label.
        let text = hover_text(&editor, "\\cref{sec:intro", 7);
        assert!(text.contains("Section 1"), "{text}");
        // The source lines follow the live text, capped at 8 lines.
        let buffer = editor.buffer();
        let mut at = editor
            .iter_near(offset_of(&editor, "Statement", 0))
            .unwrap();
        buffer.insert(
            &mut at,
            "Inserted line 1.\nInserted line 2.\nInserted line 3.\n\
             Inserted line 4.\nInserted line 5.\nInserted line 6.\n",
        );
        let text = hover_text(&editor, "\\ref{thm:main}", 6);
        assert!(text.contains("Inserted line 1."), "{text}");
        assert!(!text.contains("\\end{theorem}"), "eight lines: {text}");
        // An undefined reference says so.
        let text = hover_text(&editor, "\\ref{sec:undefined}", 6);
        assert!(
            text.contains("Undefined reference ‘sec:undefined’"),
            "{text}"
        );
    }

    fn hover_closed_file() {
        let f = fixture("hover-closed");
        let editor = f.open("main.tex");
        f.wait_index();
        // The chapter is not open: its lines are read from disk (a pending content).
        let content = hover_at(&editor, "\\ref{sec:ch}", 6, Trigger::Pointer).unwrap();
        assert!(matches!(content, HoverContent::Pending(_)));
        let text = content_text(content);
        assert!(text.contains("Section 2"), "{text}");
        assert!(text.contains("Chapter"), "{text}");
        assert!(text.contains("\\section{Chapter}\\label{sec:ch}"), "{text}");
        assert!(text.contains("Back to Theorem~\\ref{thm:main}"), "{text}");
        assert!(
            text.contains(&common::shown("chapters/ch1.tex:1")),
            "{text}"
        );
    }

    fn hover_names() {
        let f = fixture("hover-names");
        let editor = f.open("main.tex");
        f.wait_index();
        // A label: number, page and uses.
        let text = hover_text(&editor, "\\label{eq:one}", 8);
        assert!(text.contains("Equation (1)"), "{text}");
        assert!(text.contains("Page 1"), "{text}");
        assert!(text.contains("Referenced 4 times"), "{text}");
        let text = hover_text(&editor, "\\label{eq:two}", 8);
        assert!(text.contains("Referenced 2 times"), "{text}");
        let text = hover_text(&editor, "\\label{sec:intro}", 8);
        assert!(text.contains("Referenced once"), "{text}");
        // A citation: authors, year, title (TeX turned into text), type and place.
        let text = hover_text(&editor, "{knuth, missing}", 2);
        assert!(text.contains("Knuth, Donald E."), "{text}");
        assert!(text.contains("1984"), "{text}");
        assert!(text.contains("The TeXbook"), "{text}");
        assert!(text.contains("book · refs.bib:1"), "{text}");
        let view = editor.view().clone();
        snapshots(&f, "j-hover-cite", || {
            hover::hide(&view);
            assert!(hover::show_at(
                &editor,
                offset_of(&editor, "{knuth, missing}", 2),
                Trigger::Pointer
            ));
            common::pump_until(labels_common::TIMEOUT, || {
                hover::shown_widget(&view).is_some()
            });
        });
        hover::hide(&view);
        // A key no entry has.
        let text = hover_text(&editor, "knuth, missing}", 8);
        assert!(text.contains("No entry ‘missing’"), "{text}");
        assert!(text.contains("refs.bib"), "{text}");
        // Plain text, a LaTeX command: nothing.
        assert!(hover_at(&editor, "Statement", 2, Trigger::Pointer).is_none());
        assert!(hover_at(&editor, "\\section{Intro}", 2, Trigger::Pointer).is_none());
    }

    fn hover_macro() {
        let f = fixture_with("hover-macro", |c| c.preview.math_hover = true);
        let editor = f.open("main.tex");
        f.wait_index();
        // In math, the pointer leaves the formula to the math preview (WP3.2's provider does not
        // answer); the keyboard (`K`) shows the definition.
        assert!(own_hover(&f, &editor, "$\\cF \\cong", 2, Trigger::Pointer).is_none());
        let text = content_text(hover_at(&editor, "$\\cF \\cong", 2, Trigger::Keyboard).unwrap());
        assert!(text.contains("\\cF"), "{text}");
        assert!(text.contains("\\newcommand{\\cF}{\\mathcal{F}}"), "{text}");
        assert!(text.contains("main.tex:4"), "{text}");
        let view = editor.view().clone();
        snapshots(&f, "j-hover-macro", || {
            hover::hide(&view);
            assert!(hover::show_at(
                &editor,
                offset_of(&editor, "$\\cF \\cong", 2),
                Trigger::Keyboard
            ));
            common::pump_until(labels_common::TIMEOUT, || {
                hover::shown_widget(&view).is_some()
            });
        });
        hover::hide(&view);
        let text = content_text(hover_at(&editor, "\\Hom(A,B)", 2, Trigger::Keyboard).unwrap());
        assert!(text.contains("math operator"), "{text}");
        assert!(text.contains("\\DeclareMathOperator{\\Hom}{Hom}"), "{text}");
        // Outside math the pointer shows it too.
        let buffer = editor.buffer();
        let mut end = buffer.end_iter();
        buffer.insert(&mut end, "Text \\cF here.\n");
        common::pump_until(labels_common::TIMEOUT, || {
            editor.document().has_line_states()
        });
        let text = hover_text(&editor, "Text \\cF", 6);
        assert!(text.contains("\\newcommand{\\cF}{\\mathcal{F}}"), "{text}");
        // With the math preview off, the pointer shows definitions in math too.
        let mut config = (*f.state.config.get()).clone();
        config.preview.math_hover = false;
        f.state.set_config(Rc::new(config));
        assert!(own_hover(&f, &editor, "$\\cF \\cong", 2, Trigger::Pointer).is_some());
    }

    fn hover_popover() {
        let f: Fixture = fixture("hover-popover");
        let editor = f.open("main.tex");
        f.wait_index();
        let at = offset_of(&editor, "\\ref{thm:main}", 6);
        assert!(hover::show_at(&editor, at, Trigger::Pointer));
        let view = editor.view().clone();
        common::pump_until(labels_common::TIMEOUT, || {
            hover::shown_widget(&view).is_some_and(|w| !w.is::<adw::Spinner>())
        });
        let widget = hover::shown_widget(&view).unwrap();
        assert!(text_of(&widget).contains("Theorem 1.1"));
        snapshots(&f, "j-hover-source", || {
            hover::hide(&view);
            assert!(hover::show_at(&editor, at, Trigger::Pointer));
            common::pump_until(labels_common::TIMEOUT, || {
                hover::shown_widget(&view).is_some()
            });
        });
        // The popover points at the name and never takes the focus.
        let (range, trigger) = hover::shown_range(&view).unwrap();
        assert_eq!(trigger, Trigger::Pointer);
        assert_eq!(&editor.document().text()[range], "thm:main");
        assert!(!hover::popover(&view).unwrap().has_focus());
        hover::hide(&view);
        common::pump_for(Duration::from_millis(20));
        assert!(!hover::is_shown(&view));
    }

    /// A view that goes with a popover still on it (the hover's stays as long as the view) lets the
    /// popover go first: GtkTextView's own dispose loops forever on a child it did not add.
    fn popover_goes_with_its_view() {
        let view: TexView = gtk::glib::Object::new();
        let popover = gtk::Popover::new();
        view.adopt_popover(&popover);
        drop(view);
        assert!(popover.parent().is_none());
    }

    /// How many `destroy` handlers `object` (a widget) has.
    fn destroy_handlers(object: &glib::Object) -> u32 {
        use glib::gobject_ffi::{
            G_SIGNAL_MATCH_ID, g_signal_handlers_block_matched, g_signal_handlers_unblock_matched,
        };
        use glib::translate::{IntoGlib as _, ToGlibPtr as _};
        let signal =
            glib::subclass::signal::SignalId::lookup("destroy", gtk::Widget::static_type())
                .unwrap()
                .into_glib();
        use std::ptr::null_mut;
        // SAFETY: a live object and its own signal; blocking and unblocking every handler of the
        // signal counts them and leaves them as they were.
        unsafe {
            let instance = object.to_glib_none().0;
            let mask = G_SIGNAL_MATCH_ID;
            let n = g_signal_handlers_block_matched(
                instance,
                mask,
                signal,
                0,
                null_mut(),
                null_mut(),
                null_mut(),
            );
            g_signal_handlers_unblock_matched(
                instance,
                mask,
                signal,
                0,
                null_mut(),
                null_mut(),
                null_mut(),
            );
            n
        }
    }

    /// The crop shown in a hover's widget, if any.
    fn crop_of(widget: &gtk::Widget) -> Option<gtk::Widget> {
        if widget.type_().name() == "LemmaCropView" {
            return Some(widget.clone());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(found) = crop_of(&c) {
                return Some(found);
            }
            child = c.next_sibling();
        }
        None
    }

    fn hover_crop() {
        let f = proj_fixture("hover-crop");
        let editor = f.open("main.tex");
        let build = f.state.build.get().unwrap();
        block_on(build.show_existing_pdf()).expect("the fixture's PDF");
        let pdf = f.state.pdf.get().unwrap();
        common::pump_until(labels_common::TIMEOUT, || pdf.pdf().is_some());
        lemma_app::editor::completion::refresh_project(&f.state);
        let state = f.state.clone();
        common::pump_until(labels_common::TIMEOUT, || {
            !lemma_app::editor::completion::project_busy(&state)
                && state
                    .workspace
                    .index
                    .borrow()
                    .aux
                    .labels
                    .contains_key("eq:cocycle")
        });
        let view = editor.view().clone();
        let show = || {
            hover::hide(&view);
            let at = offset_of(&editor, "\\eqref{eq:cocycle}", 8);
            editor.place_cursor_at(at);
            editor
                .view()
                .scroll_to_mark(&editor.buffer().get_insert(), 0.0, true, 0.0, 0.8);
            assert!(block_on(lemma_app::testmode::wait_for_frames(
                &f.state.window,
                1
            )));
            assert!(hover::show_at(&editor, at, Trigger::Pointer));
            common::pump_until(labels_common::TIMEOUT, || {
                hover::shown_widget(&view).is_some_and(|w| crop_of(&w).is_some())
            });
        };
        show();
        // The crop replaces the source lines: the equation's region of page 2, at 1.4 px per pt.
        let widget = hover::shown_widget(&view).unwrap();
        let crop = crop_of(&widget).unwrap();
        assert_eq!(crop.tooltip_text().as_deref(), Some("Page 2 of the PDF"));
        let (_, natural, _, _) = crop.measure(gtk::Orientation::Vertical, -1);
        assert!((15..120).contains(&natural), "one display line: {natural}");
        let text = text_of(&widget);
        assert!(text.contains("Equation (1)"), "{text}");
        assert!(lemma_app::labels::crop_worker_running(&f.state));
        snapshots(&f, "j-hover-crop", show);
        // A worker started again after a stop (IDLE_STOP without hovers) leaves no handler on the
        // window behind: one while a worker runs, none once it stopped.
        let window = f.state.window.upcast_ref::<glib::Object>();
        let running = destroy_handlers(window);
        for _ in 0..3 {
            lemma_app::labels::stop_crop_worker(&f.state);
            assert!(!lemma_app::labels::crop_worker_running(&f.state));
            assert_eq!(destroy_handlers(window), running - 1);
            show();
            assert!(lemma_app::labels::crop_worker_running(&f.state));
            assert_eq!(destroy_handlers(window), running);
        }
        // A label the PDF does not have yet (written after the build): the source lines stay.
        let buffer = editor.buffer();
        let mut end = editor
            .iter_near(offset_of(&editor, "\\printbibliography", 0))
            .unwrap();
        buffer.insert(
            &mut end,
            "\\begin{equation}\\label{eq:new}\nx = y\n\\end{equation}\n\\eqref{eq:new}\n",
        );
        lemma_app::editor::completion::refresh_project(&f.state);
        common::pump_until(labels_common::TIMEOUT, || {
            !lemma_app::editor::completion::project_busy(&state)
                && lemma_app::labels::scan::find_label(&state.workspace.index.borrow(), "eq:new")
                    .is_some()
        });
        hover::hide(&view);
        let at = offset_of(&editor, "\\eqref{eq:new}", 8);
        editor.place_cursor_at(at);
        editor
            .view()
            .scroll_to_mark(&editor.buffer().get_insert(), 0.0, true, 0.0, 0.8);
        assert!(block_on(lemma_app::testmode::wait_for_frames(
            &f.state.window,
            1
        )));
        assert!(hover::show_at(&editor, at, Trigger::Pointer));
        common::pump_until(labels_common::TIMEOUT, || {
            hover::shown_widget(&view).is_some_and(|w| !w.is::<adw::Spinner>())
        });
        let widget = hover::shown_widget(&view).unwrap();
        assert!(crop_of(&widget).is_none());
        assert!(text_of(&widget).contains("x = y"));
        // While the document differs from what was built, its lines are not the PDF's: no crop
        // for the built label either.
        hover::hide(&view);
        let at = offset_of(&editor, "\\eqref{eq:cocycle}", 8);
        editor.place_cursor_at(at);
        editor
            .view()
            .scroll_to_mark(&editor.buffer().get_insert(), 0.0, true, 0.0, 0.8);
        assert!(block_on(lemma_app::testmode::wait_for_frames(
            &f.state.window,
            1
        )));
        assert!(hover::show_at(&editor, at, Trigger::Pointer));
        common::pump_until(labels_common::TIMEOUT, || {
            hover::shown_widget(&view).is_some_and(|w| !w.is::<adw::Spinner>())
        });
        let widget = hover::shown_widget(&view).unwrap();
        assert!(crop_of(&widget).is_none());
        assert!(text_of(&widget).contains("\\begin{equation}\\label{eq:cocycle}"));
        // The worker goes (after a while without crops; here at once).
        lemma_app::labels::stop_crop_worker(&f.state);
        assert!(!lemma_app::labels::crop_worker_running(&f.state));
    }
}
