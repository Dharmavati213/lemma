//! WP5.5: image paste and drops (`paste.rs`), templates and CLAUDE.md (`templates.rs`), BibTeX
//! import (`bibimport.rs`) and auto-save (`autosave.rs`).
//!
//! Windows get no `Paths` and `LEMMA_CONFIG` is never read: nothing touches the user's
//! configuration or state. The BibTeX import never reaches the network: `LEMMA_DOI_URL` and
//! `LEMMA_ARXIV_URL` point at a fake server on 127.0.0.1 started by `main`.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_qol`.

mod common;

use adw::prelude::*;
use lemma_app::agent::AgentState;
use lemma_app::editor::Editor;
use lemma_app::review_ui::{self, Decision};
use lemma_app::window::WindowState;
use lemma_app::workspace::{Workspace, normalize};
use lemma_app::{autosave, bibimport, paste, saver, templates};
use lemma_config::{Autosave, Config};
use lemma_core::ProjectRoot;
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

/// Requests the fake server answered.
static REQUESTS: AtomicUsize = AtomicUsize::new(0);

/// Gate that holds `/10.5555/slow` and `/10.5555/slower` responses until the test finishes
/// closing the dialog, window, or tab.
fn slow_gate() -> &'static (Mutex<bool>, Condvar) {
    static GATE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
    GATE.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

struct SlowGate;

impl SlowGate {
    fn hold() -> Self {
        let (lock, _) = slow_gate();
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        Self
    }
}

impl Drop for SlowGate {
    fn drop(&mut self) {
        let (lock, cvar) = slow_gate();
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
        cvar.notify_all();
    }
}

fn wait_slow_gate() {
    let (lock, cvar) = slow_gate();
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _ = cvar.wait_timeout_while(guard, TIMEOUT, |held| *held);
}

fn main() -> ExitCode {
    qol_improvements::isolate_environment();
    let base = fake_server();
    // SAFETY: no other thread reads the environment yet (the server thread does not).
    unsafe {
        std::env::set_var(bibimport::DOI_URL_ENV, &base);
        std::env::set_var(bibimport::ARXIV_URL_ENV, format!("{base}/api/query"));
    }
    let mut tests: Vec<common::Test> = vec![
        ("image_paste_saves_a_png_and_inserts_it", image_paste),
        ("text_paste_is_unchanged", text_paste),
        ("drops_insert_relative_commands", drops),
        ("templates_create_files_and_open_main", templates_dialog),
        ("templates_build_every_file", templates_files),
        ("project_instructions_are_inferred_and_kept", instructions),
        ("citations_are_appended_as_hunks", citations),
        (
            "citations_keep_the_encoding_of_their_file",
            citations_latin1,
        ),
        (
            "citations_that_fail_leave_no_new_file",
            citations_fail_cleanly,
        ),
        ("citation_dialog_reports_errors", citation_dialog),
        (
            "citation_dialog_closed_while_fetching_adds_nothing",
            citation_dialog_closed,
        ),
        (
            "citation_window_closed_while_fetching_adds_nothing",
            citation_window_closed,
        ),
        (
            "citation_after_a_discarded_bib_tab_reads_the_file",
            citation_bib_tab_discarded,
        ),
        ("autosave_idle_waits_for_agent_turns", autosave_idle),
        ("autosave_focus_and_off", autosave_focus),
        (
            "autosave_never_writes_discarded_changes",
            autosave_after_discard,
        ),
        (
            "autosave_waits_for_the_discard_of_a_reviewed_document",
            autosave_during_discard,
        ),
        (
            "autosave_of_several_documents_builds_once",
            autosave_builds_once,
        ),
        ("regress5_markup_plain_text", regress5_markup),
        ("regress5_drops_go_on_their_own_lines", regress5_drops),
        (
            "regress5_template_outside_the_project_opens_a_new_window",
            regress5_template_elsewhere,
        ),
    ];
    tests.extend_from_slice(qol_improvements::TESTS);
    tests.push(("mathematician_chaos_workflow_bot", math_chaos::run));
    common::run(&tests)
}

const TIMEOUT: Duration = Duration::from_secs(20);

const CROSSREF: &str = " @article{Grothendieck_1957, title={Sur quelques points d’algèbre homologique, I}, volume={9}, DOI={10.2748/tmj/1178244839}, journal={Tohoku Mathematical Journal}, author={Grothendieck, Alexander}, year={1957}, month=jan, pages={119–221} }\n";

const SLOW: &str =
    "@article{Slow_2020, title={Slow}, DOI={10.5555/slow}, author={Slow, Sam}, year={2020}}\n";

const SLOWER: &str = "@article{Slower_2021, title={Slower}, DOI={10.5555/slower}, author={Slower, \
                      Sue}, year={2021}}\n";

const ATOM: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
  <entry>
    <id>http://arxiv.org/abs/2301.01234v2</id>
    <published>2023-01-03T18:00:00Z</published>
    <title>Stacks for
      Everyone</title>
    <author><name>Ada Lovelace</name></author>
    <arxiv:primary_category term="math.AG" scheme="http://arxiv.org/schemas/atom"/>
  </entry>
</feed>"#;

/// Serves the DOI `10.2748/tmj/1178244839` (via a redirect, as doi.org does) and the arXiv ID
/// `2301.01234`; everything else is a 404.
fn fake_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let redirect = format!("{base}/crossref/tmj");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            let _ = reader.read_line(&mut request);
            let mut accept = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if line.to_ascii_lowercase().starts_with("accept:") {
                    accept = line.trim().to_owned();
                }
            }
            REQUESTS.fetch_add(1, Ordering::SeqCst);
            let path = request.split_whitespace().nth(1).unwrap_or("").to_owned();
            let (status, extra, body) = match path.as_str() {
                "/10.2748/tmj/1178244839" => (302, format!("Location: {redirect}\r\n"), ""),
                // A slow answer, held until the test cancels/closes the dialog.
                "/10.5555/slow" => {
                    wait_slow_gate();
                    (200, String::new(), SLOW)
                }
                // Held until the test closes the window or discards the `.bib` tab.
                "/10.5555/slower" => {
                    wait_slow_gate();
                    (200, String::new(), SLOWER)
                }
                "/crossref/tmj" if accept.contains("x-bibtex") => (200, String::new(), CROSSREF),
                p if p.starts_with("/api/query?id_list=2301.01234") => (200, String::new(), ATOM),
                _ => (404, String::new(), "not found"),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.flush();
            let _ = stream.read(&mut [0; 1]);
        }
    });
    base
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    glib::MainContext::default().block_on(f)
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (file, text) in files {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn window_with(root: &Path, configure: impl FnOnce(&mut Config)) -> Rc<WindowState> {
    let mut config = Config::default();
    config.build.on_save = false;
    config.spell.enabled = false;
    config.history.enabled = false;
    configure(&mut config);
    let ws = Workspace::new(ProjectRoot::new(root).unwrap());
    let state = WindowState::new(&common::application(), Rc::new(config), None, ws, true);
    state.window.set_default_size(1000, 700);
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    state
}

fn window(root: &Path) -> Rc<WindowState> {
    window_with(root, |_| {})
}

fn open(state: &Rc<WindowState>, path: &Path) -> Rc<Editor> {
    block_on(state.open_file(path)).expect("open")
}

fn text_of(editor: &Editor) -> String {
    editor.document().text()
}

fn close(state: &Rc<WindowState>) {
    for editor in state.editors() {
        state.close_editor(&editor, true);
    }
    state.window.destroy();
    common::pump_for(Duration::from_millis(30));
}

// ----- paste and drops -----

fn red_texture() -> gdk::Texture {
    let pixels: Vec<u8> = [255u8, 0, 0, 255].repeat(6);
    gdk::MemoryTexture::new(
        3,
        2,
        gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from(&pixels),
        12,
    )
    .upcast()
}

fn image_paste() {
    let root = common::temp_dir("paste");
    write(
        &root,
        &[("doc/main.tex", "Before\n"), ("doc/figures/fig-1.png", "")],
    );
    let state = window(&root);
    let editor = open(&state, &root.join("doc/main.tex"));
    editor.place_cursor_at(7);
    let view = editor.view();
    view.clipboard().set_texture(&red_texture());

    // A taken name is refused; Cancel inserts and writes nothing.
    view.emit_paste_clipboard();
    common::pump_until(TIMEOUT, || paste::name_prompt(&state).is_some());
    let (dialog, entry) = paste::name_prompt(&state).unwrap();
    assert_eq!(entry.text(), "fig-2", "the first free number");
    assert!(dialog.is_response_enabled(paste::RESPONSE_SAVE));
    entry.set_text("fig-1");
    assert!(!dialog.is_response_enabled(paste::RESPONSE_SAVE));
    entry.set_text("a b");
    assert!(!dialog.is_response_enabled(paste::RESPONSE_SAVE));
    dialog.close();
    common::pump_until(TIMEOUT, || paste::name_prompt(&state).is_none());
    common::pump_for(Duration::from_millis(50));
    assert_eq!(text_of(&editor), "Before\n");

    // Save: figures/plot.png (a real PNG) and the \includegraphics where the cursor was.
    view.emit_paste_clipboard();
    common::pump_until(TIMEOUT, || paste::name_prompt(&state).is_some());
    let (dialog, entry) = paste::name_prompt(&state).unwrap();
    entry.set_text("plot.png");
    // Save is the default response (what Enter in the entry activates in a focused window;
    // the offscreen window never has the focus, so the test clicks it).
    let save = dialog
        .default_widget()
        .and_downcast::<gtk::Button>()
        .expect("Save");
    save.emit_clicked();
    let png = root.join("doc/figures/plot.png");
    common::pump_until(TIMEOUT, || text_of(&editor).contains("includegraphics"));
    assert_eq!(
        text_of(&editor),
        "Before\n\\includegraphics[width=0.8\\textwidth]{figures/plot}"
    );
    let saved = gdk::Texture::from_filename(&png).expect("a PNG");
    assert_eq!((saved.width(), saved.height()), (3, 2));
    // One undo step.
    editor.buffer().undo();
    assert_eq!(text_of(&editor), "Before\n");
    close(&state);
}

fn text_paste() {
    let root = common::temp_dir("paste-text");
    write(&root, &[("main.tex", "x\n")]);
    let state = window(&root);
    let editor = open(&state, &root.join("main.tex"));
    editor.place_cursor_at(0);
    let clipboard = editor.view().clipboard();
    clipboard.set_text("hello ");
    assert!(!paste::clipboard_has_image(&clipboard.formats()));
    editor.view().emit_paste_clipboard();
    common::pump_until(TIMEOUT, || text_of(&editor) == "hello x\n");
    assert!(paste::name_prompt(&state).is_none());
    clipboard.set_texture(&red_texture());
    assert!(paste::clipboard_has_image(&clipboard.formats()));
    close(&state);
}

fn drops() {
    let root = common::temp_dir("drops");
    write(
        &root,
        &[
            (
                "main.tex",
                "\\documentclass{book}\n\\begin{document}\n\\end{document}\n",
            ),
            ("chapters/one.tex", "A\n"),
            ("chapters/two.tex", ""),
            ("img/plot.png", ""),
            ("refs.bib", ""),
            ("notes.txt", ""),
        ],
    );
    let state = window(&root);
    let editor = open(&state, &root.join("chapters/one.tex"));
    let has_drop_target = editor
        .view()
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .any(|c| c.is::<gtk::DropTarget>());
    assert!(has_drop_target, "the view takes file drops");
    let files: Vec<PathBuf> = ["img/plot.png", "chapters/two.tex", "refs.bib", "notes.txt"]
        .iter()
        .map(|f| root.join(f))
        .collect();
    assert!(paste::drop_files(&state, &editor, &files, 2));
    assert_eq!(
        text_of(&editor),
        "A\n\\includegraphics[width=0.8\\textwidth]{../img/plot.png}\n\\input{two}\n\
         \\bibliography{../refs}"
    );
    editor.buffer().undo();
    assert_eq!(text_of(&editor), "A\n");
    assert!(!paste::drop_files(
        &state,
        &editor,
        &[root.join("notes.txt")],
        0
    ));
    // With biblatex in an open document, a .bib file becomes \addbibresource. Opening
    // main.tex makes it the window's main document (the one its PDF is looked for), whose
    // directory the paths of the files below it are then relative to.
    let main = open(&state, &root.join("main.tex"));
    common::pump_until(TIMEOUT, || {
        state.build.get().and_then(|b| b.root())
            == lemma_core::canonicalize(root.join("main.tex")).ok()
    });
    main.buffer().set_text("\\usepackage{biblatex}\n");
    assert!(paste::drop_files(
        &state,
        &editor,
        &[root.join("refs.bib")],
        0
    ));
    assert_eq!(text_of(&editor), "\\addbibresource{refs.bib}\nA\n");
    close(&state);
}

// ----- templates and CLAUDE.md -----

fn templates_dialog() {
    let root = common::temp_dir("templates");
    let state = window(&root);
    assert!(
        state
            .window
            .lookup_action(templates::TEMPLATE_ACTION)
            .is_some()
    );
    assert!(
        state
            .window
            .lookup_action(templates::INSTRUCTIONS_ACTION)
            .is_some()
    );
    assert!(state.window.lookup_action(bibimport::ACTION).is_some());
    let menu = &state.header.menu_files;
    let actions: Vec<String> = (0..menu.n_items())
        .filter_map(|i| {
            menu.item_attribute_value(i, "action", None)
                .and_then(|v| v.get::<String>())
        })
        .collect();
    for action in [
        "win.new-from-template",
        "win.add-citation",
        "win.create-project-instructions",
    ] {
        assert!(
            actions.iter().any(|a| a == action),
            "{action} in {actions:?}"
        );
    }

    templates::show(&state);
    let d = templates::dialog(&state).expect("the dialog");
    assert_eq!(d.selected().id, "amsart");
    assert!(!d.create_button.is_sensitive(), "no folder yet");
    assert!(d.select("thesis"));
    assert!(!d.select("letter"));
    let target = root.join("thesis");
    d.set_folder(&target);
    assert!(d.create_button.is_sensitive());
    d.create();
    let main = normalize(&target.join("main.tex"));
    common::pump_until(TIMEOUT, || {
        state
            .active_editor()
            .is_some_and(|e| e.document().path() == main)
    });
    assert!(templates::dialog(&state).is_none(), "closed after creating");
    for file in [
        "macros.tex",
        "chapters/introduction.tex",
        "chapters/preliminaries.tex",
        "references.bib",
    ] {
        assert!(target.join(file).is_file(), "{file}");
    }
    assert_eq!(
        state.workspace.root().path(),
        normalize(&target),
        "the new project"
    );

    // Never over existing files: the dialog says so and writes nothing.
    std::fs::write(target.join("macros.tex"), "mine").unwrap();
    templates::show(&state);
    let d = templates::dialog(&state).unwrap();
    d.select("minimal");
    d.set_folder(&target);
    let before = std::fs::read_to_string(&main).unwrap();
    d.create();
    common::pump_until(TIMEOUT, || d.error_text().is_some());
    assert!(
        d.error_text().unwrap().contains("main.tex already exists"),
        "{:?}",
        d.error_text()
    );
    assert_eq!(std::fs::read_to_string(&main).unwrap(), before);
    assert_eq!(
        std::fs::read_to_string(target.join("macros.tex")).unwrap(),
        "mine"
    );
    d.dialog.close();
    close(&state);
}

fn templates_files() {
    let root = common::temp_dir("templates-files");
    for t in templates::TEMPLATES {
        let dir = root.join(t.id);
        let main = templates::create(t, &dir).unwrap();
        assert_eq!(main, dir.join("main.tex"));
        for (file, text) in t.files {
            assert_eq!(std::fs::read_to_string(dir.join(file)).unwrap(), *text);
        }
    }
    // All or nothing.
    let dir = root.join("partial");
    write(&dir, &[("references.bib", "x")]);
    let err = templates::create(templates::template("article").unwrap(), &dir).unwrap_err();
    assert!(err.contains("references.bib already exists"), "{err}");
    assert!(!dir.join("main.tex").exists());
    // The thesis's conventions as CLAUDE.md sees them.
    let facts = templates::infer(&root.join("thesis"));
    assert_eq!(facts.main.as_deref(), Some(Path::new("main.tex")));
    assert_eq!(facts.class.as_deref(), Some("book"));
    assert_eq!(facts.bibliography.as_deref(), Some("biblatex with Biber"));
    assert_eq!(facts.macros, [PathBuf::from("macros.tex")]);
    assert_eq!(facts.language.as_deref(), Some("English"));
}

fn instructions() {
    let root = common::temp_dir("instructions");
    write(
        &root,
        &[
            (
                "paper.tex",
                "% !TEX program = lualatex\n\\documentclass{amsart}\n\
                 \\usepackage[british]{babel}\n\\input{notation}\n\
                 \\begin{document}\n\\cite{x}\n\\bibliographystyle{amsalpha}\n\
                 \\bibliography{lit/refs}\n\\end{document}\n",
            ),
            (
                "notation.tex",
                "\\newcommand{\\A}{\\mathbb{A}}\n\\DeclareMathOperator{\\Spec}{Spec}\n\
                 \\newcommand{\\cO}{\\mathcal{O}}\n",
            ),
            ("lit/refs.bib", "@book{x, title = {X}}\n"),
            ("old/draft.tex", "\\section{Old}\n"),
        ],
    );
    let state = window(&root);
    assert!(block_on(templates::create_project_instructions(&state)).unwrap());
    let path = root.join("CLAUDE.md");
    let text = std::fs::read_to_string(&path).unwrap();
    for expected in [
        "Main document: `paper.tex` (class `amsart`).",
        "Engine: LuaLaTeX, run through latexmk.",
        "- BibTeX, style `amsalpha`.",
        "Entries: `lit/refs.bib`.",
        "Macros are defined in `notation.tex`.",
        "written in British English",
        "only through Lemma's tools (`mcp__lemma__edit`, `mcp__lemma__write`)",
    ] {
        assert!(text.contains(expected), "{expected:?} in\n{text}");
    }
    let editor = state.active_editor().expect("CLAUDE.md is open");
    assert_eq!(editor.document().path(), normalize(&path));
    assert_eq!(editor.document().text(), text);

    // Never overwritten: the existing file is opened instead.
    std::fs::write(&path, "my own instructions\n").unwrap();
    close(&state);
    let state = window(&root);
    assert!(!block_on(templates::create_project_instructions(&state)).unwrap());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "my own instructions\n"
    );
    assert_eq!(
        state.active_editor().unwrap().document().path(),
        normalize(&path)
    );
    close(&state);
}

// ----- BibTeX import -----

fn citations() {
    let root = common::temp_dir("citations");
    let bib_text = "@book{old, title = {Old}}\n";
    write(&root, &[("main.tex", "See .\n"), ("refs.bib", bib_text)]);
    let state = window(&root);
    let editor = open(&state, &root.join("main.tex"));
    editor.place_cursor_at(4);
    let bib = root.join("refs.bib");

    let added = block_on(bibimport::add_citation(
        &state,
        "https://doi.org/10.2748/tmj/1178244839",
        &bib,
        Some(&editor),
    ))
    .unwrap();
    assert_eq!(added.key, "grothendieck1957quelques");
    assert!(added.appended);
    assert_eq!(text_of(&editor), "See \\cite{grothendieck1957quelques}.\n");
    let on_disk = std::fs::read_to_string(&bib).unwrap();
    assert!(
        on_disk.starts_with(&format!(
            "{bib_text}\n@article{{grothendieck1957quelques,\n"
        )),
        "{on_disk}"
    );
    assert!(
        on_disk.contains("  doi     = {10.2748/tmj/1178244839},\n"),
        "{on_disk}"
    );
    let doc = state
        .workspace
        .get(&normalize(&bib))
        .expect("the .bib document");
    assert_eq!(review_ui::hunk_count(&doc), 1, "one reviewable hunk");
    // The banner names the change: it said "Claude changed …".
    state.review.get().unwrap().refresh();
    assert_eq!(state.banner.title(), "Add Citation · 1 file · 1 hunk");

    // Already there: nothing is fetched or appended, the key is reused.
    let requests = REQUESTS.load(Ordering::SeqCst);
    let again = block_on(bibimport::add_citation(
        &state,
        "10.2748/TMJ/1178244839",
        &bib,
        None,
    ))
    .unwrap();
    assert_eq!(again.key, "grothendieck1957quelques");
    assert!(!again.appended);
    assert_eq!(REQUESTS.load(Ordering::SeqCst), requests);

    // arXiv into a second file; a taken key gets a suffix.
    write(
        &root,
        &[("more.bib", "@misc{lovelace2023stacks, title = {T}}")],
    );
    let more = root.join("more.bib");
    let added = block_on(bibimport::add_citation(
        &state,
        "arXiv:2301.01234v2",
        &more,
        None,
    ))
    .unwrap();
    assert_eq!(added.key, "lovelace2023stacksa");
    let text = std::fs::read_to_string(&more).unwrap();
    assert!(text.contains("\n\n@misc{lovelace2023stacksa,\n"), "{text}");
    assert!(text.contains("  eprint        = {2301.01234},\n"), "{text}");
    assert!(text.contains("  primaryclass  = {math.AG},\n"), "{text}");

    // Rejecting the hunk takes the entry out again.
    review_ui::decide_document(&state, &doc, Decision::Reject);
    common::pump_until(TIMEOUT, || doc.text() == bib_text);

    // A new .bib file is created as a new file under review.
    let fresh = root.join("sub/new.bib");
    std::fs::create_dir_all(fresh.parent().unwrap()).unwrap();
    let added = block_on(bibimport::add_citation(&state, "2301.01234", &fresh, None)).unwrap();
    assert!(added.appended);
    assert!(
        std::fs::read_to_string(&fresh)
            .unwrap()
            .starts_with("@misc{lovelace2023stacks,\n")
    );
    let doc = state.workspace.get(&normalize(&fresh)).unwrap();
    assert_eq!(review_ui::hunk_count(&doc), 1);
    close(&state);
}

/// A `.bib` file in Latin-1 (read as ISO-8859-15) stays in it: an entry it can hold is appended
/// in that encoding; one with characters it cannot hold (Crossref's ’ and –) is refused before
/// anything changes, with the reason.
fn citations_latin1() {
    let root = common::temp_dir("citations-latin1");
    write(&root, &[("main.tex", "See .\n")]);
    let bib = root.join("refs.bib");
    let latin1 = b"@book{old, title = {Caf\xe9}}\n".to_vec();
    std::fs::write(&bib, &latin1).unwrap();
    let state = window(&root);
    let added = block_on(bibimport::add_citation(&state, "2301.01234", &bib, None)).unwrap();
    assert!(added.appended);
    let bytes = std::fs::read(&bib).unwrap();
    assert!(bytes.starts_with(&latin1), "{bytes:?}");
    assert!(
        String::from_utf8_lossy(&bytes).contains("@misc{lovelace2023stacks,"),
        "{bytes:?}"
    );
    let doc = state.workspace.get(&normalize(&bib)).unwrap();
    assert_eq!(doc.charset().as_deref(), Some(saver::FALLBACK_CHARSET));
    let text = doc.text();
    let requests = REQUESTS.load(Ordering::SeqCst);
    let refused = block_on(bibimport::add_citation(
        &state,
        "10.2748/tmj/1178244839",
        &bib,
        None,
    ))
    .unwrap_err();
    assert!(REQUESTS.load(Ordering::SeqCst) > requests, "fetched");
    assert_eq!(
        refused,
        "Nothing was added: refs.bib is in the ISO-8859-15 encoding, which cannot hold “’” and \
         “–” of the new entry"
    );
    assert_eq!(doc.text(), text);
    assert!(!doc.is_dirty());
    assert_eq!(review_ui::hunk_count(&doc), 1, "the first entry's");
    assert_eq!(std::fs::read(&bib).unwrap(), bytes);
    close(&state);
}

/// An import into a new `references.bib` that fails (the entry is not found, the file cannot be
/// made) leaves no document of it behind, and no file.
fn citations_fail_cleanly() {
    let root = common::temp_dir("citations-fail");
    write(&root, &[("main.tex", "")]);
    let state = window(&root);
    let bib = root.join("references.bib");
    let error = block_on(bibimport::add_citation(
        &state,
        "10.1000/missing",
        &bib,
        None,
    ))
    .unwrap_err();
    assert!(error.contains("No record found"), "{error}");
    assert!(state.workspace.get(&normalize(&bib)).is_none());
    assert!(!bib.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let locked = root.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let bib = locked.join("references.bib");
        let error =
            block_on(bibimport::add_citation(&state, "2301.01234", &bib, None)).unwrap_err();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            error.starts_with("Could not create references.bib: "),
            "{error}"
        );
        assert!(state.workspace.get(&normalize(&bib)).is_none());
        assert!(!bib.exists());
    }
    // The next import makes it.
    let added = block_on(bibimport::add_citation(&state, "2301.01234", &bib, None)).unwrap();
    assert!(added.appended);
    assert!(bib.exists());
    close(&state);
}

fn citation_dialog() {
    let root = common::temp_dir("citation-dialog");
    write(
        &root,
        &[
            ("main.tex", "\\bibliography{b}\n"),
            ("a.bib", ""),
            ("b.bib", ""),
        ],
    );
    let state = window(&root);
    let editor = open(&state, &root.join("main.tex"));
    editor.place_cursor_at(0);
    bibimport::show(&state);
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_some());
    let d = bibimport::citation_dialog(&state).unwrap();
    assert_eq!(
        d.bib(),
        Some(normalize(&root.join("b.bib"))),
        "the one main.tex names first"
    );
    assert!(d.cite_row.is_active());
    assert!(!d.add_button.is_sensitive());
    d.entry.set_text("not an id");
    assert!(!d.add_button.is_sensitive());
    d.entry.set_text("10.1000/missing");
    assert!(d.add_button.is_sensitive());
    d.add();
    assert!(d.is_busy());
    common::pump_until(TIMEOUT, || !d.is_busy());
    let error = d.error_text().expect("an error");
    assert!(
        error.contains("No record found for DOI 10.1000/missing"),
        "{error}"
    );
    assert!(bibimport::citation_dialog(&state).is_some(), "still open");
    assert_eq!(std::fs::read_to_string(root.join("b.bib")).unwrap(), "");

    d.entry.set_text("2301.01234");
    d.add();
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_none());
    assert!(
        std::fs::read_to_string(root.join("b.bib"))
            .unwrap()
            .contains("lovelace2023stacks")
    );
    assert_eq!(
        text_of(&editor),
        "\\cite{lovelace2023stacks}\\bibliography{b}\n"
    );
    close(&state);

    // Without a .bib file the dialog offers a new references.bib.
    let root = common::temp_dir("citation-dialog-new");
    write(&root, &[("main.tex", "")]);
    let state = window(&root);
    bibimport::show(&state);
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_some());
    let d = bibimport::citation_dialog(&state).unwrap();
    assert_eq!(d.bibs, [normalize(&root.join("references.bib"))]);
    assert!(!d.cite_row.is_sensitive(), "no document to cite in");
    d.dialog.close();
    close(&state);
}

/// Closing the dialog while the entry is fetched gives up on it: when the answer comes, nothing
/// is appended to the `.bib` and no `\cite` lands where the cursor happens to be by then.
fn citation_dialog_closed() {
    let root = common::temp_dir("citation-closed");
    write(&root, &[("main.tex", "\\bibliography{b}\n"), ("b.bib", "")]);
    let state = window(&root);
    let editor = open(&state, &root.join("main.tex"));
    editor.place_cursor_at(0);
    bibimport::show(&state);
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_some());
    let d = bibimport::citation_dialog(&state).unwrap();
    assert!(d.cite_row.is_active());
    let gate = SlowGate::hold();
    let before = REQUESTS.load(Ordering::SeqCst);
    d.entry.set_text("10.5555/slow");
    d.add();
    assert!(d.is_busy());
    common::pump_until(TIMEOUT, || REQUESTS.load(Ordering::SeqCst) > before);
    d.dialog.close();
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_none());
    // The user goes on typing elsewhere meanwhile.
    editor.place_cursor_at(text_of(&editor).len());
    drop(gate);
    common::pump_until(TIMEOUT, || !d.is_busy());
    common::pump_for(Duration::from_millis(100));
    assert_eq!(std::fs::read_to_string(root.join("b.bib")).unwrap(), "");
    assert_eq!(text_of(&editor), "\\bibliography{b}\n");
    close(&state);
}

/// A window that asks before it discards unsaved changes, as the user's windows do.
fn asking_window(root: &Path) -> Rc<WindowState> {
    let mut config = Config::default();
    config.build.on_save = false;
    config.spell.enabled = false;
    config.history.enabled = false;
    let ws = Workspace::new(ProjectRoot::new(root).unwrap());
    let state = WindowState::new(&common::application(), Rc::new(config), None, ws, false);
    state.window.set_default_size(1000, 700);
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    state
}

/// Answers the "Save changes?" alert shown over `state`'s window.
fn answer_save_changes(state: &WindowState, response: &str) {
    common::pump_until(TIMEOUT, || {
        state
            .window
            .visible_dialog()
            .is_some_and(|d| d.is::<adw::AlertDialog>())
    });
    let alert = state
        .window
        .visible_dialog()
        .and_then(|d| d.downcast::<adw::AlertDialog>().ok())
        .expect("Save changes?");
    alert.emit_by_name::<()>("response", &[&response]);
    alert.force_close();
}

/// Closing the window while the entry is fetched gives it up too, and the unsaved changes of the
/// `.bib` thrown away in "Save changes?" are not saved with it: the window's close first closes
/// the dialog (as its Escape would), and only the next one asks about the changes. (Destroying
/// the window without closing it would not tell the dialog; nothing in Lemma does that.)
fn citation_window_closed() {
    let root = common::temp_dir("citation-window-closed");
    write(&root, &[("main.tex", "\\bibliography{b}\n"), ("b.bib", "")]);
    let state = asking_window(&root);
    let bib = open(&state, &root.join("b.bib"));
    bib.place_cursor_at(0);
    type_text(&bib, "% thrown away\n");
    let editor = open(&state, &root.join("main.tex"));
    editor.place_cursor_at(0);
    drop((bib, editor));
    bibimport::show(&state);
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_some());
    let d = bibimport::citation_dialog(&state).unwrap();
    let gate = SlowGate::hold();
    let before = REQUESTS.load(Ordering::SeqCst);
    d.entry.set_text("10.5555/slower");
    d.add();
    assert!(d.is_busy());
    common::pump_until(TIMEOUT, || REQUESTS.load(Ordering::SeqCst) > before);
    // Closing the window closes the dialog first (libadwaita), which gives the entry up; the
    // window stays.
    state.window.close();
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_none());
    common::pump_for(Duration::from_millis(100));
    assert!(state.window.is_visible());
    assert!(state.window.visible_dialog().is_none(), "no Save Changes?");
    // Closed again: "Save changes?", and Discard.
    state.window.close();
    answer_save_changes(&state, "discard");
    common::pump_until(TIMEOUT, || !state.window.is_visible());
    drop(gate);
    common::pump_until(TIMEOUT, || !d.is_busy());
    common::pump_for(Duration::from_millis(100));
    assert_eq!(
        std::fs::read_to_string(root.join("b.bib")).unwrap(),
        "",
        "the discarded changes (or the entry) were saved"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("main.tex")).unwrap(),
        "\\bibliography{b}\n"
    );
    state.window.destroy();
}

/// The `.bib`'s tab closes while the entry is fetched, its unsaved changes discarded: the entry
/// is added to the file as it is on disk. The document the import had loaded, with the discarded
/// changes in it, was saved with the entry.
fn citation_bib_tab_discarded() {
    let root = common::temp_dir("citation-tab-discarded");
    let old = "@misc{old, title={Old}}\n";
    write(
        &root,
        &[("main.tex", "\\bibliography{b}\n"), ("b.bib", old)],
    );
    let state = asking_window(&root);
    let bib = open(&state, &root.join("b.bib"));
    bib.place_cursor_at(0);
    type_text(&bib, "% thrown away\n");
    let editor = open(&state, &root.join("main.tex"));
    editor.place_cursor_at(0);
    bibimport::show(&state);
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_some());
    let d = bibimport::citation_dialog(&state).unwrap();
    let gate = SlowGate::hold();
    let before = REQUESTS.load(Ordering::SeqCst);
    d.entry.set_text("10.5555/slower");
    d.add();
    assert!(d.is_busy());
    common::pump_until(TIMEOUT, || REQUESTS.load(Ordering::SeqCst) > before);
    let page = state.tab_view.page(bib.widget());
    drop(bib);
    state.tab_view.close_page(&page);
    answer_save_changes(&state, "discard");
    common::pump_until(TIMEOUT, || state.tab_view.n_pages() == 1);
    drop(gate);
    common::pump_until(TIMEOUT, || !d.is_busy());
    common::pump_for(Duration::from_millis(100));
    let saved = std::fs::read_to_string(root.join("b.bib")).unwrap();
    assert!(!saved.contains("thrown away"), "{saved}");
    assert!(
        saved.starts_with(old) && saved.contains("{10.5555/slower}"),
        "{saved}"
    );
    assert!(
        text_of(&editor).starts_with("\\cite{slower2021"),
        "{}",
        text_of(&editor)
    );
    drop(editor);
    for editor in state.editors() {
        state.close_editor(&editor, true);
    }
    state.window.destroy();
}

// ----- auto-save -----

fn type_text(editor: &Editor, text: &str) {
    let buffer = editor.buffer();
    buffer.insert_at_cursor(text);
}

fn autosave_idle() {
    let root = common::temp_dir("autosave-idle");
    write(&root, &[("main.tex", "a\n")]);
    let state = window_with(&root, |c| c.editor.autosave = Autosave::Idle);
    autosave::set_idle_delay(&state, Duration::from_millis(40));
    let path = root.join("main.tex");
    let editor = open(&state, &path);
    editor.place_cursor_at(0);
    type_text(&editor, "b");
    assert!(autosave::is_scheduled(&state));
    common::pump_until(TIMEOUT, || {
        std::fs::read_to_string(&path).unwrap() == "ba\n" && !editor.document().is_dirty()
    });

    // A file another program changed is not overwritten.
    let other_path = root.join("other.tex");
    std::fs::write(&other_path, "o\n").unwrap();
    let other = open(&state, &other_path);
    std::fs::write(&other_path, "theirs\n").unwrap();
    type_text(&other, "d");
    common::pump_for(Duration::from_millis(140));
    assert_eq!(std::fs::read_to_string(&other_path).unwrap(), "theirs\n");
    assert!(other.document().is_dirty());
    state.close_editor(&other, true);
    state.select_editor(&editor);

    // During an agent turn nothing is saved; the save follows the turn.
    let agent = state.agent_controller().unwrap().clone();
    agent.set_state(AgentState::Running { turn: 1 });
    type_text(&editor, "c");
    common::pump_for(Duration::from_millis(140));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "ba\n");
    assert!(autosave::is_deferred(&state));
    agent.set_state(AgentState::Idle);
    common::pump_until(TIMEOUT, || {
        std::fs::read_to_string(&path).unwrap() == "bca\n"
    });
    close(&state);
}

fn autosave_focus() {
    let root = common::temp_dir("autosave-focus");
    write(&root, &[("main.tex", "a\n")]);
    let state = window_with(&root, |c| c.editor.autosave = Autosave::Focus);
    autosave::set_idle_delay(&state, Duration::from_millis(40));
    let path = root.join("main.tex");
    let editor = open(&state, &path);
    editor.place_cursor_at(0);
    type_text(&editor, "b");
    assert!(
        !autosave::is_scheduled(&state),
        "focus mode has no idle timer"
    );
    common::pump_for(Duration::from_millis(140));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\n");
    autosave::focus_lost(&state);
    common::pump_until(TIMEOUT, || {
        std::fs::read_to_string(&path).unwrap() == "ba\n"
    });

    // Off: neither changes nor focus changes save.
    let mut config = (*state.config).clone();
    config.editor.autosave = Autosave::Off;
    state.set_config(Rc::new(config));
    type_text(&editor, "c");
    assert!(!autosave::is_scheduled(&state));
    autosave::focus_lost(&state);
    assert_eq!(autosave::save_now(&state), 0);
    common::pump_for(Duration::from_millis(140));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "ba\n");
    assert!(editor.document().is_dirty());
    close(&state);
}

/// Discard in "Save changes?" (and Vim's `:qa!`) throws the changes away: the window losing the
/// focus as it closes must not auto-save them after all.
fn autosave_after_discard() {
    let root = common::temp_dir("autosave-discard");
    write(&root, &[("main.tex", "a\n")]);
    let mut config = Config::default();
    config.build.on_save = false;
    config.spell.enabled = false;
    config.history.enabled = false;
    config.editor.autosave = Autosave::Focus;
    let ws = Workspace::new(ProjectRoot::new(&root).unwrap());
    // A window that asks before it discards changes, as the user's windows do.
    let state = WindowState::new(&common::application(), Rc::new(config), None, ws, false);
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    let path = root.join("main.tex");
    let editor = open(&state, &path);
    editor.place_cursor_at(0);
    type_text(&editor, "thrown away ");
    drop(editor);
    state.window.close();
    common::pump_until(TIMEOUT, || state.window.visible_dialog().is_some());
    let alert = state
        .window
        .visible_dialog()
        .and_then(|d| d.downcast::<adw::AlertDialog>().ok())
        .expect("Save changes?");
    alert.emit_by_name::<()>("response", &[&"discard"]);
    alert.force_close();
    common::pump_until(TIMEOUT, || !state.window.is_visible());
    common::pump_for(Duration::from_millis(140));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "a\n",
        "the discarded changes were saved"
    );
    state.window.destroy();

    // While "Save changes?" waits for an answer, nothing is saved by itself: Discard leaves the
    // file alone, and after Cancel the save comes.
    let root = common::temp_dir("autosave-asking");
    write(&root, &[("main.tex", "a\n"), ("other.tex", "o\n")]);
    let mut config = Config::default();
    config.build.on_save = false;
    config.spell.enabled = false;
    config.history.enabled = false;
    config.editor.autosave = Autosave::Idle;
    let ws = Workspace::new(ProjectRoot::new(&root).unwrap());
    let state = WindowState::new(&common::application(), Rc::new(config), None, ws, false);
    autosave::set_idle_delay(&state, Duration::from_millis(40));
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    let answer = |response: &str| {
        common::pump_until(TIMEOUT, || state.window.visible_dialog().is_some());
        let alert = state
            .window
            .visible_dialog()
            .and_then(|d| d.downcast::<adw::AlertDialog>().ok())
            .expect("Save changes?");
        alert.emit_by_name::<()>("response", &[&response]);
        alert.force_close();
    };
    let _other = open(&state, &root.join("other.tex"));
    let editor = open(&state, &root.join("main.tex"));
    editor.place_cursor_at(0);
    type_text(&editor, "x");
    let page = state.tab_view.page(editor.widget());
    state.tab_view.close_page(&page);
    common::pump_until(TIMEOUT, || state.window.visible_dialog().is_some());
    common::pump_for(Duration::from_millis(140));
    assert_eq!(
        std::fs::read_to_string(root.join("main.tex")).unwrap(),
        "a\n",
        "saved while the dialog asked"
    );
    answer("cancel");
    common::pump_until(TIMEOUT, || {
        std::fs::read_to_string(root.join("main.tex")).unwrap() == "xa\n"
    });
    type_text(&editor, "y");
    state.tab_view.close_page(&page);
    common::pump_until(TIMEOUT, || state.window.visible_dialog().is_some());
    common::pump_for(Duration::from_millis(140));
    answer("discard");
    common::pump_until(TIMEOUT, || state.tab_view.n_pages() == 1);
    common::pump_for(Duration::from_millis(140));
    assert_eq!(
        std::fs::read_to_string(root.join("main.tex")).unwrap(),
        "xa\n",
        "the discarded “y” was saved"
    );
    drop(editor);
    state.window.destroy();
}

/// Discard in "Save changes?" for a document under review reloads it from its file before its
/// tab closes, and auto-save waits for that too. It was let go as the dialog closed: an idle save
/// that came due during the reload wrote the discarded typing (which the reload then read back).
fn autosave_during_discard() {
    let root = common::temp_dir("autosave-discard-review");
    write(&root, &[("main.tex", "one\ntwo\n")]);
    let mut config = Config::default();
    config.build.on_save = false;
    config.spell.enabled = false;
    config.history.enabled = false;
    config.editor.autosave = Autosave::Idle;
    let ws = Workspace::new(ProjectRoot::new(&root).unwrap());
    let state = WindowState::new(&common::application(), Rc::new(config), None, ws, false);
    // The test runs the idle save itself, at every turn of the main loop.
    autosave::set_idle_delay(&state, Duration::from_secs(3600));
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    let path = root.join("main.tex");
    let editor = open(&state, &path);
    let reply = block_on(lemma_app::agent_edits::apply(
        &state.workspace,
        1,
        lemma_agent::EditorRequest::Edit {
            path: "main.tex".into(),
            old_string: "two".into(),
            new_string: "TWO".into(),
            replace_all: false,
        },
    ));
    assert!(!reply.is_error, "{reply:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\nTWO\n");
    editor.place_cursor_at(0);
    type_text(&editor, "thrown away ");
    let page = state.tab_view.page(editor.widget());
    drop(editor);
    state.tab_view.close_page(&page);
    answer_save_changes(&state, "discard");
    // What the idle timer does whenever it runs out, at every turn of the main loop: no save of
    // the document starts until its tab is gone (whether such a save wrote the discarded typing
    // depends on which of it and the reload reads the text first).
    common::pump_until(TIMEOUT, || {
        let saves = autosave::save_now(&state);
        let closed = state.tab_view.n_pages() == 0;
        assert!(
            closed || saves == 0,
            "an auto-save started while the discarded changes were thrown away"
        );
        closed
    });
    common::pump_for(Duration::from_millis(140));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "one\nTWO\n",
        "the discarded typing was saved"
    );
    state.window.destroy();
}

/// Auto-saving several documents builds once, when all of them are written, and writes each of
/// them once. (A build per document ran latexmk a second time for nothing, and the second
/// build's save wrote the documents still being saved again.)
fn autosave_builds_once() {
    let root = common::temp_dir("autosave-build");
    write(
        &root,
        &[
            (
                "main.tex",
                "\\documentclass{article}\n\\begin{document}\n\\input{a}\n\\input{b}\n\\end{document}\n",
            ),
            ("a.tex", "a\n"),
            ("b.tex", "b\n"),
        ],
    );
    // A fake latexmk that only counts its runs, copied into place by `cp`: had this process
    // written it, a child forked meanwhile could still hold it open for writing ("Text file
    // busy").
    common::require_shell_scripts();
    let bin = common::temp_dir("autosave-build-bin");
    let source = bin.join("latexmk.src");
    std::fs::write(
        &source,
        "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls.txt\"\n",
    )
    .unwrap();
    let latexmk = bin.join("latexmk");
    for (program, args) in [
        ("cp", [source.as_os_str(), latexmk.as_os_str()]),
        ("chmod", [std::ffi::OsStr::new("755"), latexmk.as_os_str()]),
    ] {
        let status = std::process::Command::new(program).args(args).status();
        assert!(status.is_ok_and(|s| s.success()), "{program}");
    }
    let fake = latexmk.clone();
    let state = window_with(&root, move |c| {
        c.editor.autosave = Autosave::Idle;
        c.build.on_save = true;
        c.build.latexmk = fake;
    });
    autosave::set_idle_delay(&state, Duration::from_millis(40));
    let builds = Rc::new(RefCell::new(Vec::new()));
    let seen = builds.clone();
    state
        .build
        .get()
        .unwrap()
        .connect_finished(move |o| seen.borrow_mut().push(o.status.clone()));
    let saves = Rc::new(RefCell::new(Vec::new()));
    let seen = saves.clone();
    let hook = saver::connect_saved(move |path, _| seen.borrow_mut().push(path.to_path_buf()));

    let a = open(&state, &root.join("a.tex"));
    let b = open(&state, &root.join("b.tex"));
    a.place_cursor_at(0);
    b.place_cursor_at(0);
    type_text(&a, "x");
    type_text(&b, "y");
    common::pump_until(TIMEOUT, || builds.borrow().len() == 1);
    common::pump_for(Duration::from_millis(140));
    assert_eq!(*builds.borrow(), [lemma_build::BuildStatus::Success]);
    let calls = std::fs::read_to_string(bin.join("calls.txt")).unwrap();
    assert_eq!(calls.lines().count(), 1, "{calls}");
    let mut saved = saves.borrow().clone();
    saved.sort();
    assert_eq!(
        saved,
        [
            normalize(&root.join("a.tex")),
            normalize(&root.join("b.tex"))
        ]
    );
    assert_eq!(std::fs::read_to_string(root.join("a.tex")).unwrap(), "xa\n");
    assert_eq!(std::fs::read_to_string(root.join("b.tex")).unwrap(), "yb\n");
    saver::disconnect_saved(hook);
    close(&state);
}

// ----- regressions -----

/// The text of every label under `widget`.
fn label_texts(widget: &gtk::Widget) -> Vec<String> {
    let mut out = Vec::new();
    let mut child = widget.first_child();
    while let Some(c) = child {
        if let Some(label) = c.downcast_ref::<gtk::Label>() {
            out.push(label.text().to_string());
        }
        out.extend(label_texts(&c));
        child = c.next_sibling();
    }
    out
}

/// File names (and BibTeX keys) are plain text in the Add Citation toast and the template
/// dialog's folder row, never Pango markup: `&` would make the markup invalid and blank them.
fn regress5_markup() {
    let root = common::temp_dir("regress5-markup");
    write(
        &root,
        &[("main.tex", "\\bibliography{r&d}\n"), ("r&d.bib", "")],
    );
    let state = window(&root);
    let editor = open(&state, &root.join("main.tex"));
    editor.place_cursor_at(0);
    bibimport::show(&state);
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_some());
    let d = bibimport::citation_dialog(&state).unwrap();
    assert_eq!(d.bib(), Some(normalize(&root.join("r&d.bib"))));
    d.entry.set_text("2301.01234");
    d.add();
    common::pump_until(TIMEOUT, || bibimport::citation_dialog(&state).is_none());
    let toasts = state.toasts.clone().upcast::<gtk::Widget>();
    let shown = |texts: &[String]| {
        texts
            .iter()
            .any(|t| t == "Added lovelace2023stacks to r&d.bib: review the new entry")
    };
    common::pump_until(TIMEOUT, || shown(&label_texts(&toasts)));

    templates::show(&state);
    let t = templates::dialog(&state).expect("the dialog");
    let folder = root.join("R&D <new>");
    t.set_folder(&folder);
    let texts = label_texts(t.dialog.upcast_ref());
    let want = folder.display().to_string();
    assert!(texts.contains(&want), "the folder row reads {texts:?}");
    t.dialog.close();
    close(&state);
}

// ----- final review (M5) -----

/// A drop inside a line goes on the next line, never glued to the text; names LaTeX cannot
/// take (`%`, `#`, braces, backslashes) are refused with a toast.
fn regress5_drops() {
    let root = common::temp_dir("r5-drops");
    write(
        &root,
        &[
            ("main.tex", "First line.\nSecond line.\n"),
            ("plot.png", ""),
            ("report 50%.png", ""),
            ("a}b.tex", ""),
            ("x#1.bib", ""),
        ],
    );
    let state = window(&root);
    let editor = open(&state, &root.join("main.tex"));
    // At the start of a line: the line's text stays on its own line.
    assert!(paste::drop_files(
        &state,
        &editor,
        &[root.join("plot.png")],
        0
    ));
    assert_eq!(
        text_of(&editor),
        "\\includegraphics[width=0.8\\textwidth]{plot.png}\nFirst line.\nSecond line.\n"
    );
    editor.buffer().undo();
    // Inside a word: on the next line.
    assert!(paste::drop_files(
        &state,
        &editor,
        &[root.join("plot.png")],
        3
    ));
    assert_eq!(
        text_of(&editor),
        "First line.\n\\includegraphics[width=0.8\\textwidth]{plot.png}\nSecond line.\n"
    );
    editor.buffer().undo();
    let unsafe_names: Vec<PathBuf> = ["report 50%.png", "a}b.tex", "x#1.bib"]
        .iter()
        .map(|f| root.join(f))
        .collect();
    assert!(!paste::drop_files(&state, &editor, &unsafe_names, 0));
    assert_eq!(text_of(&editor), "First line.\nSecond line.\n");
    close(&state);
}

/// "New from Template…" into a folder outside the open project opens the new paper as its own
/// project (a new window), not inside the old root where the agent and project tools cannot
/// reach it.
fn regress5_template_elsewhere() {
    let a = common::temp_dir("r5-template-a");
    write(&a, &[("main.tex", "\\documentclass{article}\n")]);
    let b = common::temp_dir("r5-template-b");
    let state = window(&a);
    let _editor = open(&state, &a.join("main.tex"));
    let launched: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
    let sink = launched.clone();
    templates::set_launcher(Some(Box::new(move |main: &Path| {
        sink.borrow_mut().push(main.to_owned());
        Ok(())
    })));
    templates::show(&state);
    let d = templates::dialog(&state).expect("the dialog");
    d.select("minimal");
    d.set_folder(&b);
    d.create();
    common::pump_until(TIMEOUT, || !launched.borrow().is_empty());
    templates::set_launcher(None);
    let launched: Vec<PathBuf> = launched.borrow().iter().map(|p| normalize(p)).collect();
    assert_eq!(launched, [normalize(&b.join("main.tex"))]);
    assert!(b.join("main.tex").is_file());
    assert_eq!(
        state.workspace.root().path(),
        normalize(&a),
        "this window keeps its project"
    );
    assert!(
        state
            .editors()
            .iter()
            .all(|e| e.document().path() != normalize(&b.join("main.tex"))),
        "the new paper is not opened under the old root"
    );
    close(&state);
}

mod qol_improvements {
    //! Integration tests for project-wide diff history, automatic project-root switching,
    //! LaTeX editing hotkeys, and tab/navigation QoL improvements.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_qol_improvements`.

    use super::common;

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
    use std::rc::Rc;
    use std::time::Duration;

    pub(super) const TESTS: &[common::Test] = &[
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
    ];

    const TIMEOUT: Duration = Duration::from_secs(30);

    pub(super) fn isolate_environment() {
        let root =
            common::target_tmpdir().join(format!("lemma-qol-imp-env-{}", std::process::id()));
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
        common::pump_until(TIMEOUT, || state.workspace.root().path() == other.as_path());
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
        assert_eq!(
            titles(&state),
            vec!["main.tex", "ch1/sec.tex", "ch2/sec.tex"]
        );

        // Currently on tab 2 (ch2/sec.tex); Next Tab wraps to tab 0 (main.tex).
        run_action(&state, "win.next-tab");
        assert_eq!(state.tab_view.selected_page().unwrap().title(), "main.tex");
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
        assert_eq!(
            titles(&state),
            vec!["main.tex", "ch1/sec.tex", "ch2/sec.tex"]
        );

        // Close Other Tabs leaves only the active tab.
        run_action(&state, "win.close-other-tabs");
        assert_eq!(state.tab_view.n_pages(), 1);
        assert_eq!(state.tab_view.nth_page(0).title(), "sec.tex");
        state.window.close();
    }
}

/// Mathematician Chaos & Real-Workflow Bot:
/// Deterministic PRNG (`xorshift64`, seed `0x5EED_CAFE_2026`) driving 120+ realistic, messy
/// mathematician workflows across a multi-file `amsart` paper in a real GTK4/libadwaita window,
/// continuously asserting zero GLib/GTK/Adwaita warnings, valid cursor/buffer invariants, and
/// exact math/navigation/focus-mode behavior.
mod math_chaos {
    use super::common;

    use adw::prelude::*;
    use gtk::gdk;
    use lemma_app::agent::inline;
    use lemma_app::editor::completion;
    use lemma_app::editor::envtools;
    use lemma_app::editor::goto::{self, GotoTarget};
    use lemma_app::editor::hover::{self, HoverContent, HoverCtx};
    use lemma_app::editor::keys::{self, KeyEvent};
    use lemma_app::editor::{Editor, TextPoint, Trigger};
    use lemma_app::find_bar;
    use lemma_app::labels;
    use lemma_app::outline_panel;
    use lemma_app::palette;
    use lemma_app::quick_open;
    use lemma_app::window::{PAGE_OUTLINE, WindowState};
    use lemma_app::workspace::Workspace;
    use lemma_complete::{Item, ItemKind};
    use lemma_config::Config;
    use lemma_core::ProjectRoot;
    use std::path::Path;
    use std::rc::Rc;
    use std::time::Duration;

    const SEED: u64 = 0x5EED_CAFE_2026;
    const CHAOS_STEPS: usize = 136;
    const TIMEOUT: Duration = Duration::from_secs(20);

    // ───────────── Multi-file realistic mathematical paper fixture ─────────────

    const MAIN_TEX: &str = "\
\\documentclass{amsart}
\\usepackage{amsmath,amssymb,amsthm,hyperref,cleveref,tikz-cd}

\\DeclareMathOperator{\\Hom}{Hom}
\\DeclareMathOperator{\\Spec}{Spec}

\\newtheorem{theorem}{Theorem}[section]
\\newtheorem{lemma}[theorem]{Lemma}
\\newtheorem{proposition}[theorem]{Proposition}

\\title{Derived Comparisons and the Yoneda Embedding}
\\author{A. Mathematician}

\\begin{document}
\\maketitle

\\section{Introduction}\\label{sec:intro}

We study representable functors via $\\Hom_{\\mathcal{C}}(-, X)$ and schemes $\\Spec(R)$ as in
\\cite{ega1} and \\cite{stacks}. See also \\cref{lem:yoneda} and \\eqref{eq:adj}.

\\begin{theorem}[Main Comparison]\\label{thm:main}
For every locally presentable category $\\mathcal{C}$ and object $X \\in \\mathcal{C}$,
the canonical evaluation morphism is an equivalence:
\\begin{equation}\\label{eq:intro}
  \\Hom_{\\mathcal{C}}(X, Y) \\cong \\operatorname{Nat}(h_X, h_Y).
\\end{equation}
\\end{theorem}

\\begin{proof}
This follows directly from \\cref{lem:yoneda} and \\cite{grothendieck1957tohoku}.
\\end{proof}

\\input{chapters/yoneda}
\\input{chapters/analysis}

\\bibliographystyle{amsalpha}
\\bibliography{refs}
\\end{document}
";

    const YONEDA_TEX: &str = "\
\\section{The Yoneda Lemma}\\label{sec:yoneda}

\\begin{lemma}[Yoneda]\\label[lemma]{lem:yoneda}
For any functor $F \\colon \\mathcal{C}^{\\mathrm{op}} \\to \\mathsf{Set}$ and $X \\in \\mathcal{C}$,
there is a natural bijection $\\operatorname{Nat}(h_X, F) \\cong F(X)$.
\\end{lemma}

\\begin{proposition}[Representability]\\label{prop:rep}
A presheaf $F$ is representable iff its category of elements has a terminal object.
\\end{proposition}

\\begin{align*}
  \\Hom_{\\mathcal{D}}(L(X), Y) &= \\Hom_{\\mathcal{C}}(X, R(Y)) \\label{eq:adj} \\\\
  \\eta_X \\colon X &\\to R(L(X))
\\end{align*}

\\begin{tikzcd}
A \\arrow[r, \"f\"] \\arrow[d, \"g\"'] & B \\arrow[d, \"h\"] \\\\
C_{\\mathrm{long}} \\arrow[r, \"k\"'] & D
\\end{tikzcd}

\\begin{proof}
Apply \\eqref{eq:adj} together with \\cref{lem:yoneda} and the universal property in \\cite{ega1}.
\\end{proof}

% Scratch area for live math drafting:
$x + y$

\\[
  a + b
\\]
";

    const ANALYSIS_TEX: &str = "\
\\section{Analytic Comparisons}\\label{sec:analysis}

Let $\\phi \\colon M \\to N$ be a smooth map, distinct from the test function $\\varphi \\in C_c^\\infty(M)$.
Recall that $\\phi(x)$ satisfies $\\left\\|x\\right\\| \\leq C$ on $\\left\\{x\\right\\}$ with
$\\operatorname{td}(E)$ and interior $\\mathrm{int}(U)$.

\\[
  \\int_M \\phi \\, d\\mu = \\int_N \\varphi \\, d\\nu + (x + y).
\\]

\\begin{equation}\\label{eq:todd}
  \\operatorname{td}(E) = 1 + \\frac{1}{2} c_1(E)
\\end{equation}

\\begin{description}
  \\item[Sobolev] Estimates involving $\\phi$ and $\\left\\|x\\right\\|$.
  \\item[Interior] Boundary regularity on $\\mathrm{int}(U)$.
\\end{description}

Scratch text line: 
";

    const REFS_BIB: &str = "\
@article{ega1,
  author        = {Grothendieck, Alexander},
  title         = {\\'El\\'ements de g\\'eom\\'etrie alg\\'ebrique I},
  journal       = {Publ. Math. IH\\'ES},
  volume        = {4},
  pages         = {5--228},
  year          = {1960},
  doi           = {10.1007/BF02684778}
}

@misc{stacks,
  author        = {{The Stacks project and contributors}},
  title         = {The {Stacks} project},
  eprint        = {1804.07622},
  archiveprefix = {arXiv},
  primaryclass  = {math.AG},
  year          = {2026}
}

@article{grothendieck1957tohoku,
  author        = {Grothendieck, Alexander},
  title         = {Sur quelques points d'alg\\`ebre homologique},
  journal       = {Tohoku Math. J.},
  volume        = {9},
  pages         = {119--221},
  year          = {1957},
  doi           = {10.2748/tmj/1178244839}
}
";

    const MAIN_AUX: &str = "\
\\relax
\\newlabel{sec:intro}{{1}{1}}
\\newlabel{thm:main}{{1.1}{1}}
\\newlabel{eq:intro}{{1}{1}}
\\newlabel{sec:yoneda}{{2}{2}}
\\newlabel{lem:yoneda}{{2.1}{2}}
\\newlabel{prop:rep}{{2.2}{2}}
\\newlabel{eq:adj}{{1}{2}}
\\newlabel{sec:analysis}{{3}{3}}
\\newlabel{eq:todd}{{2}{3}}
";

    // ───────────── Deterministic PRNG ─────────────

    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            assert_ne!(seed, 0);
            Self(seed)
        }

        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn usize(&mut self, bound: usize) -> usize {
            (self.next_u64() as usize) % bound
        }

        fn bool(&mut self) -> bool {
            self.next_u64() & 1 == 1
        }
    }

    // ───────────── Helpers ─────────────

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    fn keyval_of(c: char) -> gdk::Key {
        gdk::unicode_to_keyval(u32::from(c))
            .to_value()
            .get::<gdk::Key>()
            .expect("valid keyval")
    }

    fn send_key(state: &WindowState, editor: &Editor, keyval: gdk::Key, mods: gdk::ModifierType) {
        let display = WidgetExt::display(&state.window);
        let keycode = display
            .map_keyval(keyval)
            .and_then(|keys| keys.into_iter().min_by_key(gdk::KeymapKey::level))
            .map_or(0, |k| k.keycode());
        let event = KeyEvent {
            keyval,
            keycode,
            state: mods,
            vim: editor.vim().is_some(),
        };
        if keys::dispatch(editor.view(), &event) == glib::Propagation::Proceed
            && !editor.vim_blocks_key(keyval, mods)
        {
            let modified =
                mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
            if !modified {
                let text = match keyval {
                    gdk::Key::Return => Some("\n".to_owned()),
                    gdk::Key::Tab => Some("  ".to_owned()),
                    k => k.to_unicode().filter(|c| !c.is_control()).map(String::from),
                };
                if let Some(text) = text {
                    editor.buffer().insert_interactive_at_cursor(&text, true);
                }
            }
        }
        common::pump_for(Duration::from_millis(2));
    }

    fn type_chars(state: &WindowState, editor: &Editor, s: &str) {
        for c in s.chars() {
            let key = match c {
                '\t' => gdk::Key::Tab,
                '\n' => gdk::Key::Return,
                c => keyval_of(c),
            };
            let mods = if c.is_uppercase() {
                gdk::ModifierType::SHIFT_MASK
            } else {
                gdk::ModifierType::empty()
            };
            send_key(state, editor, key, mods);
        }
    }

    fn activate(state: &WindowState, action: &str) {
        WidgetExt::activate_action(&state.window, action, None)
            .unwrap_or_else(|e| panic!("activate {action}: {e}"));
    }

    fn settle_index(state: &Rc<WindowState>) {
        completion::refresh_project(state);
        common::pump_until(TIMEOUT, || !completion::project_busy(state));
        common::pump_for(Duration::from_millis(15));
    }

    fn widget_texts(widget: &gtk::Widget) -> String {
        let mut parts = Vec::new();
        fn walk(w: &gtk::Widget, out: &mut Vec<String>) {
            if let Some(l) = w.downcast_ref::<gtk::Label>() {
                let t = l.text();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
            let mut c = w.first_child();
            while let Some(child) = c {
                walk(&child, out);
                c = child.next_sibling();
            }
        }
        walk(widget, &mut parts);
        parts.join("\n")
    }

    fn content_text(content: HoverContent) -> String {
        match content {
            HoverContent::Markup(m) => pango::parse_markup(&m, '\0')
                .map(|(_, text, _)| text.to_string())
                .unwrap_or(m),
            HoverContent::Widget(w) => widget_texts(&w),
            HoverContent::Pending(fut) => block_on(fut).map(content_text).unwrap_or_default(),
        }
    }

    fn hover_text_at(editor: &Editor, offset: usize) -> Option<String> {
        let content = hover::query(
            editor.view(),
            &HoverCtx::new(
                TextPoint::new(editor.document(), offset)?,
                Trigger::Keyboard,
            ),
        )?;
        Some(content_text(content))
    }

    fn focus_editor(state: &Rc<WindowState>, path: &Path) -> Rc<Editor> {
        let editor = block_on(state.open_file(path)).expect("open file");
        editor.view().grab_focus();
        common::pump_for(Duration::from_millis(5));
        editor
    }

    fn write_fixture(root: &Path) {
        for (rel, content) in [
            ("main.tex", MAIN_TEX),
            ("chapters/yoneda.tex", YONEDA_TEX),
            ("chapters/analysis.tex", ANALYSIS_TEX),
            ("refs.bib", REFS_BIB),
            ("main.aux", MAIN_AUX),
        ] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
    }

    fn make_window(root: &Path) -> Rc<WindowState> {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_cursor_blink(false);
            settings.set_gtk_enable_animations(false);
        }
        let mut config = Config::default();
        config.build.on_save = false;
        config.build.on_agent_turn_end = false;
        config.editor.vim = false;
        config.spell.enabled = false;
        config.history.enabled = false;
        config.typing.autosnippets = true;
        config.typing.replacements = true;
        config.preview.delay_ms = 50;
        // Never invoke a real agent binary.
        config.agent.node = "/nonexistent/lemma-chaos/node".into();
        config.agent.claude = "/nonexistent/lemma-chaos/claude".into();
        config.agent.adapter_dir = root.join(".no-adapter");

        let app = common::application();
        let ws = Workspace::new(ProjectRoot::new(root).unwrap());
        let state = WindowState::new(&app, Rc::new(config), None, ws, true);
        lemma_app::app::set_accels(&app, &state.config.keys);
        state.window.set_default_size(1100, 760);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        state
    }

    fn check_invariants(state: &WindowState, step: &str, logged_before: usize) {
        assert_eq!(
            common::logged_problems(),
            logged_before,
            "GLib/GTK/Adwaita warning or critical logged during step: {step}"
        );
        for ed in state.editors() {
            let text = ed.document().text();
            let off = ed.cursor_offset();
            assert!(
                off <= text.len() && text.is_char_boundary(off),
                "invalid cursor offset {off} (len {}) in {:?} during step {step}",
                text.len(),
                ed.document().path()
            );
            // Buffer and Document text must never diverge.
            let buf = ed.buffer();
            let buf_text = buf.text(&buf.start_iter(), &buf.end_iter(), true);
            assert_eq!(
                buf_text.as_str(),
                text.as_str(),
                "buffer/document mismatch in {:?} during step {step}",
                ed.document().path()
            );
        }
    }

    fn dismiss_transients(state: &Rc<WindowState>) {
        if palette::dialog(state).is_some() {
            palette::close(state);
            common::pump_for(Duration::from_millis(10));
        }
        if inline::popover(state).is_some() {
            inline::cancel(state);
            common::pump_for(Duration::from_millis(10));
        }
        if labels::references_popover(state).is_some() {
            labels::close_references(state);
            common::pump_for(Duration::from_millis(10));
        }
        if let Some(entry) = envtools::prompt_entry()
            && let Some(pop) = entry.ancestor(gtk::Popover::static_type())
            && let Ok(pop) = pop.downcast::<gtk::Popover>()
        {
            pop.popdown();
            common::pump_for(Duration::from_millis(10));
        }
        for ed in state.editors() {
            completion::hide(state, &ed);
            hover::hide(ed.view());
        }
    }

    // ───────────── Strict deterministic verification suite ─────────────

    fn verify_core_invariants(
        state: &Rc<WindowState>,
        main_p: &Path,
        yoneda_p: &Path,
        analysis_p: &Path,
        logged_before: usize,
    ) {
        // 1. \label[lemma]{lem:yoneda} resolves via goto-definition AND hover!
        let yoneda = focus_editor(state, yoneda_p);
        let ytext = yoneda.document().text();
        let cref_pos = ytext
            .find("\\cref{lem:yoneda}")
            .expect("\\cref{lem:yoneda}")
            + 6;
        let resolved = goto::resolve_at(&yoneda, cref_pos, Trigger::Keyboard)
            .expect("\\cref{lem:yoneda} must resolve to \\label[lemma]{lem:yoneda}");
        let GotoTarget::File {
            path: resolved_path,
            ..
        } = resolved
        else {
            panic!("\\cref{{lem:yoneda}} resolved to non-file target: {resolved:?}");
        };
        assert_eq!(
            lemma_core::canonicalize(&resolved_path).ok(),
            lemma_core::canonicalize(yoneda_p).ok(),
            "\\cref{{lem:yoneda}} resolved to wrong file: {resolved_path:?}"
        );
        let hover_cref = hover_text_at(&yoneda, cref_pos).expect("hover on \\cref{lem:yoneda}");
        assert!(
            hover_cref.contains("2.1") || hover_cref.contains("Yoneda"),
            "hover on \\cref{{lem:yoneda}} missing theorem info: {hover_cref}"
        );
        // Hover directly on `\label[lemma]{lem:yoneda}` too.
        let label_pos = ytext
            .find("\\label[lemma]{lem:yoneda}")
            .expect("\\label[lemma]{lem:yoneda}")
            + 14;
        let _ = hover::show_at(&yoneda, label_pos, Trigger::Keyboard);
        common::pump_for(Duration::from_millis(15));
        hover::hide(yoneda.view());

        // Hover on `\eqref{eq:adj}` and `\cite{ega1}`.
        let eqref_pos = ytext.find("\\eqref{eq:adj}").expect("\\eqref{eq:adj}") + 7;
        let hover_eq = hover_text_at(&yoneda, eqref_pos).expect("hover on \\eqref{eq:adj}");
        assert!(
            hover_eq.contains("Equation") || hover_eq.contains("(1)"),
            "hover on \\eqref{{eq:adj}} unexpected: {hover_eq}"
        );
        let cite_pos = ytext.find("\\cite{ega1}").expect("\\cite{ega1}") + 6;
        let hover_cite = hover_text_at(&yoneda, cite_pos).expect("hover on \\cite{ega1}");
        assert!(
            hover_cite.contains("Grothendieck")
                && hover_cite.contains("1960")
                && hover_cite.contains("Publ. Math.")
                && hover_cite.contains("10.1007/BF02684778"),
            "hover on \\cite{{ega1}} missing author/year/venue/doi: {hover_cite}"
        );
        // Check BibTeX rich fields on main.tex `\cite{stacks}` too (braced corporate author + arXiv).
        let main_ed = focus_editor(state, main_p);
        let mtext = main_ed.document().text();
        let stacks_pos = mtext.find("\\cite{stacks}").expect("\\cite{stacks}") + 6;
        let hover_stacks = hover_text_at(&main_ed, stacks_pos).expect("hover on \\cite{stacks}");
        assert!(
            hover_stacks.contains("The Stacks project and contributors")
                && !hover_stacks.contains("The Stacks project; contributors")
                && hover_stacks.contains("1804.07622")
                && hover_stacks.contains("math.AG"),
            "hover on \\cite{{stacks}} missing intact braced corporate author / eprint / primaryclass: {hover_stacks}"
        );
        check_invariants(state, "verify:hover-and-label-optarg", logged_before);

        // 2. Completion invariants:
        //    - `\eqref{` ranks equations above non-equations!
        //    - `\cite{grothendieck` finds Grothendieck entries!
        //    - `\ref{yoneda` finds `lem:yoneda`!
        let probe = |ed: &Editor, prefix: &str, suffix: &str| -> Vec<Item> {
            let saved = ed.document().text();
            let end_doc = saved.len();
            let buf = ed.buffer();
            buf.begin_user_action();
            let mut it = ed.document().iter_at_byte(end_doc).unwrap();
            let insert_str = format!("\n{prefix}{suffix}");
            buf.insert(&mut it, &insert_str);
            buf.end_user_action();
            ed.place_cursor_at(end_doc + 1 + prefix.len());
            common::pump_for(Duration::from_millis(10));
            let items = completion::items_at_cursor(state, ed);
            buf.undo();
            common::pump_for(Duration::from_millis(5));
            items
        };

        let eq_items = probe(&yoneda, "See \\eqref{", "}");
        let label_items: Vec<&Item> = eq_items
            .iter()
            .filter(|i| i.kind == ItemKind::Label)
            .collect();
        assert!(
            !label_items.is_empty(),
            "\\eqref{{ must return label completions"
        );
        let first_eq_idx = label_items.iter().position(|i| i.label.starts_with("eq:"));
        let first_non_eq_idx = label_items.iter().position(|i| !i.label.starts_with("eq:"));
        if let (Some(eq_i), Some(non_i)) = (first_eq_idx, first_non_eq_idx) {
            assert!(
                eq_i < non_i,
                "\\eqref{{ must rank equations above non-equations; got: {:?}",
                label_items.iter().map(|i| &i.label).collect::<Vec<_>>()
            );
        } else {
            panic!(
                "expected both eq:* and non-eq labels in \\eqref{{ completion; got: {:?}",
                label_items.iter().map(|i| &i.label).collect::<Vec<_>>()
            );
        }

        let cite_items = probe(&yoneda, "See \\cite{grothendieck", "}");
        assert!(
            cite_items
                .iter()
                .any(|i| i.label == "ega1" || i.label == "grothendieck1957tohoku"),
            "\\cite{{grothendieck must match Grothendieck entries; got: {:?}",
            cite_items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );

        let ref_items = probe(&yoneda, "See \\ref{yoneda", "}");
        assert!(
            ref_items.iter().any(|i| i.label == "lem:yoneda"),
            "\\ref{{yoneda must match \\label[lemma]{{lem:yoneda}}; got: {:?}",
            ref_items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
        check_invariants(state, "verify:completions", logged_before);

        // 3. TeX-macro-safe Whole-Word Find: `\phi` matches `\phi` and NEVER `\varphi`.
        let analysis = focus_editor(state, analysis_p);
        find_bar::show(state);
        let bar = find_bar::bar(state).expect("find bar open");
        bar.set_options(false, true, false);
        bar.search_now("\\phi");
        common::pump_until(TIMEOUT, || bar.status().total.is_some());
        let status = bar.status();
        let total = status.total.expect("total matches");
        // In ANALYSIS_TEX, `\phi` appears 4 times (`\phi \colon`, `\phi(x)`, `\int_M \phi`, `$\phi$`),
        // while `\varphi` appears 2 times (`\varphi \in`, `\int_N \varphi`).
        assert_eq!(
            total, 4,
            "whole-word \\phi must match 4 occurrences of \\phi and 0 of \\varphi; got {total}"
        );
        // Step through matches and verify every highlighted match is literally `\phi` (not `\varphi`).
        for _ in 0..4 {
            find_bar::step(state, true);
            common::pump_for(Duration::from_millis(15));
            if let Some((a, b)) = analysis.buffer().selection_bounds() {
                let matched = analysis.buffer().text(&a, &b, true);
                assert_eq!(
                    matched.as_str(),
                    "\\phi",
                    "whole-word find matched {matched:?} instead of \\phi"
                );
                // Ensure the char right after the match is not an ASCII letter (e.g. not part of `\varphi`).
                let next_ch = b.char();
                assert!(
                    !next_ch.is_ascii_alphabetic(),
                    "\\phi matched inside longer macro ending with {next_ch:?}"
                );
            }
        }
        bar.search_bar().set_search_mode(false);
        common::pump_for(Duration::from_millis(10));
        check_invariants(state, "verify:tex-macro-whole-word-find", logged_before);

        // 4. Focus/Zen Mode exact pane restoration across multiple initial layouts.
        for (sb, pdf, ag) in [
            (true, true, false),
            (false, true, true),
            (true, false, true),
            (true, true, true),
        ] {
            state.sidebar.split.set_show_sidebar(sb);
            state.pdf_pane.set_visible(pdf);
            state.agent.split.set_show_sidebar(ag);
            common::pump_for(Duration::from_millis(10));

            activate(state, "win.toggle-focus-mode");
            common::pump_for(Duration::from_millis(10));
            assert!(
                !state.sidebar.split.shows_sidebar(),
                "focus collapses sidebar"
            );
            assert!(!state.pdf_pane.is_visible(), "focus collapses pdf");
            assert!(!state.agent.split.shows_sidebar(), "focus collapses agent");

            activate(state, "win.toggle-focus-mode");
            common::pump_for(Duration::from_millis(10));
            assert_eq!(
                (
                    state.sidebar.split.shows_sidebar(),
                    state.pdf_pane.is_visible(),
                    state.agent.split.shows_sidebar()
                ),
                (sb, pdf, ag),
                "focus mode must restore exact pane state ({sb}, {pdf}, {ag})"
            );
        }
        check_invariants(state, "verify:focus-mode", logged_before);

        // 5. Command Palette math keyword searches.
        palette::show(state);
        common::pump_until(TIMEOUT, || palette::is_open(state));
        for kw in ["synctex", "ampersand", "numbered", "theorem"] {
            palette::set_query(state, kw);
            common::pump_for(Duration::from_millis(5));
            let hits = palette::visible(state);
            assert!(
                !hits.is_empty(),
                "command palette keyword {kw:?} returned zero commands"
            );
        }
        palette::close(state);
        common::pump_until(TIMEOUT, || !palette::is_open(state));
        check_invariants(state, "verify:palette-keywords", logged_before);

        // 6. Autosnippets & non-collision checks (`\operatorname{td}`, `;a`, `;g`, `ff`, `!=`, `~=`, `ox`, `...`).
        let analysis = focus_editor(state, analysis_p);
        let at_end = analysis.document().text().len();
        analysis.place_cursor_at(at_end);
        // Typing `...` in text becomes `\dots`.
        type_chars(state, &analysis, "Wait...");
        assert!(
            analysis.document().text().ends_with("Wait\\dots"),
            "expected ... -> \\dots in text, got tail: {:?}",
            &analysis.document().text()[at_end..]
        );
        // Undo restores `...`, then undo typing cleanly back to baseline.
        analysis.buffer().undo();
        assert!(analysis.document().text().ends_with("Wait..."));
        // Reset scratch tail via set_text? Better: edit back with user action so buffer stays clean.
        {
            let buf = analysis.buffer();
            let mut s = analysis.document().iter_at_byte(at_end).unwrap();
            let mut e = buf.end_iter();
            buf.begin_user_action();
            buf.delete(&mut s, &mut e);
            buf.end_user_action();
        }
        // Math autosnippets inside `$…$`:
        let buf = analysis.buffer();
        let insert_at = analysis.document().text().len();
        {
            let mut it = buf.end_iter();
            buf.begin_user_action();
            buf.insert(&mut it, "\n$$\n");
            buf.end_user_action();
        }
        analysis.place_cursor_at(insert_at + 2);
        type_chars(state, &analysis, ";a != ;g ~= x ox y");
        let math_line = analysis.document().text()[insert_at..].to_owned();
        assert!(
            math_line.contains("\\alpha")
                && math_line.contains("\\neq")
                && math_line.contains("\\gamma")
                && math_line.contains("\\cong")
                && math_line.contains("\\otimes"),
            "math autosnippets failed to expand: {math_line:?}"
        );
        // Typing `\operatorname{td}` and `\mathrm{int}` must NOT expand `td` / `in`!
        type_chars(state, &analysis, " + \\operatorname{td} + \\mathrm{int}");
        let math_line2 = analysis.document().text()[insert_at..].to_owned();
        assert!(
            math_line2.contains("\\operatorname{td}") && math_line2.contains("\\mathrm{int}"),
            "\\operatorname{{td}} / \\mathrm{{int}} must suppress math autosnippets! got: {math_line2:?}"
        );
        // Typing `\left\|` pairs `\right\|`, typing `x` + Tab steps out past `\right\|`;
        // same for `\left\{` -> `\left\{x\right\}` + Tab!
        type_chars(state, &analysis, " + \\left\\|x\t + \\left\\{x\t");
        let math_line3 = analysis.document().text()[insert_at..].to_owned();
        assert!(
            math_line3.contains("\\left\\|x\\right\\|")
                && math_line3.contains("\\left\\{x\\right\\}"),
            "\\left\\| and \\left\\{{ autopair + Tab step-out failed: {math_line3:?}"
        );
        // Clean up the scratch math line.
        {
            let buf = analysis.buffer();
            let mut s = analysis.document().iter_at_byte(insert_at).unwrap();
            let mut e = buf.end_iter();
            buf.begin_user_action();
            buf.delete(&mut s, &mut e);
            buf.end_user_action();
        }
        // Selection wrapping with `(`, `{`, `$` + Tab step-out.
        for (ch, open, close) in [('(', "(", ")"), ('{', "{", "}"), ('$', "$", "$")] {
            let pos = analysis.document().text().find("smooth map").unwrap();
            let a = analysis.document().iter_at_byte(pos).unwrap();
            let b = analysis.document().iter_at_byte(pos + 6).unwrap();
            analysis.buffer().select_range(&b, &a);
            type_chars(state, &analysis, &ch.to_string());
            let want = format!("{open}smooth{close} map");
            assert!(
                analysis.document().text().contains(&want),
                "selection wrap with {ch:?} expected {want:?}"
            );
            analysis.buffer().undo();
        }
        check_invariants(state, "verify:autosnippets-and-wrapping", logged_before);

        // 7. In-place `$…$` <-> `\[…\]` <-> `\begin{equation}` + `tikzcd` align + `goto-definition` round-trip.
        let yoneda = focus_editor(state, yoneda_p);
        let inline_pos = yoneda.document().text().find("$x + y$").unwrap();
        yoneda.place_cursor_at(inline_pos + 3);
        activate(state, "win.display-math");
        common::pump_for(Duration::from_millis(10));
        assert!(
            yoneda.document().text().contains("\\[\n  x + y\n\\]"),
            "win.display-math failed to promote $x + y$: {}",
            yoneda.document().text()
        );
        activate(state, "win.toggle-environment-star");
        common::pump_for(Duration::from_millis(10));
        assert!(
            yoneda
                .document()
                .text()
                .contains("\\begin{equation}\n  x + y\n\\end{equation}"),
            "win.toggle-environment-star failed to promote \\[...\\] to equation: {}",
            yoneda.document().text()
        );
        activate(state, "win.toggle-environment-star");
        common::pump_for(Duration::from_millis(10));
        assert!(
            yoneda.document().text().contains("\\begin{equation*}"),
            "win.toggle-environment-star failed to star equation"
        );
        for _ in 0..3 {
            yoneda.buffer().undo();
        }
        assert!(yoneda.document().text().contains("$x + y$"));

        // `tikzcd` column alignment lines up `&` across rows.
        let cd_pos = yoneda.document().text().find("\\arrow[r, \"f\"]").unwrap();
        yoneda.place_cursor_at(cd_pos + 2);
        activate(state, "win.align-columns");
        common::pump_for(Duration::from_millis(10));
        let aligned_text = yoneda.document().text();
        let row1 = aligned_text
            .lines()
            .find(|l| l.contains("\\arrow[r, \"f\"]"))
            .unwrap();
        let row2 = aligned_text
            .lines()
            .find(|l| l.contains("C_{\\mathrm{long}}"))
            .unwrap();
        assert_eq!(
            row1.find('&'),
            row2.find('&'),
            "tikzcd columns not aligned:\n  {row1}\n  {row2}"
        );
        yoneda.buffer().undo();

        // Cross-file `win.goto-definition` from main.tex `\cref{lem:yoneda}` -> yoneda.tex & back.
        let main_ed = focus_editor(state, main_p);
        let main_cref = main_ed
            .document()
            .text()
            .find("\\cref{lem:yoneda}")
            .unwrap();
        main_ed.place_cursor_at(main_cref + 6);
        activate(state, "win.goto-definition");
        common::pump_for(Duration::from_millis(15));
        assert_eq!(
            lemma_core::canonicalize(state.active_editor().unwrap().document().path()).ok(),
            lemma_core::canonicalize(yoneda_p).ok(),
            "win.goto-definition from main.tex \\cref{{lem:yoneda}} did not jump to yoneda.tex"
        );
        assert!(goto::can_go_back(state));
        assert!(goto::back(state));
        common::pump_for(Duration::from_millis(10));
        assert_eq!(
            lemma_core::canonicalize(state.active_editor().unwrap().document().path()).ok(),
            lemma_core::canonicalize(main_p).ok(),
            "goto::back did not return to main.tex"
        );

        // Stateful PDF toggles (`win.pdf-two-page`, `win.pdf-follow-cursor`).
        for action_name in ["pdf-two-page", "pdf-follow-cursor"] {
            let act = state
                .window
                .lookup_action(action_name)
                .and_downcast::<gio::SimpleAction>()
                .unwrap_or_else(|| panic!("missing action {action_name}"));
            let before = act.state().and_then(|v| v.get::<bool>()).unwrap();
            activate(state, &format!("win.{action_name}"));
            let after = act.state().and_then(|v| v.get::<bool>()).unwrap();
            assert_ne!(before, after, "win.{action_name} did not toggle state");
            activate(state, &format!("win.{action_name}"));
            assert_eq!(act.state().and_then(|v| v.get::<bool>()).unwrap(), before);
        }

        // 8. Inline Edit (`Ctrl+K` / `win.agent-inline-edit`) inside a `\begin{proof}...\end{proof}`.
        let yoneda = focus_editor(state, yoneda_p);
        let proof_pos = yoneda
            .document()
            .text()
            .find("Apply \\eqref{eq:adj}")
            .expect("proof body");
        yoneda.place_cursor_at(proof_pos + 3);
        activate(state, "win.agent-inline-edit");
        common::pump_until(TIMEOUT, || inline::popover(state).is_some());
        let pop = inline::popover(state).unwrap();
        let pop_text = widget_texts(pop.upcast_ref());
        assert!(
            pop_text.contains("Check proof") && pop_text.contains("proof"),
            "inline edit inside proof missing mathematician chips/scope toggle: {pop_text:?}"
        );
        assert!(inline::entry(state).is_some(), "inline edit entry visible");
        inline::cancel(state);
        common::pump_until(TIMEOUT, || inline::popover(state).is_none());
        check_invariants(state, "verify:inline-edit-in-proof", logged_before);
    }

    // ───────────── Chaotic Mathematician Bot (136 randomized steps) ─────────────

    pub(super) fn run() {
        let logged_before = common::logged_problems();
        let root = common::temp_dir("math-chaos");
        write_fixture(&root);
        let root = lemma_core::canonicalize(&root).unwrap();
        let main_p = root.join("main.tex");
        let yoneda_p = root.join("chapters/yoneda.tex");
        let analysis_p = root.join("chapters/analysis.tex");
        let files = [main_p.clone(), yoneda_p.clone(), analysis_p.clone()];

        let state = make_window(&root);
        // Open all 3 `.tex` files so live buffers, outline, index, and tabs are active.
        let _ed_main = focus_editor(&state, &main_p);
        let _ed_yoneda = focus_editor(&state, &yoneda_p);
        let _ed_analysis = focus_editor(&state, &analysis_p);
        settle_index(&state);

        // Ensure outline is settled once before chaos begins.
        state.sidebar.split.set_show_sidebar(true);
        state.sidebar.stack.set_visible_child_name(PAGE_OUTLINE);
        outline_panel::refresh(&state);
        common::pump_until(TIMEOUT, || outline_panel::is_settled(&state));

        // Phase 1: Strict deterministic verification of all key invariants.
        verify_core_invariants(&state, &main_p, &yoneda_p, &analysis_p, logged_before);

        // Phase 2: 136 randomized chaotic mathematician workflow actions!
        let mut rng = Rng::new(SEED);
        let style_mgr = adw::StyleManager::default();
        let mut action_counts = [0usize; 16];

        for step in 0..CHAOS_STEPS {
            // Ensure all 16 action families get hit at least twice early, then fully randomized.
            let kind = if step < 32 { step % 16 } else { rng.usize(16) };
            action_counts[kind] += 1;
            let step_tag = format!("step#{step}:kind={kind}");

            // Keep popovers/dialogs tidy between unrelated steps (unless a step explicitly chains).
            dismiss_transients(&state);

            match kind {
                // 0: Math autosnippets & operator/norm/brace typing + Tab step-out
                0 => {
                    let ed = focus_editor(&state, &files[rng.usize(files.len())]);
                    let len = ed.document().text().len();
                    let insert_at = len;
                    {
                        let buf = ed.buffer();
                        let mut end = buf.end_iter();
                        buf.begin_user_action();
                        buf.insert(&mut end, "\n$$\n");
                        buf.end_user_action();
                    }
                    ed.place_cursor_at(insert_at + 2);
                    let snippet_samples = [
                        ";a + ;g != 0",
                        "x ff1\t2\t + y",
                        "A ~= B ox C",
                        "x_1, ..., x_n",
                        "\\operatorname{td}(E) + \\left\\|x\\right\\|",
                        "\\left\\{x\\right\\} + \\mathrm{int}(U)",
                    ];
                    let sample = snippet_samples[rng.usize(snippet_samples.len())];
                    type_chars(&state, &ed, sample);
                    // Press Tab to step out past closing delimiter/$.
                    send_key(&state, &ed, gdk::Key::Tab, gdk::ModifierType::empty());
                    // Undo back if desired (50% chance) or clean up scratch line.
                    if rng.bool() {
                        ed.buffer().undo();
                    }
                    let cur_len = ed.document().text().len();
                    if insert_at < cur_len {
                        let buf = ed.buffer();
                        let mut s = ed.document().iter_at_byte(insert_at).unwrap();
                        let mut e = buf.end_iter();
                        buf.begin_user_action();
                        buf.delete(&mut s, &mut e);
                        buf.end_user_action();
                    }
                }

                // 1: Selection wrapping with `(`, `{`, `$` + Tab step-out
                1 => {
                    let ed = focus_editor(&state, &analysis_p);
                    let text = ed.document().text();
                    if let Some(pos) = text.find("smooth map") {
                        let a = ed.document().iter_at_byte(pos).unwrap();
                        let b = ed.document().iter_at_byte(pos + 6).unwrap();
                        ed.buffer().select_range(&b, &a);
                        let wrappers = ['(', '{', '$'];
                        let ch = wrappers[rng.usize(wrappers.len())];
                        type_chars(&state, &ed, &ch.to_string());
                        // Tab step-out past closing delimiter.
                        send_key(&state, &ed, gdk::Key::Tab, gdk::ModifierType::empty());
                        // Undo cleanly so fixture stays recognizable.
                        ed.buffer().undo();
                    }
                }

                // 2: Mid-formula typos (`\frac{a`, unclosed `$`) + undo/redo storm
                2 => {
                    let ed = focus_editor(&state, &files[rng.usize(files.len())]);
                    let typos = [
                        "\n$\\frac{a + b\n",
                        "\n$x + y + \\left(\n",
                        "\n\\begin{align}\n a &= b\n",
                        "\n\\eqref{eq:missing} + \\frac{1\n",
                    ];
                    let typo = typos[rng.usize(typos.len())];
                    let base_len = ed.document().text().len();
                    {
                        let buf = ed.buffer();
                        let mut end = buf.end_iter();
                        buf.begin_user_action();
                        buf.insert(&mut end, typo);
                        buf.end_user_action();
                    }
                    ed.place_cursor_at(base_len + typo.len().saturating_sub(2));
                    // Pump so highlighter, pair matcher, linter, outline all see malformed TeX.
                    common::pump_for(Duration::from_millis(20));
                    // Undo/redo storm!
                    let storm = 2 + rng.usize(4);
                    for _ in 0..storm {
                        if ed.buffer().can_undo() {
                            ed.buffer().undo();
                        }
                        common::pump_for(Duration::from_millis(3));
                        if rng.bool() && ed.buffer().can_redo() {
                            ed.buffer().redo();
                        }
                        common::pump_for(Duration::from_millis(3));
                    }
                    // Restore cleanly by removing any leftover typo tail.
                    let now_len = ed.document().text().len();
                    if now_len > base_len {
                        let buf = ed.buffer();
                        let mut s = ed.document().iter_at_byte(base_len).unwrap();
                        let mut e = buf.end_iter();
                        buf.begin_user_action();
                        buf.delete(&mut s, &mut e);
                        buf.end_user_action();
                    }
                }

                // 3: In-place `$…$` <-> `\[…\]` <-> `\begin{equation}` conversions
                3 => {
                    let ed = focus_editor(&state, &yoneda_p);
                    let text = ed.document().text();
                    if let Some(pos) = text.find("$x + y$") {
                        ed.place_cursor_at(pos + 3);
                        activate(&state, "win.display-math");
                        common::pump_for(Duration::from_millis(10));
                        // Promote `\[…\]` to `\begin{equation}` via toggle-environment-star, then toggle star, then demote!
                        activate(&state, "win.toggle-environment-star");
                        common::pump_for(Duration::from_millis(10));
                        activate(&state, "win.toggle-environment-star");
                        common::pump_for(Duration::from_millis(10));
                        // Undo back cleanly.
                        for _ in 0..3 {
                            if ed.buffer().can_undo() {
                                ed.buffer().undo();
                            }
                        }
                    } else if let Some(pos) = text.find("a + b") {
                        ed.place_cursor_at(pos + 1);
                        activate(&state, "win.inline-math");
                        common::pump_for(Duration::from_millis(10));
                        if ed.buffer().can_undo() {
                            ed.buffer().undo();
                        }
                    }
                }

                // 4: `\text{…}` toggle + `\left…\right` + delimiter-size cycling
                4 => {
                    let ed = focus_editor(&state, &analysis_p);
                    let text = ed.document().text();
                    if let Some(pos) = text.find("(x + y)") {
                        ed.place_cursor_at(pos + 2);
                        activate(&state, "win.toggle-left-right");
                        common::pump_for(Duration::from_millis(8));
                        activate(&state, "win.cycle-delimiter-size");
                        common::pump_for(Duration::from_millis(8));
                        activate(&state, "win.cycle-delimiter-size");
                        common::pump_for(Duration::from_millis(8));
                        // Toggle `\text{...}` on a selection inside math.
                        if let Some(x_pos) = ed.document().text().find("x + y") {
                            let a = ed.document().iter_at_byte(x_pos).unwrap();
                            let b = ed.document().iter_at_byte(x_pos + 1).unwrap();
                            ed.buffer().select_range(&b, &a);
                            activate(&state, "win.math-text");
                            common::pump_for(Duration::from_millis(8));
                            ed.buffer().undo();
                        }
                        for _ in 0..3 {
                            if ed.buffer().can_undo() {
                                ed.buffer().undo();
                            }
                        }
                    } else if let Some(pos) = text.find("\\left\\|x\\right\\|") {
                        ed.place_cursor_at(pos + 7);
                        activate(&state, "win.toggle-left-right");
                        common::pump_for(Duration::from_millis(8));
                        if ed.buffer().can_undo() {
                            ed.buffer().undo();
                        }
                    }
                }

                // 5: `Change Environment…` family switching (theorem/lemma/proposition or align*/gather*)
                5 => {
                    let ed = focus_editor(&state, &yoneda_p);
                    let text = ed.document().text();
                    let target = if rng.bool() {
                        text.find("presheaf $F$").map(|p| (p, "theorem"))
                    } else {
                        text.find("\\Hom_{\\mathcal{D}}").map(|p| (p, "gather*"))
                    };
                    if let Some((pos, new_env)) = target {
                        ed.place_cursor_at(pos + 2);
                        activate(&state, "win.change-environment");
                        common::pump_for(Duration::from_millis(10));
                        if let Some(entry) = envtools::prompt_entry() {
                            entry.set_text(new_env);
                            entry.emit_activate();
                            common::pump_for(Duration::from_millis(15));
                            assert!(
                                ed.document()
                                    .text()
                                    .contains(&format!("\\begin{{{new_env}}}")),
                                "{step_tag}: change-environment to {new_env} did not apply"
                            );
                            if ed.buffer().can_undo() {
                                ed.buffer().undo();
                            }
                        }
                    }
                }

                // 6: `tikzcd` & `align*` column alignment (`win.align-columns`)
                6 => {
                    let ed = focus_editor(&state, &yoneda_p);
                    let text = ed.document().text();
                    let needle = if rng.bool() {
                        "\\arrow[r, \"f\"]"
                    } else {
                        "\\Hom_{\\mathcal{D}}"
                    };
                    if let Some(pos) = text.find(needle) {
                        ed.place_cursor_at(pos + 2);
                        activate(&state, "win.align-columns");
                        common::pump_for(Duration::from_millis(10));
                        if rng.bool() && ed.buffer().can_undo() {
                            ed.buffer().undo();
                        }
                    }
                }

                // 7: Cross-reference & BibTeX completion queries
                7 => {
                    let ed = focus_editor(&state, &yoneda_p);
                    let queries = [
                        ("\\eqref{", "}"),
                        ("\\cite{grothendieck", "}"),
                        ("\\ref{yoneda", "}"),
                        ("\\cref{lem:", "}"),
                    ];
                    let (pre, suf) = queries[rng.usize(queries.len())];
                    let end_off = ed.document().text().len();
                    {
                        let buf = ed.buffer();
                        let mut it = buf.end_iter();
                        buf.begin_user_action();
                        buf.insert(&mut it, &format!("\n{pre}{suf}"));
                        buf.end_user_action();
                    }
                    ed.place_cursor_at(end_off + 1 + pre.len());
                    common::pump_for(Duration::from_millis(8));
                    let _ = completion::show(&state, &ed);
                    let items = completion::items_at_cursor(&state, &ed);
                    assert!(
                        !items.is_empty(),
                        "{step_tag}: completion for {pre:?} returned empty"
                    );
                    completion::hide(&state, &ed);
                    ed.buffer().undo();
                }

                // 8: Hovering `\ref` / `\eqref` / `\cref` / `\cite` / `\label[lemma]{...}`
                8 => {
                    let (path, targets): (&Path, &[(&str, usize)]) = if rng.bool() {
                        (
                            &yoneda_p,
                            &[
                                ("\\eqref{eq:adj}", 7),
                                ("\\cref{lem:yoneda}", 6),
                                ("\\cite{ega1}", 6),
                                ("\\label[lemma]{lem:yoneda}", 14),
                            ],
                        )
                    } else {
                        (
                            &main_p,
                            &[
                                ("\\cite{stacks}", 6),
                                ("\\cref{lem:yoneda}", 6),
                                ("\\eqref{eq:adj}", 7),
                            ],
                        )
                    };
                    let ed = focus_editor(&state, path);
                    let (needle, delta) = targets[rng.usize(targets.len())];
                    if let Some(pos) = ed.document().text().find(needle) {
                        let _ = hover::show_at(&ed, pos + delta, Trigger::Keyboard);
                        common::pump_for(Duration::from_millis(12));
                        hover::hide(ed.view());
                    }
                }

                // 9: `win.goto-definition` & `goto::back` + `win.find-references`
                9 => {
                    let ed = focus_editor(&state, &main_p);
                    let targets = [
                        ("\\cref{lem:yoneda}", 6),
                        ("\\eqref{eq:adj}", 7),
                        ("\\cite{ega1}", 6),
                    ];
                    let (needle, delta) = targets[rng.usize(targets.len())];
                    if let Some(pos) = ed.document().text().find(needle) {
                        ed.place_cursor_at(pos + delta);
                        if rng.bool() {
                            activate(&state, "win.goto-definition");
                            common::pump_for(Duration::from_millis(15));
                            if goto::can_go_back(&state) {
                                let _ = goto::back(&state);
                                common::pump_for(Duration::from_millis(10));
                            }
                        } else {
                            activate(&state, "win.find-references");
                            common::pump_for(Duration::from_millis(20));
                            let rows = labels::reference_rows(&state);
                            assert!(
                                !rows.is_empty(),
                                "{step_tag}: find-references for {needle} returned no rows"
                            );
                            labels::close_references(&state);
                            common::pump_for(Duration::from_millis(10));
                        }
                    }
                }

                // 10: Quick Open `@` Symbol jump (`win.goto-symbol`) & `#` Label jump
                10 => {
                    if rng.bool() {
                        activate(&state, "win.goto-symbol");
                        common::pump_until(TIMEOUT, || quick_open::is_open(&state));
                        let sym_queries = ["@Yoneda", "@Main", "@Analytic"];
                        let q = sym_queries[rng.usize(sym_queries.len())];
                        palette::set_query(&state, q);
                        common::pump_for(Duration::from_millis(10));
                        let rows = palette::visible_rows(&state);
                        assert!(
                            !rows.is_empty(),
                            "{step_tag}: quick open symbol query {q:?} had no results"
                        );
                        assert!(palette::activate_selected(&state));
                        common::pump_until(TIMEOUT, || !quick_open::is_open(&state));
                        common::pump_for(Duration::from_millis(15));
                    } else {
                        quick_open::show(&state);
                        common::pump_until(TIMEOUT, || quick_open::is_open(&state));
                        let lbl_queries = ["#lem:yoneda", "#eq:adj", "#thm:main", "#eq:todd"];
                        let q = lbl_queries[rng.usize(lbl_queries.len())];
                        palette::set_query(&state, q);
                        common::pump_for(Duration::from_millis(10));
                        let rows = palette::visible_rows(&state);
                        assert!(
                            !rows.is_empty(),
                            "{step_tag}: quick open label query {q:?} had no results"
                        );
                        assert!(palette::activate_selected(&state));
                        common::pump_until(TIMEOUT, || !quick_open::is_open(&state));
                        common::pump_for(Duration::from_millis(15));
                    }
                }

                // 11: Outline `\label` filter & `outline.focus-active-chapter`
                11 => {
                    state.sidebar.split.set_show_sidebar(true);
                    state.sidebar.stack.set_visible_child_name(PAGE_OUTLINE);
                    let _ = focus_editor(&state, &files[rng.usize(files.len())]);
                    let filters = [
                        "lem:yoneda",
                        "thm:main",
                        "prop:rep",
                        "sec:analysis",
                        "Yoneda",
                    ];
                    let q = filters[rng.usize(filters.len())];
                    outline_panel::set_filter(&state, q);
                    common::pump_for(Duration::from_millis(15));
                    let (res, _) = outline_panel::filter_results(&state);
                    assert!(
                        !res.is_empty(),
                        "{step_tag}: outline filter {q:?} returned empty"
                    );
                    outline_panel::set_filter(&state, "");
                    common::pump_for(Duration::from_millis(10));
                    if let Some(page) = outline_panel::page(&state) {
                        WidgetExt::activate_action(&page, "outline.focus-active-chapter", None)
                            .expect("outline.focus-active-chapter");
                        common::pump_for(Duration::from_millis(10));
                    }
                }

                // 12: Files tree reveal + TeX-macro-safe Whole-Word Find (`\phi` vs `\varphi`)
                12 => {
                    let ed = focus_editor(&state, &analysis_p);
                    activate(&state, "win.reveal-in-files");
                    common::pump_for(Duration::from_millis(15));
                    find_bar::show(&state);
                    if let Some(bar) = find_bar::bar(&state) {
                        bar.set_options(false, true, false);
                        bar.search_now("\\phi");
                        common::pump_until(TIMEOUT, || bar.status().total.is_some());
                        find_bar::step(&state, rng.bool());
                        common::pump_for(Duration::from_millis(10));
                        if let Some((a, b)) = ed.buffer().selection_bounds() {
                            let matched = ed.buffer().text(&a, &b, true);
                            assert_eq!(
                                matched.as_str(),
                                "\\phi",
                                "{step_tag}: whole-word \\phi matched {matched:?}"
                            );
                        }
                        bar.search_bar().set_search_mode(false);
                        common::pump_for(Duration::from_millis(8));
                    }
                }

                // 13: Focus/Zen Mode toggle verifying exact pane restoration
                13 => {
                    let sb = rng.bool();
                    let pdf = rng.bool();
                    let ag = rng.bool();
                    state.sidebar.split.set_show_sidebar(sb);
                    state.pdf_pane.set_visible(pdf);
                    state.agent.split.set_show_sidebar(ag);
                    common::pump_for(Duration::from_millis(8));

                    activate(&state, "win.toggle-focus-mode");
                    common::pump_for(Duration::from_millis(8));
                    assert!(!state.sidebar.split.shows_sidebar());
                    assert!(!state.pdf_pane.is_visible());
                    assert!(!state.agent.split.shows_sidebar());

                    activate(&state, "win.toggle-focus-mode");
                    common::pump_for(Duration::from_millis(8));
                    assert_eq!(
                        (
                            state.sidebar.split.shows_sidebar(),
                            state.pdf_pane.is_visible(),
                            state.agent.split.shows_sidebar()
                        ),
                        (sb, pdf, ag),
                        "{step_tag}: focus mode failed to restore ({sb}, {pdf}, {ag})"
                    );
                }

                // 14: PDF Two-Page Spread, Follow Cursor & Command Palette math keywords
                14 => {
                    activate(&state, "win.pdf-two-page");
                    activate(&state, "win.pdf-follow-cursor");
                    common::pump_for(Duration::from_millis(8));
                    palette::show(&state);
                    common::pump_until(TIMEOUT, || palette::is_open(&state));
                    let kws = [
                        "synctex",
                        "ampersand",
                        "numbered",
                        "theorem",
                        "zen",
                        "spread",
                    ];
                    let kw = kws[rng.usize(kws.len())];
                    palette::set_query(&state, kw);
                    common::pump_for(Duration::from_millis(5));
                    assert!(
                        !palette::visible(&state).is_empty(),
                        "{step_tag}: palette search {kw:?} returned empty"
                    );
                    palette::close(&state);
                    common::pump_until(TIMEOUT, || !palette::is_open(&state));
                }

                // 15: `Ctrl+K` Inline Edit inside a `proof` + Light <-> Dark `adw::ColorScheme` toggle
                15 => {
                    let scheme = if rng.bool() {
                        adw::ColorScheme::ForceDark
                    } else {
                        adw::ColorScheme::ForceLight
                    };
                    style_mgr.set_color_scheme(scheme);
                    common::pump_for(Duration::from_millis(12));

                    let ed = focus_editor(&state, &yoneda_p);
                    if let Some(pos) = ed.document().text().find("Apply \\eqref{eq:adj}") {
                        ed.place_cursor_at(pos + 2);
                        activate(&state, "win.agent-inline-edit");
                        common::pump_until(TIMEOUT, || inline::popover(&state).is_some());
                        // Toggle Light/Dark even while the inline-edit popover is live!
                        let flipped = if scheme == adw::ColorScheme::ForceDark {
                            adw::ColorScheme::ForceLight
                        } else {
                            adw::ColorScheme::ForceDark
                        };
                        style_mgr.set_color_scheme(flipped);
                        common::pump_for(Duration::from_millis(10));
                        inline::cancel(&state);
                        common::pump_until(TIMEOUT, || inline::popover(&state).is_none());
                    }
                }

                _ => unreachable!(),
            }

            check_invariants(&state, &step_tag, logged_before);
        }

        // Confirm every single chaos category ran multiple times.
        for (idx, count) in action_counts.iter().enumerate() {
            assert!(*count >= 2, "chaos category {idx} only ran {count} times");
        }

        // Restore default color scheme before teardown so later tests aren't affected.
        dismiss_transients(&state);
        style_mgr.set_color_scheme(adw::ColorScheme::Default);
        common::pump_for(Duration::from_millis(20));
        check_invariants(&state, "teardown", logged_before);

        super::close(&state);
    }
}
