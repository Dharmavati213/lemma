//! Scanner highlighting: LaTeX buffers drop GtkSourceView's language
//! and get one tag per token kind styled from the scheme, the math tint and the no-spell-check
//! tag; tagging is lazy (only lines that were in the visible window ± one screen carry tags) and
//! incremental (changes retag what the scanner re-scanned); deleted text of review hunks gets the
//! same colours.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_highlight`.
//! `UPDATE_GOLDEN=1` rewrites the golden token-to-tag files in `tests/golden/highlight/`.
//! The keystroke budget (§7, ≤ 0.5 ms p99 on `large.tex`) runs in release:
//! `scripts/broadway.sh cargo test --release -p lemma-app --test gtk_highlight -- --ignored perf`.
//! `LEMMA_TEST_SEED` / `LEMMA_TEST_OPS` (default 200) change the random-edits test.

mod common;

use gtk::prelude::*;
use lemma_agent::EditorRequest;
use lemma_app::agent_edits;
use lemma_app::document::DocRef;
use lemma_app::editor::Editor;
use lemma_app::editor::highlight::{self, Highlighter, MATH_TAG, NO_SPELL_TAG};
use lemma_app::window::WindowState;
use lemma_app::workspace::Workspace;
use lemma_config::Config;
use lemma_core::{LineIndex, Origin, ProjectRoot, TextEdit};
use lemma_syntax::{Context, LineStates, StrLines, Token, TokenKind};
use sourceview5::prelude::*;
use std::collections::BTreeMap;
use std::future::Future;
use std::ops::Range;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    git_gutter_tests::configure_env();
    let ignored = std::env::args().any(|a| a == "--ignored");
    let mut tests: Vec<common::Test> = vec![
        ("latex_buffers_switch_to_the_scanner", latex_buffers),
        ("golden_tokens_to_tags", golden_tokens_to_tags),
        ("tag_styles_follow_the_scheme", styles_follow_the_scheme),
        ("math_tint_follows_the_config", math_tint_config),
        (
            "no_spell_check_covers_exactly_the_expected_spans",
            no_spell_spans,
        ),
        (
            "only_lines_in_a_visited_window_are_tagged",
            only_visited_lines_are_tagged,
        ),
        (
            "regress_layout_validation_does_not_retag",
            validation_does_not_retag,
        ),
        (
            "lines_moved_into_view_by_layout_are_tagged",
            lines_moved_into_view,
        ),
        ("a_large_paste_tags_a_screen_before_the_frame", large_paste),
        ("edits_retag_the_converged_range", edits_retag),
        ("random_edits_match_a_fresh_scan", random_edits),
        (
            "lone_carriage_returns_are_tagged_exactly",
            lone_carriage_returns,
        ),
        (
            "large_documents_are_coloured_while_their_states_build",
            large_document_before_states,
        ),
        ("phantom_text_has_syntax_colours", phantom_text),
        ("attrs_for_colours_text_from_a_context", attrs_for_text),
        ("detach_disconnects_everything", detach),
    ];
    tests.extend_from_slice(line_states::TESTS);
    document_tests::append_tests(&mut tests, ignored);
    git_gutter_tests::append_tests(&mut tests, ignored);
    if ignored {
        tests.push(("perf_highlight_keystroke_large_tex", perf_keystroke));
        tests.push(("perf_highlight_paste_10k", perf_paste));
        tests.push(("perf_open_tex_documents", perf_open_documents));
    }
    common::run(&tests)
}

const TIMEOUT: Duration = Duration::from_secs(30);

const KINDS: [TokenKind; 20] = [
    TokenKind::Text,
    TokenKind::Command,
    TokenKind::Sectioning,
    TokenKind::Begin,
    TokenKind::End,
    TokenKind::EnvName,
    TokenKind::Brace,
    TokenKind::Bracket,
    TokenKind::Special,
    TokenKind::MathDelim,
    TokenKind::Math,
    TokenKind::MathCommand,
    TokenKind::Comment,
    TokenKind::Verbatim,
    TokenKind::LabelArg,
    TokenKind::RefArg,
    TokenKind::CiteArg,
    TokenKind::FileArg,
    TokenKind::PackageArg,
    TokenKind::KeyArg,
];

fn block_on<F: Future>(f: F) -> F::Output {
    glib::MainContext::default().block_on(f)
}

struct Fixture {
    state: Rc<WindowState>,
    dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.window.destroy();
    }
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
        let editor = block_on(self.state.open_file(&self.dir.join(file))).expect("open");
        // Until the view has its size and the scanner states exist.
        common::pump_until(TIMEOUT, || {
            editor.view().height() > 0 && editor.document().has_line_states()
        });
        if let Some(h) = highlight::highlighter(&editor) {
            h.flush();
        }
        editor
    }
}

fn hl(editor: &Editor) -> Rc<Highlighter> {
    highlight::highlighter(editor).expect("the editor is highlighted")
}

fn fixture_text(rel: &str) -> String {
    std::fs::read_to_string(common::fixtures().join(rel)).unwrap()
}

fn golden_dir() -> PathBuf {
    common::manifest_dir().join("tests/golden/highlight")
}

// ----- tag spans: from the buffer, and expected from a fresh scan -----

/// One tagged span: `\n` line, byte range within the line, short tag name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Span {
    line: u32,
    start: u32,
    end: u32,
    tag: &'static str,
}

/// Our tags, by full name and short name.
fn our_tags() -> Vec<(&'static str, &'static str)> {
    let mut tags: Vec<(&str, &str)> = KINDS
        .iter()
        .filter_map(|&k| highlight::tag_name(k))
        .map(|name| (name, name.trim_start_matches("lemma-syntax-")))
        .collect();
    tags.push((MATH_TAG, "math"));
    tags.push((NO_SPELL_TAG, "no-spell"));
    tags
}

/// Every range of our tags in the editor's buffer, cut at line ends (a stale line may carry a
/// tag across its `\n`: text typed inside a tagged range takes the tag).
fn buffer_spans(editor: &Editor) -> Vec<Span> {
    let buffer = editor.buffer();
    let doc = editor.document();
    let table = buffer.tag_table();
    let pos = |iter: &gtk::TextIter| {
        let offset = doc.byte_offset(iter);
        doc.line_index().position(offset)
    };
    let mut spans = Vec::new();
    for (name, short) in our_tags() {
        let tag = table.lookup(name).expect("tag exists");
        let mut push = |from: &gtk::TextIter, to: &gtk::TextIter| {
            let ((l0, c0), (l1, c1)) = (pos(from), pos(to));
            for line in l0..=l1 {
                let start = if line == l0 { c0 } else { 0 };
                let end = if line == l1 {
                    c1
                } else {
                    doc.line_index().line_range(line).len() as u32
                };
                if start < end {
                    spans.push(Span {
                        line,
                        start,
                        end,
                        tag: short,
                    });
                }
            }
        };
        let mut iter = buffer.start_iter();
        let mut begin = iter.starts_tag(Some(&tag)).then_some(iter);
        while iter.forward_to_tag_toggle(Some(&tag)) {
            if iter.starts_tag(Some(&tag)) {
                begin = Some(iter);
            } else if let Some(b) = begin.take() {
                push(&b, &iter);
            }
        }
        if let Some(b) = begin {
            push(&b, &buffer.end_iter());
        }
    }
    spans.sort();
    spans
}

fn is_math(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Math | TokenKind::MathCommand | TokenKind::MathDelim
    )
}

/// The spans a fresh scan of `text` gives line `line` (the oracle): one per token with a tag,
/// maximal runs of no-spell tokens, and math runs (continued across a `&` before math, at the
/// line start or after math).
fn expected_line(states: &LineStates, line: u32, text: &str, out: &mut Vec<Span>) {
    let mut tokens: Vec<Token> = Vec::new();
    states.tokens(line, text, &mut tokens);
    let names: BTreeMap<&str, &str> = our_tags().into_iter().collect();
    let push_run = |runs: &mut Vec<Span>, t: &Token, tag: &'static str| match runs
        .iter_mut()
        .rev()
        .find(|s| s.tag == tag)
    {
        Some(last) if last.end == t.start && last.line == line => last.end = t.end,
        _ => runs.push(Span {
            line,
            start: t.start,
            end: t.end,
            tag,
        }),
    };
    let mut runs = Vec::new();
    let mut in_math = false;
    for (i, t) in tokens.iter().enumerate() {
        if let Some(name) = highlight::tag_name(t.kind) {
            out.push(Span {
                line,
                start: t.start,
                end: t.end,
                tag: names[name],
            });
        }
        if t.kind.no_spell() {
            push_run(&mut runs, t, "no-spell");
        }
        let next_math = tokens.get(i + 1).is_some_and(|n| is_math(n.kind));
        in_math =
            is_math(t.kind) || (t.kind == TokenKind::Special && next_math && (i == 0 || in_math));
        if in_math {
            push_run(&mut runs, t, "math");
        }
    }
    out.extend(runs);
}

/// Fresh scanner states of the document's text, with its rules.
fn fresh_states(doc: &DocRef, text: &str) -> (LineStates, LineIndex) {
    let index = LineIndex::new(text);
    let mut states = LineStates::new(doc.scan_config());
    states.rebuild(&StrLines {
        text,
        index: &index,
    });
    (states, index)
}

fn expected_spans(doc: &DocRef, lines: Range<u32>) -> Vec<Span> {
    let text = doc.text();
    let (states, index) = fresh_states(doc, &text);
    let mut out = Vec::new();
    for line in lines.start..lines.end.min(index.line_count()) {
        expected_line(&states, line, &text[index.line_range(line)], &mut out);
    }
    out.sort();
    out
}

fn spans_in(spans: &[Span], lines: &Range<u32>) -> Vec<Span> {
    spans
        .iter()
        .filter(|s| lines.contains(&s.line))
        .cloned()
        .collect()
}

/// The golden text: one span per line, with the text it covers.
fn render(spans: &[Span], text: &str) -> String {
    let index = LineIndex::new(text);
    let mut out = String::new();
    for s in spans {
        let line = &text[index.line_range(s.line)];
        out.push_str(&format!(
            "{}:{}-{} {} {:?}\n",
            s.line + 1,
            s.start,
            s.end,
            s.tag,
            &line[s.start as usize..s.end as usize]
        ));
    }
    out
}

// ----- tests -----

fn latex_buffers() {
    let f = fixture(
        "language",
        &[
            ("main.tex", "\\section{A} (x) [y] {z}\n$x$\n"),
            ("pkg.sty", "\\def\\x{1}\n"),
            ("refs.bib", "@book{a, title={T}}\n"),
            ("notes.txt", "plain\n"),
        ],
    );
    // A LaTeX buffer never gets GtkSourceView's language, not even before the highlighter
    // attaches (taking it away again freed its parsed definitions, so every document opened
    // parsed `latex.lang` once more).
    for name in ["x.tex", "x.sty", "x.cls", "x.ltx", "x.dtx"] {
        let buffer = lemma_app::document::new_buffer(std::path::Path::new(name));
        assert!(buffer.language().is_none(), "{name}");
    }
    let tex = f.open("main.tex");
    assert!(
        tex.buffer().language().is_none(),
        "no GtkSourceView language"
    );
    // Brackets are matched by `editor::pairs` (WP3.9), which knows comments, escapes and `\left`.
    assert!(!tex.buffer().is_highlight_matching_brackets());
    let table = tex.buffer().tag_table();
    for (name, _) in our_tags() {
        assert!(table.lookup(name).is_some(), "tag {name}");
    }
    let mut names = Vec::new();
    table.foreach(|tag| {
        if let Some(name) = tag.name() {
            names.push(name.to_string());
        }
    });
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("latex:")
                || (n.starts_with("gtksourceview:") && n != NO_SPELL_TAG)),
        "GtkSourceView's own highlighting left tags: {names:?}"
    );
    // The visible lines are tagged once the view is shown.
    assert!(hl(&tex).is_current(0) && hl(&tex).is_current(1));
    assert_eq!(
        buffer_spans(&tex),
        expected_spans(tex.document(), 0..3),
        "the first lines carry their tokens' tags"
    );
    // Other LaTeX files too; BibTeX and plain text keep their language.
    let sty = f.open("pkg.sty");
    assert!(highlight::highlighter(&sty).is_some());
    let bib = f.open("refs.bib");
    assert_eq!(
        bib.buffer()
            .language()
            .map(|l| l.id().to_string())
            .as_deref(),
        Some("bibtex")
    );
    assert!(highlight::highlighter(&bib).is_none());
    let txt = f.open("notes.txt");
    assert!(highlight::highlighter(&txt).is_none());
    // Attaching twice does nothing.
    highlight::attach(&f.state, &tex);
    assert_eq!(buffer_spans(&tex), expected_spans(tex.document(), 0..3));
}

fn golden_tokens_to_tags() {
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let cases = [
        ("main", fixture_text("proj/main.tex")),
        ("yoneda", fixture_text("proj/chapters/yoneda.tex")),
        (
            "syntax",
            std::fs::read_to_string(golden_dir().join("syntax.tex")).unwrap(),
        ),
    ];
    let mut failures = Vec::new();
    for (name, text) in cases {
        let file = format!("{name}.tex");
        let f = fixture(&format!("golden-{name}"), &[(&file, &text)]);
        let ed = f.open(&file);
        let h = hl(&ed);
        h.tag_all();
        let count = ed.document().line_index().line_count();
        assert!((0..count).all(|l| h.is_current(l)));
        let spans = buffer_spans(&ed);
        // The buffer carries exactly the tags of a fresh scan …
        assert_eq!(spans, expected_spans(ed.document(), 0..count), "{name}");
        // … and the scan's mapping to tags is the recorded one.
        let got = render(&spans, &text);
        let path = golden_dir().join(format!("{name}.golden"));
        if update {
            std::fs::write(&path, &got).unwrap();
            continue;
        }
        let want = std::fs::read_to_string(&path)
            .unwrap_or_else(|_| panic!("missing {} (run with UPDATE_GOLDEN=1)", path.display()));
        if got != want {
            let first = got
                .lines()
                .zip(want.lines())
                .find(|(g, w)| g != w)
                .map(|(g, w)| format!("got  {g}\nwant {w}"))
                .unwrap_or_else(|| "lengths differ".into());
            failures.push(format!("{}: first difference:\n{first}", path.display()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

const SAMPLE: &str = "\\section{Intro}\\label{s}\n\
Let $x \\in X$ by \\cite{K}. % note\n\
\\begin{align}\n  a &= b \\\\\n\\end{align}\n\
\\input{file} \\verb|v| x\\%y~z\n";

fn rgba(spec: &str) -> gtk::gdk::RGBA {
    gtk::gdk::RGBA::parse(spec).unwrap()
}

/// What the scheme says `kind` looks like: foreground and whether it is bold.
fn scheme_look(
    scheme: &sourceview5::StyleScheme,
    kind: TokenKind,
) -> (Option<gtk::gdk::RGBA>, Option<bool>) {
    let style = highlight::scheme_style(Some(scheme), kind);
    let fg = style
        .as_ref()
        .filter(|s| s.is_foreground_set())
        .and_then(|s| s.foreground())
        .map(|c| rgba(&c));
    let bold = style
        .as_ref()
        .filter(|s| s.is_bold_set())
        .map(|s| s.is_bold());
    (fg, bold)
}

fn styles_follow_the_scheme() {
    let f = fixture("styles", &[("main.tex", SAMPLE)]);
    let ed = f.open("main.tex");
    let h = hl(&ed);
    let tagged = h.tagged_lines();
    let manager = sourceview5::StyleSchemeManager::default();
    for id in [
        "Adwaita",
        "Adwaita-dark",
        "solarized-light",
        "kate-dark",
        "classic",
    ] {
        let scheme = manager.scheme(id).expect("scheme installed");
        ed.set_style_scheme(Some(&scheme));
        for kind in KINDS {
            let Some(tag) = h.tag(kind) else {
                assert!(highlight::tag_name(kind).is_none());
                continue;
            };
            let (fg, bold) = scheme_look(&scheme, kind);
            let tag_fg = tag
                .is_foreground_set()
                .then(|| tag.foreground_rgba())
                .flatten();
            assert_eq!(tag_fg, fg, "{id}: foreground of {kind:?}");
            match bold {
                Some(true) => assert_eq!(tag.weight(), 700, "{id}: {kind:?} is bold"),
                Some(false) => assert_eq!(tag.weight(), 400, "{id}: {kind:?} is normal"),
                None => assert!(!tag.is_weight_set(), "{id}: {kind:?} keeps the weight"),
            }
        }
        // The math tag has math's colour, and its tint is that colour at `editor.math_tint` (6)
        // percent.
        let math = highlight::math_color(Some(&scheme)).expect("math colour");
        assert_eq!(h.math_tag().foreground_rgba(), Some(math), "{id}");
        assert_eq!(scheme_look(&scheme, TokenKind::Math).0, Some(math), "{id}");
        let tint = h.math_tag().background_rgba().expect("tint");
        assert_eq!(
            (tint.red(), tint.green(), tint.blue()),
            (math.red(), math.green(), math.blue()),
            "{id}"
        );
        assert!((tint.alpha() - 0.06 * math.alpha()).abs() < 1e-4, "{id}");
        // Restyling moves no tag.
        assert_eq!(h.tagged_lines(), tagged);
        assert_eq!(buffer_spans(&ed), expected_spans(ed.document(), 0..8));
    }
    // The scheme decides: commands follow `def:statement` in Adwaita-dark (no `def:keyword`),
    // math `def:constant` (no `def:special-constant`), environment names `def:type`.
    let dark = manager.scheme("Adwaita-dark").unwrap();
    ed.set_style_scheme(Some(&dark));
    let command = h.tag(TokenKind::Command).unwrap();
    assert_eq!(command.foreground_rgba(), Some(rgba("#FFA348")));
    assert_eq!(command.weight(), 700);
    let math = h.math_tag();
    assert_eq!(math.foreground_rgba(), Some(rgba("#7D8AC7")));
    assert!(!math.is_weight_set());
    let env = h.tag(TokenKind::EnvName).unwrap();
    assert_eq!(env.foreground_rgba(), Some(rgba("#5BC8AF")));
    // In cobalt, `def:special-constant` exists and is bold; math commands, shown over the math
    // tag, stay normal (their `def:function` is not bold).
    ed.set_style_scheme(manager.scheme("cobalt").as_ref());
    assert_eq!(math.foreground_rgba(), Some(rgba("#ff0044")));
    assert_eq!(math.weight(), 700);
    let math_command = h.tag(TokenKind::MathCommand).unwrap();
    assert_eq!(math_command.foreground_rgba(), Some(rgba("#cccccc")));
    assert_eq!(math_command.weight(), 400);
    // No scheme: no styles at all; the tint takes the text colour.
    ed.set_style_scheme(None);
    assert!(!command.is_foreground_set() && !command.is_weight_set());
    assert!(!math.is_foreground_set() && math.is_background_set());
}

fn math_tint_config() {
    let f = fixture_with("tint", &[("main.tex", SAMPLE)], |c| c.editor.math_tint = 20);
    let ed = f.open("main.tex");
    let h = hl(&ed);
    let tint = h.math_tag();
    let alpha = |tag: &gtk::TextTag| tag.background_rgba().map(|c| c.alpha());
    let math = highlight::math_color(ed.buffer().style_scheme().as_ref()).unwrap();
    assert!((alpha(&tint).unwrap() - 0.2 * math.alpha()).abs() < 1e-4);
    // A config reload applies at once, without retagging.
    let spans = buffer_spans(&ed);
    let mut config = (*f.state.config.get()).clone();
    config.editor.math_tint = 0;
    f.state.set_config(Rc::new(config.clone()));
    assert!(
        !tint.is_background_set(),
        "math_tint = 0 turns the tint off"
    );
    config.editor.math_tint = 100;
    f.state.set_config(Rc::new(config));
    assert!((alpha(&tint).unwrap() - math.alpha()).abs() < 1e-4);
    assert_eq!(buffer_spans(&ed), spans);
    // The tint covers the math runs, including the `&` of an align row.
    let tint_text: Vec<String> = spans
        .iter()
        .filter(|s| s.tag == "math")
        .map(|s| {
            let line = ed.document().line_text(s.line).unwrap();
            line[s.start as usize..s.end as usize].to_owned()
        })
        .collect();
    assert_eq!(tint_text, ["$x \\in X$", "  a &= b \\\\"]);
}

fn no_spell_spans() {
    let text = "Proof: see \\cite{Key}, \\ref{thm:a} and \\label{lab}; \\emph{checked words} $x+y$.\n\
% comment words\n\
\\begin{theorem}[Named result] Body text \\textbf{bold words}.\\end{theorem}\n\
\\usepackage[opt]{pkg} \\input{file/name} \\includegraphics{fig.pdf} \\bibliography{refs}\n\
Math \\(a\\) and $\\text{inner text}$ end.\n\
\\verb|xx yy| tail \\caption{A caption} \\footnote{A note}\n\
\\newtheorem{lem}[thm]{Lemma} \\hyperref[sec:a]{the text} \\crefname{lem}{lemma}{lemmas}\n\
\\DeclareMathOperator{\\coker}{coker} A \\arrow[rr, \"f\"] \\draw[thick] (0,0);\n";
    // The text each no-spell span covers, line by line, in order.
    let expected: [&[&str]; 8] = [
        &[
            "\\cite{Key}",
            "\\ref{thm:a}",
            "\\label{lab}",
            "\\emph{",
            "}",
            "$x+y$",
        ],
        &["% comment words"],
        &["\\begin{theorem}[", "]", "\\textbf{", "}", "\\end{theorem}"],
        &[
            "\\usepackage[opt]{pkg}",
            "\\input{file/name}",
            "\\includegraphics{fig.pdf}",
            "\\bibliography{refs}",
        ],
        &["\\(a\\)", "$\\text{", "}$"],
        &["\\verb|xx yy|", "\\caption{", "}", "\\footnote{", "}"],
        // Theorem counters, hyperref labels, cleveref counter names, operator names and TikZ
        // options (E1-4).
        &[
            "\\newtheorem{lem}[thm]{",
            "}",
            "\\hyperref[sec:a]{",
            "}",
            "\\crefname{lem}{",
            "}{",
            "}",
        ],
        &[
            "\\DeclareMathOperator{\\coker}{coker}",
            "\\arrow[rr, \"f\"]",
            "\\draw[thick]",
        ],
    ];
    let f = fixture("no-spell", &[("main.tex", text)]);
    let ed = f.open("main.tex");
    let doc = ed.document();
    let got: Vec<Vec<String>> = (0..8)
        .map(|line| {
            let line_text = doc.line_text(line).unwrap();
            buffer_spans(&ed)
                .iter()
                .filter(|s| s.tag == "no-spell" && s.line == line)
                .map(|s| line_text[s.start as usize..s.end as usize].to_owned())
                .collect()
        })
        .collect();
    let want: Vec<Vec<String>> = expected
        .iter()
        .map(|l| l.iter().map(|s| s.to_string()).collect())
        .collect();
    assert_eq!(got, want);
    // The tag is the one libspelling looks up, and checked text has none of it.
    let buffer = ed.buffer();
    let tag = buffer.tag_table().lookup(NO_SPELL_TAG).unwrap();
    assert_eq!(tag, hl(&ed).no_spell_tag());
    let at = |line: i32, col: i32| buffer.iter_at_line_offset(line, col).unwrap();
    assert!(!at(0, 0).has_tag(&tag), "\"Proof\" is checked");
    assert!(!at(0, 59).has_tag(&tag), "\\emph text is checked");
    assert!(at(0, 17).has_tag(&tag), "citation keys are not");
}

/// Lines `(first, last)` the test sees in the view (independently of the highlighter).
fn visible_lines(ed: &Editor) -> (u32, u32) {
    let view = ed.view();
    let rect = view.visible_rect();
    let doc = ed.document();
    let line = |y: i32| {
        let (iter, _) = view.line_at_y(y);
        doc.line_index().line_of(doc.byte_offset(&iter))
    };
    (line(rect.y()), line(rect.y() + rect.height() - 1))
}

fn union(ranges: &[Range<u32>]) -> Vec<Range<u32>> {
    let mut sorted = ranges.to_vec();
    sorted.sort_by_key(|r| r.start);
    let mut out: Vec<Range<u32>> = Vec::new();
    for r in sorted {
        match out.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

fn only_visited_lines_are_tagged() {
    let f = fixture("lazy", &[("large.tex", &fixture_text("large.tex"))]);
    let ed = f.open("large.tex");
    let h = hl(&ed);
    let doc = ed.document();
    let count = doc.line_index().line_count();
    assert_eq!(count, 60_004);
    let window = h.window().expect("a window");
    let mut visited = vec![window.tagged.clone()];
    assert_eq!(h.tagged_lines(), visited, "only the first window is tagged");
    assert!(window.tagged.end < 200, "{window:?}");
    // Jump around the first third of the document.
    let adjustment = ed.view().vadjustment().unwrap();
    for k in [3.0, 1.0, 7.5, 7.6, 12.0, 2.0, 30.0] {
        adjustment.set_value(adjustment.upper() * k / 100.0);
        h.flush();
        let window = h.window().unwrap();
        let (first, last) = visible_lines(&ed);
        assert!(
            window.visible.start <= first && last < window.visible.end,
            "the window {window:?} covers the visible lines {first}..={last}"
        );
        let screen = window.visible.len() as u32;
        assert_eq!(
            window.tagged.start,
            window.visible.start.saturating_sub(screen)
        );
        assert_eq!(window.tagged.end, (window.visible.end + screen).min(count));
        visited.push(window.tagged.clone());
        assert_eq!(h.tagged_lines(), union(&visited));
    }
    // Nothing outside them carries a tag, and what they carry is exact.
    let spans = buffer_spans(&ed);
    for s in &spans {
        assert!(
            h.is_tagged(s.line),
            "a tag on line {} outside every window",
            s.line + 1
        );
    }
    for r in union(&visited) {
        assert_eq!(
            spans_in(&spans, &r),
            expected_spans(doc, r.clone()),
            "{r:?}"
        );
    }
    // Scrolling through everything tags everything (and nothing twice: the work is per line).
    let mut value = 0.0;
    loop {
        adjustment.set_value(value);
        h.flush();
        if value >= adjustment.upper() - adjustment.page_size() {
            break;
        }
        value =
            (value + adjustment.page_size() * 1.5).min(adjustment.upper() - adjustment.page_size());
    }
    assert_eq!(h.tagged_lines(), vec![0..count]);
    assert!((0..count).all(|l| h.is_current(l)));
}

/// GTK validates a long text's layout in the background, and every step grows the scroll range
/// (`Adjustment::changed`). Those steps must not each start a tagging pass: on a 180k-line text
/// that starved the main loop (a `:wq` regression test timed out opening the file).
fn validation_does_not_retag() {
    let large = fixture_text("large.tex");
    let big = [large.as_str(), &large, &large].concat();
    let f = fixture("validation", &[("big.tex", &big)]);
    // Count the range changes from the moment the tab exists.
    let changes = Rc::new(std::cell::Cell::new(0u32));
    let seen = changes.clone();
    f.state.tab_view.connect_page_attached(move |_, page, _| {
        if let Ok(scroller) = page.child().downcast::<gtk::ScrolledWindow>() {
            let seen = seen.clone();
            scroller
                .vadjustment()
                .connect_changed(move |_| seen.set(seen.get() + 1));
        }
    });
    let editor = block_on(f.state.open_file(&f.dir.join("big.tex"))).unwrap();
    let h = hl(&editor);
    let adjustment = editor.view().vadjustment().unwrap();
    // Until GTK has laid out the whole text (the range stops growing).
    let mut last = adjustment.upper();
    let mut quiet = 0;
    common::pump_until(Duration::from_secs(120), || {
        common::pump_for(Duration::from_millis(50));
        if adjustment.upper() == last {
            quiet += 1;
        } else {
            quiet = 0;
            last = adjustment.upper();
        }
        quiet >= 10 && editor.document().has_line_states()
    });
    let passes = h.passes();
    println!(
        "    {} range changes while GTK laid the text out; {passes} tagging passes",
        changes.get()
    );
    assert!(changes.get() > 20, "GTK validated the layout in steps");
    assert!(
        passes <= 10,
        "{passes} tagging passes for {} range changes",
        changes.get()
    );
    h.flush();
    window_matches(&editor, &h);
}

/// Lines can come into view without a scroll or an edit: a tall band above them (a review
/// hunk's deleted text, reading mode) shrinks. They are tagged once the main loop is idle.
fn lines_moved_into_view() {
    let text: String = (0..600)
        .map(|i| format!("Line {i} with \\emph{{x}} and $y_{i}$.\n"))
        .collect();
    let f = fixture("moved", &[("main.tex", &text)]);
    let ed = f.open("main.tex");
    let h = hl(&ed);
    let buffer = ed.buffer();
    // A 6000-pixel band above line 200, as a review hunk reserves, far from the tagged top.
    let band = gtk::TextTag::new(None);
    buffer.tag_table().add(&band);
    band.set_pixels_above_lines(6000);
    let start = buffer.iter_at_line(200).unwrap();
    let mut end = start;
    end.forward_to_line_end();
    buffer.apply_tag(&band, &start, &end);
    common::pump_for(Duration::from_millis(200));
    // Line 199 at the top: the band fills the rest of the screen.
    let adjustment = ed.view().vadjustment().unwrap();
    let (y, _) = ed.view().line_yrange(&buffer.iter_at_line(199).unwrap());
    adjustment.set_value(f64::from(y));
    h.flush();
    let before = h.window().unwrap();
    assert!(before.visible.end <= 202, "{before:?}");
    // The band goes (the hunk was decided): the lines below it come up into view, without a
    // scroll or an edit.
    let value = adjustment.value();
    band.set_pixels_above_lines(0);
    common::pump_until(TIMEOUT, || {
        let (first, last) = visible_lines(&ed);
        last >= before.tagged.end && (first..=last).all(|l| h.is_current(l))
    });
    assert_eq!(adjustment.value(), value, "no scroll happened");
    h.flush();
    window_matches(&ed, &h);
}

/// Pastes `text` at the cursor as GTK's paste does: one insertion at the cursor, which ends up
/// after it, and the view scrolls to the cursor (`gtk_text_view_scroll_mark_onscreen`, done
/// once the new lines are measured).
fn paste(ed: &Editor, text: &str) {
    let buffer = ed.buffer();
    buffer.insert_at_cursor(text);
    ed.view().scroll_mark_onscreen(&buffer.get_insert());
}

/// Lines `first..last` of `large.tex`.
fn large_lines(first: usize, last: usize) -> String {
    fixture_text("large.tex")
        .split_inclusive('\n')
        .skip(first)
        .take(last - first)
        .collect()
}

/// A paste of 1000 lines: GTK has not measured them when the highlighter looks before the
/// frame, and all of them fall in the visible rectangle. Only about a screen around the cursor
/// (the end of the pasted lines, where the view scrolls) is tagged then; the rest of the window
/// follows in the background, and the screen the view scrolls to is coloured exactly.
fn large_paste() {
    let f = fixture("paste", &[("main.tex", &large_lines(0, 3000))]);
    let ed = f.open("main.tex");
    let h = hl(&ed);
    let buffer = ed.buffer();
    let at = buffer.iter_at_line(1500).unwrap();
    buffer.place_cursor(&at);
    ed.view()
        .scroll_to_iter(&mut at.clone(), 0.0, true, 0.0, 0.5);
    common::pump_for(Duration::from_millis(100));
    h.flush();
    paste(&ed, &large_lines(10_000, 11_000));
    h.flush_visible();
    let window = h.window().unwrap();
    let cursor = ed.document().line_index().line_of(
        ed.document()
            .byte_offset(&buffer.iter_at_mark(&buffer.get_insert())),
    );
    assert_eq!(cursor, 2500);
    println!("    visible after the paste: {:?}", window.visible);
    assert!(window.visible.contains(&cursor), "{window:?}");
    assert!(window.visible.len() < 150, "{window:?}");
    let pasted = (1500..2500).filter(|&l| h.is_current(l)).count();
    assert!(
        pasted < 150,
        "{pasted} pasted lines tagged before the frame"
    );
    // Once GTK has measured the lines and scrolled, the screen and its window are exact.
    common::pump_for(Duration::from_millis(300));
    // (Under Wine GTK takes a second or two to measure them.)
    common::pump_until(TIMEOUT, || {
        let (first, last) = visible_lines(&ed);
        last - first < 150
    });
    h.flush();
    let (first, last) = visible_lines(&ed);
    assert!(
        (first..=last).contains(&cursor),
        "the view shows the cursor"
    );
    assert!((first..=last).all(|l| h.is_current(l)));
    window_matches(&ed, &h);
}

/// Type `text` at `offset` as the user (one insertion per character, like keystrokes).
fn type_at(ed: &Editor, offset: usize, text: &str) {
    let doc = ed.document();
    let mut at = offset;
    for c in text.chars() {
        let mut iter = doc.iter_at_byte(at).unwrap();
        ed.buffer().insert(&mut iter, &c.to_string());
        at += c.len_utf8();
    }
}

fn window_matches(ed: &Editor, h: &Highlighter) {
    let window = h.window().unwrap();
    let spans = buffer_spans(ed);
    for line in window.tagged.clone() {
        assert!(
            h.is_current(line),
            "line {} of the window is current",
            line + 1
        );
    }
    assert_eq!(
        spans_in(&spans, &window.tagged),
        expected_spans(ed.document(), window.tagged.clone()),
        "window {window:?}"
    );
    for s in &spans {
        assert!(h.is_tagged(s.line), "line {} carries tags", s.line + 1);
    }
}

fn edits_retag() {
    // 400 lines: a paragraph at the top, the rest plain lines.
    let mut text = String::from("\\section{Top}\nAlpha beta gamma\ndelta epsilon\nzeta eta\n\n");
    for i in 0..395 {
        text.push_str(&format!("Line {i} with \\emph{{x}} and $y_{i}$.\n"));
    }
    let f = fixture("edits", &[("main.tex", &text)]);
    let ed = f.open("main.tex");
    let h = hl(&ed);
    let doc = ed.document().clone();
    window_matches(&ed, &h);
    // An unmatched `$` makes the rest of the paragraph math; the visible lines follow at once.
    let offset = doc.line_index().line_start(1);
    type_at(&ed, offset, "$");
    h.flush();
    window_matches(&ed, &h);
    let math = h.math_tag();
    let line_iter = |line: i32| ed.buffer().iter_at_line(line).unwrap();
    assert!(
        line_iter(3).has_tag(&math),
        "the paragraph's last line is math"
    );
    assert!(!line_iter(5).has_tag(&math), "the blank line ended it");
    // Closing it on the same line restores the text.
    type_at(&ed, offset + 6, "$");
    h.flush();
    window_matches(&ed, &h);
    assert!(!line_iter(3).has_tag(&math));

    // Visit the end, then open an environment at the top that stays open to the end: the
    // visible lines (at the end) are retagged now, the tagged lines at the top become stale,
    // and the lines never visited stay untagged.
    let adjustment = ed.view().vadjustment().unwrap();
    adjustment.set_value(adjustment.upper());
    h.flush();
    let top = h.window().unwrap();
    let before = h.tagged_lines();
    assert_eq!(
        before.len(),
        2,
        "the top and the end are tagged: {before:?}"
    );
    let at = doc.line_index().line_start(5);
    doc.apply_edits(
        &[TextEdit::insert(at, "\\begin{equation}\n")],
        Origin::Agent { call: 1 },
    )
    .unwrap();
    h.flush();
    window_matches(&ed, &h);
    let count = doc.line_index().line_count();
    let last = count - 2;
    assert!(line_iter(last as i32).has_tag(&math), "the end is math now");
    assert!(h.is_current(1), "lines before the change keep their tags");
    assert!(
        !h.is_current(10) && h.is_tagged(10),
        "tagged lines after it are stale"
    );
    assert!(!h.is_tagged(200), "a line never visited stays untagged");
    assert!(top.tagged.end > 0);
    // Back at the top: the stale lines are retagged.
    adjustment.set_value(0.0);
    h.flush();
    window_matches(&ed, &h);
    // Undo takes the environment back out.
    ed.buffer().undo();
    h.flush();
    window_matches(&ed, &h);
    assert!(!line_iter(10).has_tag(&math));
    // Deleting a tagged line and joining lines leave no stray tags.
    let (a, b) = (
        doc.line_index().line_start(7),
        doc.line_index().line_start(9),
    );
    doc.apply_edits(&[TextEdit::delete(a - 1..b + 3)], Origin::User)
        .unwrap();
    h.flush();
    window_matches(&ed, &h);
    // Enter inside a tagged command: the new line takes no stale tag.
    let at = doc.line_index().line_start(0) + 4;
    type_at(&ed, at, "\n");
    h.flush();
    window_matches(&ed, &h);
}

fn random_edits() {
    let seed: u64 = std::env::var("LEMMA_TEST_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5eed_2707);
    let ops: usize = std::env::var("LEMMA_TEST_OPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    println!("    seed {seed}, {ops} operations");
    let f = fixture("random", &[("main.tex", &fixture_text("proj/main.tex"))]);
    let ed = f.open("main.tex");
    let h = hl(&ed);
    let doc = ed.document().clone();
    let buffer = ed.buffer().clone();
    let adjustment = ed.view().vadjustment().unwrap();
    let mut rng = common::Rng::new(seed);
    const PIECES: [&str; 18] = [
        "$",
        "\\[",
        "\\]",
        "{",
        "}",
        "%",
        "\\begin{align}\n",
        "\\end{align}\n",
        "\\section{x}",
        "\n",
        "\n\n",
        "word ",
        "\\cite{a,",
        "&",
        "\\verb|",
        "|",
        "\\begin{verbatim}\n",
        "\\end{verbatim}",
    ];
    for op in 0..ops {
        let len = doc.line_index().text_len();
        let pick = |rng: &mut common::Rng| {
            let text = doc.text();
            let mut at = rng.below(len as u64 + 1) as usize;
            while !text.is_char_boundary(at) {
                at -= 1;
            }
            at
        };
        match rng.below(10) {
            0..=4 => {
                let at = pick(&mut rng);
                let piece = PIECES[rng.below(PIECES.len() as u64) as usize];
                if rng.below(2) == 0 {
                    type_at(&ed, at, piece);
                } else {
                    doc.apply_edits(&[TextEdit::insert(at, piece)], Origin::Agent { call: 1 })
                        .unwrap();
                }
            }
            5 | 6 => {
                let a = pick(&mut rng);
                let text = doc.text();
                let mut b = (a + rng.below(80) as usize).min(text.len());
                while !text.is_char_boundary(b) {
                    b -= 1;
                }
                doc.apply_edits(&[TextEdit::delete(a..b)], Origin::User)
                    .unwrap();
            }
            7 => {
                if buffer.can_undo() {
                    buffer.undo();
                }
            }
            8 => {
                if buffer.can_redo() {
                    buffer.redo();
                }
            }
            _ => {
                let fraction = rng.below(100) as f64 / 100.0;
                adjustment.set_value((adjustment.upper() - adjustment.page_size()) * fraction);
            }
        }
        h.flush();
        // Lines marked current carry exactly their tokens' tags, untagged lines none.
        let spans = buffer_spans(&ed);
        let count = doc.line_index().line_count();
        let current: Vec<Range<u32>> = (0..count)
            .filter(|&l| h.is_current(l))
            .map(|l| l..l + 1)
            .collect();
        let expected = expected_spans(&doc, 0..count);
        for r in union(&current) {
            assert_eq!(
                spans_in(&spans, &r),
                spans_in(&expected, &r),
                "operation {op}: lines {r:?} (seed {seed})"
            );
        }
        for s in &spans {
            assert!(
                h.is_tagged(s.line),
                "operation {op}: tags on untagged line {}",
                s.line
            );
        }
        let window = h.window().unwrap();
        assert!(
            window.tagged.clone().all(|l| h.is_current(l)),
            "operation {op}: the window {window:?} is current"
        );
    }
}

/// GTK also breaks lines at a lone `\r` (and U+2029), `LineIndex` only at `\n`: positions are
/// then found by counting characters. Tags still land exactly, also after edits.
fn lone_carriage_returns() {
    let text = "a\rb $x$ and \\cite{k}\r\n\\section{T}\rmore $y\u{2029}z$ \\emph{e}\n% c\r$$\n";
    let f = fixture("lone-cr", &[("main.tex", text)]);
    let ed = f.open("main.tex");
    let h = hl(&ed);
    let doc = ed.document().clone();
    assert_ne!(
        ed.buffer().line_count() as u32,
        doc.line_index().line_count(),
        "GTK counts more lines"
    );
    let count = doc.line_index().line_count();
    assert!((0..count).all(|l| h.is_current(l)));
    assert_eq!(buffer_spans(&ed), expected_spans(&doc, 0..count));
    // Typing (math opened and closed) and an agent edit keep them exact.
    type_at(&ed, 2, "$");
    h.flush();
    assert_eq!(buffer_spans(&ed), expected_spans(&doc, 0..count));
    let at = doc.line_index().line_start(1);
    doc.apply_edits(
        &[TextEdit::insert(at, "\\begin{equation}\r")],
        Origin::Agent { call: 1 },
    )
    .unwrap();
    h.flush();
    let count = doc.line_index().line_count();
    assert_eq!(buffer_spans(&ed), expected_spans(&doc, 0..count));
}

fn large_document_before_states() {
    let f = fixture(
        "before-states",
        &[("large.tex", &fixture_text("large.tex"))],
    );
    let editor = block_on(f.state.open_file(&f.dir.join("large.tex"))).unwrap();
    let doc = editor.document().clone();
    let h = hl(&editor);
    // Tags lines while the jobs thread builds the states: only the first lines can be (they are
    // scanned on their own), and exactly.
    let check_top = |what: &str| {
        assert!(!doc.has_line_states(), "{what}: the states are being built");
        h.flush();
        assert!(
            h.is_current(0),
            "{what}: the top is tagged while the states are built"
        );
        let spans = buffer_spans(&editor);
        for r in h.tagged_lines() {
            for line in r.clone() {
                if h.is_current(line) {
                    assert_eq!(
                        spans_in(&spans, &(line..line + 1)),
                        expected_spans(&doc, line..line + 1),
                        "{what}: line {}",
                        line + 1
                    );
                }
            }
        }
    };
    if doc.has_line_states() {
        println!("    the scan at open finished before the first check");
    } else {
        check_top("open");
    }
    common::pump_until(TIMEOUT, || {
        doc.has_line_states() && editor.view().height() > 0
    });
    h.flush();
    window_matches(&editor, &h);
    // New scanner rules rebuild the states on the jobs thread; typing meanwhile retags the top.
    let mut rules = (*doc.scan_config()).clone();
    rules.math_envs.push("mymath".into());
    doc.set_scan_config(std::sync::Arc::new(rules));
    let at = doc.line_index().line_start(8);
    type_at(&editor, at, "$");
    check_top("rebuild");
    // A window far from the top waits for the states.
    let adjustment = editor.view().vadjustment().unwrap();
    adjustment.set_value(adjustment.upper() / 2.0);
    h.flush();
    let window = h.window().unwrap();
    if !doc.has_line_states() {
        assert!(window.visible.clone().all(|l| !h.is_current(l)));
    }
    common::pump_until(TIMEOUT, || doc.has_line_states());
    h.flush();
    window_matches(&editor, &h);
}

fn phantom_text() {
    let text = "Intro.\n\\begin{align}\n  a &= \\alpha + b \\\\\n  c &= d\n\\end{align}\n\
% note here\nEnd.\n";
    let f = fixture("phantom", &[("main.tex", text)]);
    let ed = f.open("main.tex");
    let reply = |old: &str, new: &str| {
        block_on(agent_edits::apply(
            &f.state.workspace,
            1,
            EditorRequest::Edit {
                path: "main.tex".into(),
                old_string: old.into(),
                new_string: new.into(),
                replace_all: false,
            },
        ))
    };
    assert!(!reply("  a &= \\alpha + b \\\\\n", "  a &= \\beta \\\\\n").is_error);
    assert!(!reply("% note here\n", "").is_error);
    common::pump_until(TIMEOUT, || {
        ed.view()
            .review_state()
            .is_some_and(|r| r.blocks().len() == 2)
    });
    let review = ed.view().review_state().unwrap();
    let scheme = ed.buffer().style_scheme();
    let color = |kind: TokenKind| {
        highlight::scheme_style(scheme.as_ref(), kind)
            .and_then(|s| s.foreground())
            .map(|c| {
                let c = rgba(&c);
                let ch = |v: f32| (v * 65535.0).round() as u16;
                (ch(c.red()), ch(c.green()), ch(c.blue()))
            })
            .expect("a foreground")
    };
    let foreground_at = |layout: &pango::Layout, needle: &str| {
        let text = layout.text();
        let at = text.find(needle).expect("text in the layout") as u32;
        layout
            .attributes()
            .expect("attributes")
            .attributes()
            .into_iter()
            .filter(|a| a.start_index() <= at && at < a.end_index())
            .find_map(|a| {
                a.downcast_ref::<pango::AttrColor>()
                    .filter(|c| c.type_() == pango::AttrType::Foreground)
                    .map(|c| (c.color().red(), c.color().green(), c.color().blue()))
            })
    };
    let blocks = review.blocks();
    // The deleted math line starts inside `align`: its math has math's colours.
    let math_line = review.phantom_layouts(blocks[0].id);
    assert_eq!(math_line.len(), 1);
    assert_eq!(math_line[0].text().as_str(), "  a &= \\alpha + b \\\\");
    assert_eq!(
        foreground_at(&math_line[0], "\\alpha"),
        Some(color(TokenKind::MathCommand))
    );
    assert_eq!(
        foreground_at(&math_line[0], "a &"),
        Some(color(TokenKind::Math))
    );
    // The deleted comment is coloured as a comment.
    let comment = review.phantom_layouts(blocks[1].id);
    assert_eq!(
        foreground_at(&comment[0], "note"),
        Some(color(TokenKind::Comment))
    );
    // A scheme change lays the deleted text out again in the new colours.
    let manager = sourceview5::StyleSchemeManager::default();
    let other = if scheme.as_ref().map(|s| s.id()) == Some("kate".into()) {
        "classic"
    } else {
        "kate"
    };
    ed.set_style_scheme(manager.scheme(other).as_ref());
    common::pump_until(TIMEOUT, || {
        let review = ed.view().review_state().unwrap();
        let blocks = review.blocks();
        let comment = review.phantom_layouts(blocks[1].id);
        !comment.is_empty()
            && foreground_at(&comment[0], "note")
                == highlight::scheme_style(manager.scheme(other).as_ref(), TokenKind::Comment)
                    .and_then(|s| s.foreground())
                    .map(|c| {
                        let c = rgba(&c);
                        let ch = |v: f32| (v * 65535.0).round() as u16;
                        (ch(c.red()), ch(c.green()), ch(c.blue()))
                    })
    });
}

fn attrs_for_text() {
    let manager = sourceview5::StyleSchemeManager::default();
    let scheme = manager.scheme("Adwaita").unwrap();
    let text = "x^2 + \\frac{a}{b}$ then % c\n\\textbf{t}";
    let attrs = highlight::attrs_for(
        text,
        &Context::Math {
            display: false,
            env: None,
        },
        Some(&scheme),
    );
    let fg = |at: usize| {
        attrs
            .attributes()
            .into_iter()
            .filter(|a| a.start_index() <= at as u32 && (at as u32) < a.end_index())
            .find_map(|a| {
                a.downcast_ref::<pango::AttrColor>()
                    .filter(|c| c.type_() == pango::AttrType::Foreground)
                    .map(|c| c.color().to_str().to_string())
            })
    };
    let hex = |kind: TokenKind| {
        let c = rgba(
            &highlight::scheme_style(Some(&scheme), kind)
                .unwrap()
                .foreground()
                .unwrap(),
        );
        let ch = |v: f32| (v * 65535.0).round() as u16;
        pango::Color::parse(&format!(
            "#{:04x}{:04x}{:04x}",
            ch(c.red()),
            ch(c.green()),
            ch(c.blue())
        ))
        .unwrap()
        .to_str()
        .to_string()
    };
    assert_eq!(fg(0), Some(hex(TokenKind::Math)), "starts in math");
    assert_eq!(
        fg(text.find("\\frac").unwrap()),
        Some(hex(TokenKind::MathCommand))
    );
    assert_eq!(fg(text.find('$').unwrap()), Some(hex(TokenKind::MathDelim)));
    assert_eq!(
        fg(text.find("then").unwrap()),
        None,
        "text keeps the layout's colour"
    );
    assert_eq!(fg(text.find('%').unwrap()), Some(hex(TokenKind::Comment)));
    assert_eq!(
        fg(text.find("textbf").unwrap()),
        Some(hex(TokenKind::Command))
    );
    // Bold where the scheme says so, never a background (the deleted text keeps its tint).
    assert!(
        attrs
            .attributes()
            .iter()
            .any(|a| a.type_() == pango::AttrType::Weight)
    );
    assert!(
        attrs
            .attributes()
            .iter()
            .all(|a| a.type_() != pango::AttrType::Background)
    );
}

fn detach() {
    let f = fixture("detach", &[("main.tex", SAMPLE), ("b.tex", "b $x$\n")]);
    let ed = f.open("main.tex");
    let other = f.open("b.tex");
    let weak = Rc::downgrade(&hl(&ed));
    let path = ed.document().path().to_path_buf();
    f.state.close_editor(&ed, true);
    common::pump_until(TIMEOUT, || f.state.workspace.get(&path).is_none());
    assert!(highlight::highlighter(&ed).is_none());
    drop(ed);
    common::pump_for(Duration::from_millis(50));
    assert!(
        weak.upgrade().is_none(),
        "nothing keeps the highlighter alive"
    );
    // The other editor is unaffected; reopening highlights again.
    type_at(&other, 0, "$");
    hl(&other).flush();
    window_matches(&other, &hl(&other));
    let ed = f.open("main.tex");
    window_matches(&ed, &hl(&ed));
    // Detaching twice, or an editor never attached, is harmless.
    highlight::detach(&f.state, &ed);
    highlight::detach(&f.state, &ed);
    assert!(highlight::highlighter(&ed).is_none());
    type_at(&ed, 0, "x");
    common::pump_for(Duration::from_millis(20));
}

/// One keystroke as the editor sees it with the default `[typing]` helpers: `$` and `{` insert
/// their pair, typing the closing character over it only moves the cursor (no edit), anything
/// else inserts itself. Returns the edits (offset, text) in order.
fn keystrokes(script: &str, at: usize) -> Vec<(usize, String)> {
    let mut edits = Vec::new();
    let mut at = at;
    // Pairs typed so far whose closing character is still ahead of the cursor.
    let mut pending: Vec<char> = Vec::new();
    for c in script.chars() {
        if pending.last() == Some(&c) {
            pending.pop();
            at += 1;
            continue;
        }
        match c {
            '$' => {
                edits.push((at, "$$".to_owned()));
                pending.push('$');
                at += 1;
            }
            '{' => {
                edits.push((at, "{}".to_owned()));
                pending.push('}');
                at += 1;
            }
            _ => {
                edits.push((at, c.to_string()));
                at += c.len_utf8();
            }
        }
    }
    edits
}

/// The highlighting work per keystroke before the next frame (§7: ≤ 0.5 ms p99 on `large.tex`):
/// the highlighter's change observers plus its tagging of the visible lines. The rest of the
/// window is tagged in the background (reported separately). Typing models the default typing
/// helpers (pairs for `$` and `{`; environments inserted whole, as `\end` auto-close does).
fn perf_keystroke() {
    let f = fixture("perf", &[("large.tex", &fixture_text("large.tex"))]);
    let ed = f.open("large.tex");
    let h = hl(&ed);
    let doc = ed.document().clone();
    // The middle of the document, on screen.
    let line = 30_002;
    let iter = doc.iter_at_byte(doc.line_index().line_start(line)).unwrap();
    let (y, _) = ed.view().line_yrange(&iter);
    let adjustment = ed.view().vadjustment().unwrap();
    adjustment.set_value(f64::from(y) - 100.0);
    h.flush();
    assert!(
        h.window().unwrap().visible.contains(&line),
        "{:?}",
        h.window()
    );
    let script = "We have $x_{n} \\to \\alpha$ by \\cite{key} and \\ref{eq:1}, so \\emph{every} \
                  map $f\\colon X \\to Y$ is flat.\nHence $H^{i}(X, \\mathcal{F}) = 0$ for \
                  $i > 0$, as in \\eqref{eq:2}. % checked\n";
    let mut costs = Vec::new();
    let mut background = Duration::ZERO;
    let mut totals = Vec::new();
    let buffer = ed.buffer().clone();
    let mut keystroke = |edit: &TextEdit, costs: &mut Vec<Duration>| {
        let work = h.work_time();
        let t = Instant::now();
        // As typing does: straight into the buffer.
        let mut start = doc.iter_at_byte(edit.range.start).unwrap();
        if !edit.range.is_empty() {
            let mut end = doc.iter_at_byte(edit.range.end).unwrap();
            buffer.delete(&mut start, &mut end);
        }
        if !edit.text.is_empty() {
            buffer.insert(&mut start, &edit.text);
        }
        h.flush_visible();
        totals.push(t.elapsed());
        costs.push(h.work_time() - work);
        let work = h.work_time();
        h.flush();
        background += h.work_time() - work;
    };
    let mut at = doc.line_index().line_start(line);
    for _round in 0..4 {
        for (offset, text) in keystrokes(script, at) {
            keystroke(&TextEdit::insert(offset, text.clone()), &mut costs);
            at = offset + text.len();
        }
        // Backspace over the last line typed (ASCII).
        for _ in 0..30 {
            keystroke(&TextEdit::delete(at - 1..at), &mut costs);
            at -= 1;
        }
        // An environment, inserted whole (snippet or `\end` auto-close).
        keystroke(
            &TextEdit::insert(at, "\\begin{align}\n  a &= b\n\\end{align}\n"),
            &mut costs,
        );
        at += "\\begin{align}\n  a &= b\n\\end{align}\n".len();
    }
    let p = |v: &mut Vec<Duration>, q: f64| {
        v.sort();
        v[((v.len() as f64 * q) as usize).min(v.len() - 1)]
    };
    let (p50, p99, max) = (
        p(&mut costs, 0.5),
        p(&mut costs, 0.99),
        *costs.last().unwrap(),
    );
    let (t50, t99) = (p(&mut totals, 0.5), p(&mut totals, 0.99));
    println!(
        "    highlighting per keystroke on large.tex ({} keys): p50 {p50:?}, p99 {p99:?}, max \
         {max:?}; background tagging {background:?} in all; whole keystroke (buffer, document, \
         scanner, highlighting) p50 {t50:?}, p99 {t99:?}",
        costs.len()
    );
    // For the record: a change that recolours the whole screen (an unclosed environment, which
    // the typing helpers' `\end` auto-close avoids) and a scroll by one screen.
    let work = h.work_time();
    let at = doc.line_index().line_start(line);
    doc.apply_edits(&[TextEdit::insert(at, "\\begin{equation}\n")], Origin::User)
        .unwrap();
    h.flush_visible();
    let recolour = h.work_time() - work;
    let work = h.work_time();
    h.flush();
    let recolour_rest = h.work_time() - work;
    let work = h.work_time();
    adjustment.set_value(adjustment.value() + 3.0 * adjustment.page_size());
    h.flush();
    println!(
        "    whole-screen recolour: {recolour:?} before the frame + {recolour_rest:?} in the \
         background; scrolling to an untagged screen: {:?}",
        h.work_time() - work
    );
    // Memory of the worst case: every line of large.tex visited, so tagged (printed only).
    let rss = || {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmRSS:"))
                    .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            })
            .unwrap_or(0)
    };
    let before = rss();
    let t = Instant::now();
    h.tag_all();
    println!(
        "    tagging all {} lines: {:?}, RSS +{} MB",
        doc.line_index().line_count(),
        t.elapsed(),
        rss().saturating_sub(before) / 1024
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(p99 <= Duration::from_micros(500), "p99 {p99:?} over 0.5 ms");
    }
}

/// The median and the maximum.
fn median(mut v: Vec<Duration>) -> (Duration, Duration) {
    v.sort();
    (v[v.len() / 2], *v.last().unwrap())
}

/// The highlighting before the frame after pasting 1000 lines into the middle of a 10 000-line
/// document (5 rounds, each undone): about a screen of lines, 0.75 ms (before, every pasted
/// line: 35 ms).
fn perf_paste() {
    let f = fixture("perf-paste", &[("main.tex", &large_lines(0, 10_000))]);
    let ed = f.open("main.tex");
    let h = hl(&ed);
    let buffer = ed.buffer().clone();
    let block = large_lines(30_000, 31_000);
    let (mut times, mut lines) = (Vec::new(), Vec::new());
    for _ in 0..5 {
        let at = buffer.iter_at_line(5000).unwrap();
        buffer.place_cursor(&at);
        ed.view()
            .scroll_to_iter(&mut at.clone(), 0.0, true, 0.0, 0.5);
        common::pump_for(Duration::from_millis(100));
        h.flush();
        paste(&ed, &block);
        let t = Instant::now();
        h.flush_visible();
        times.push(t.elapsed());
        lines.push((5000..6000).filter(|&l| h.is_current(l)).count());
        common::pump_for(Duration::from_millis(100));
        h.flush();
        buffer.undo();
        common::pump_for(Duration::from_millis(100));
    }
    let (time, max) = median(times);
    println!(
        "    after a 1000-line paste, before the frame: median {time:?} (max {max:?}), pasted \
         lines tagged {lines:?}"
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(time <= Duration::from_millis(5), "median {time:?}");
    }
}

/// Opening 20 LaTeX chapters of 400 lines in background tabs, as a session restore does: each
/// `open_file_in_background` (printed), and a new LaTeX buffer alone, before each, which has no
/// GtkSourceView language to load (before, every buffer parsed `latex.lang` again: 29 ms, and a
/// chapter took 44 ms to open instead of 14 ms).
fn perf_open_documents() {
    let chapters: Vec<(String, String)> = (0..20)
        .map(|i| {
            (
                format!("ch{i:02}.tex"),
                large_lines(1000 + 400 * i, 1400 + 400 * i),
            )
        })
        .collect();
    let files: Vec<(&str, &str)> = chapters
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let f = fixture_with("perf-open", &files, |c| c.spell.enabled = false);
    let mut times = Vec::new();
    let mut buffers = Vec::new();
    for (name, _) in &chapters {
        let path = f.dir.join(name);
        let t = Instant::now();
        drop(lemma_app::document::new_buffer(&path));
        buffers.push(t.elapsed());
        let t = Instant::now();
        block_on(f.state.open_file_in_background(&path)).expect("open");
        times.push(t.elapsed());
    }
    let total: Duration = times.iter().sum();
    let (time, max) = median(times);
    let (buffer, buffer_max) = median(buffers);
    println!(
        "    opening a 400-line chapter: median {time:?} (max {max:?}), 20 in {total:?}; a new \
         buffer alone: median {buffer:?} (max {buffer_max:?})"
    );
    if cfg!(debug_assertions) {
        println!("    (debug build: the budget is checked in release)");
    } else {
        assert!(buffer <= Duration::from_millis(2), "median {buffer:?}");
    }
}

mod line_states {
    //! The document's scanner states (WP2.0 item 2): `Document::line_states` stays equal to a fresh
    //! `LineStates::rebuild` of the text through typing, undo/redo and agent edits; the retag ranges
    //! cover every line whose tokens changed; large documents scan on the jobs thread; contexts
    //! follow the text.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_line_states`.
    //! `LEMMA_TEST_SEED` and `LEMMA_TEST_OPS` (default 500) change the random-operations test.

    use super::common;

    use gtk::prelude::*;
    use lemma_app::document::{self, ASYNC_SCAN_LINES, DocRef, Document};
    use lemma_app::workspace::Workspace;
    use lemma_core::{LineIndex, Origin, ProjectRoot, TextEdit};
    use lemma_syntax::{Context, LineStates, ScanConfig, StrLines, Token};
    use std::cell::{Cell, RefCell};
    use std::ops::Range;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    pub(super) const TESTS: &[common::Test] = &[
        (
            "random_edits_undos_and_agent_edits_keep_line_states_exact",
            random_operations,
        ),
        (
            "large_documents_scan_on_the_jobs_thread",
            large_document_scans_in_the_background,
        ),
        ("context_at_follows_the_text", context_at_follows_the_text),
        ("scan_config_changes_rebuild_and_retag", scan_config_changes),
        (
            "closed_documents_have_no_states_until_opened",
            closed_and_reopened,
        ),
        ("change_and_apply_observers", change_and_apply_observers),
        (
            "keystrokes_in_a_large_document_stay_incremental",
            large_document_keystrokes,
        ),
    ];

    const TIMEOUT: Duration = Duration::from_secs(20);

    fn open_doc(text: &str) -> DocRef {
        let path = PathBuf::from("/nonexistent/lemma-test/main.tex");
        let buffer = document::new_buffer(&path);
        buffer.set_text(text);
        buffer.set_modified(false);
        Document::new_open(path, buffer, sourceview5::File::new())
    }

    /// Fresh states of `text` with `cfg`.
    fn fresh(text: &str, cfg: &Arc<ScanConfig>) -> LineStates {
        let index = LineIndex::new(text);
        let mut states = LineStates::new(cfg.clone());
        states.rebuild(&StrLines {
            text,
            index: &index,
        });
        states
    }

    fn assert_exact(doc: &Document, context: &str) {
        let text = doc.text();
        let states = doc.line_states.borrow();
        let states = states
            .as_ref()
            .unwrap_or_else(|| panic!("no line states after {context}"));
        assert!(
            *states == fresh(&text, &doc.scan_config()),
            "line states differ from a fresh scan after {context}"
        );
    }

    /// Every line's text and tokens.
    type LineTokens = Vec<(String, Vec<Token>)>;

    /// Every line's text and tokens, as the document's states give them.
    fn tokens_of(doc: &Document) -> LineTokens {
        let states = doc.line_states.borrow();
        let states = states.as_ref().expect("line states");
        let lines = doc.line_index().line_count();
        (0..lines)
            .map(|i| {
                let text = doc.line_text(i).expect("a line");
                let mut tokens = Vec::new();
                states.tokens(i, &text, &mut tokens);
                (text, tokens)
            })
            .collect()
    }

    /// Insertions that change the scanner state across lines.
    const SNIPPETS: &[&str] = &[
        "x",
        "$",
        "$$",
        "\\[",
        "\\]",
        "\\(",
        "{",
        "}",
        "\n",
        "\n\n",
        "%",
        "% comment $\n",
        "\\begin{equation}\n",
        "\\end{equation}\n",
        "\\begin{align*}\n  a &= b \\\\\n",
        "\\begin{verbatim}\n",
        "\\end{verbatim}\n",
        "\\verb|$|",
        "\\text{ $y$ }",
        "\\label{eq:x}",
        "é∑",
        "\r\n",
        // GTK counts these as line breaks and `\n` lines do not.
        "\r",
        "\u{2029}",
    ];

    /// Item 2's test: 500 random typing, deletion, undo, redo and agent operations. After **every**
    /// change (each sub-edit of an undo or an agent action included) the states equal a fresh
    /// rebuild, and every line outside the reported retag range kept its text and tokens.
    fn random_operations() {
        let seed = std::env::var("LEMMA_TEST_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0x5ca9_57a7e);
        let ops = std::env::var("LEMMA_TEST_OPS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(500u64);
        println!("  seed {seed}, {ops} operations");
        let fixture = std::fs::read_to_string(common::fixtures().join("proj/main.tex"))
            .expect("read the fixture");
        let doc = open_doc(&fixture);
        let buffer = doc.buffer().expect("open");
        assert_exact(&doc, "opening");

        // Checked inside the change pipeline, after every single change.
        let retagged: Rc<RefCell<Option<Range<u32>>>> = Rc::default();
        let sink = retagged.clone();
        doc.connect_retag(move |lines| {
            let previous = sink.borrow_mut().replace(lines);
            assert!(previous.is_none(), "one retag per change");
        });
        let before: Rc<RefCell<LineTokens>> = Rc::new(RefCell::new(tokens_of(&doc)));
        let delta: Rc<Cell<Option<(u32, u32, u32)>>> = Rc::default();
        let sink = delta.clone();
        doc.connect_lines_changed(move |first, removed, added| {
            sink.set(Some((first, removed, added)))
        });
        let changes = Rc::new(Cell::new(0usize));
        let (retags, previous, count, delta_cell) = (
            retagged.clone(),
            before.clone(),
            changes.clone(),
            delta.clone(),
        );
        doc.connect_changed(move |doc, _, _| {
            count.set(count.get() + 1);
            let n = count.get();
            assert_exact(doc, &format!("change {n}"));
            let range = retags.borrow_mut().take().expect("a retag range");
            let (first, removed, added) = delta_cell.take().expect("a line change");
            let now = tokens_of(doc);
            let old = previous.replace(now.clone());
            assert!(
                range.start <= first && range.end >= first + added,
                "change {n}: retag {range:?} misses the changed lines {first}+{added}"
            );
            for (line, current) in now.iter().enumerate() {
                let line = line as u32;
                if range.contains(&line) {
                    continue;
                }
                let old_line = if line < first {
                    line
                } else {
                    line + removed - added
                };
                assert_eq!(
                    Some(current),
                    old.get(old_line as usize),
                    "change {n}: line {line} changed outside the retag range {range:?}"
                );
            }
        });

        let mut rng = common::Rng::new(seed);
        let (mut undos, mut agent) = (0, 0);
        for step in 0..ops {
            let chars = buffer.char_count();
            match rng.below(10) {
                0..=3 => {
                    let mut at = buffer.iter_at_offset(rng.below(chars as u64 + 1) as i32);
                    let text = SNIPPETS[rng.below(SNIPPETS.len() as u64) as usize];
                    buffer.begin_user_action();
                    buffer.insert(&mut at, text);
                    buffer.end_user_action();
                }
                4..=5 => {
                    let a = rng.below(chars as u64 + 1) as i32;
                    let b = (a + rng.below(60) as i32).min(chars);
                    let (mut s, mut e) = (buffer.iter_at_offset(a), buffer.iter_at_offset(b));
                    buffer.begin_user_action();
                    buffer.delete(&mut s, &mut e);
                    buffer.end_user_action();
                }
                6..=7 => {
                    undos += usize::from(buffer.can_undo());
                    buffer.undo();
                }
                8 => buffer.redo(),
                _ => {
                    let text = doc.text();
                    let mut cut = rng.below(text.len() as u64 + 1) as usize;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    let mut end = (cut + rng.below(80) as usize).min(text.len());
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    let mut edits = vec![TextEdit {
                        range: cut..end,
                        text: "\\begin{equation}\n  x = $y\n".into(),
                    }];
                    let mut early = 3.min(text.len());
                    while !text.is_char_boundary(early) {
                        early -= 1;
                    }
                    if cut > early {
                        edits.push(TextEdit::insert(early, "% agent {\n"));
                    }
                    doc.apply_edits(&edits, Origin::Agent { call: step })
                        .expect("valid edits");
                    agent += 1;
                }
            }
            assert_exact(&doc, &format!("step {step}"));
        }
        println!(
            "  {} changes checked, {undos} undos, {agent} agent edits",
            changes.get()
        );
        if ops >= 500 {
            assert!(
                undos >= 50 && agent >= 20,
                "the run exercised history and agents"
            );
        }
    }

    fn large_text(lines: u32) -> String {
        let source =
            std::fs::read_to_string(common::fixtures().join("large.tex")).expect("large.tex");
        let mut text: String = source.split_inclusive('\n').take(lines as usize).collect();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text
    }

    fn large_document_scans_in_the_background() {
        let text = large_text(ASYNC_SCAN_LINES + 2_000);
        let doc = open_doc(&text);
        let retags: Rc<RefCell<Vec<Range<u32>>>> = Rc::default();
        let sink = retags.clone();
        doc.connect_retag(move |lines| sink.borrow_mut().push(lines));
        assert!(
            !doc.has_line_states(),
            "a document of {} lines scans on the jobs thread",
            ASYNC_SCAN_LINES + 2_000
        );
        let buffer = doc.buffer().unwrap();
        assert_eq!(
            doc.context_at(&buffer.start_iter()),
            Context::Text,
            "text context while the scan runs"
        );
        // Edits while the scan runs: an unclosed display at the top, deletions further down.
        buffer.insert(&mut buffer.start_iter(), "\\[\n x \n");
        let mut at = buffer.iter_at_line(5000).unwrap();
        buffer.insert(&mut at, "\\begin{equation}\n");
        let (mut a, mut b) = (
            buffer.iter_at_line(9000).unwrap(),
            buffer.iter_at_line(9040).unwrap(),
        );
        buffer.delete(&mut a, &mut b);
        doc.apply_edits(
            &[TextEdit::insert(0, "% agent\n")],
            Origin::Agent { call: 1 },
        )
        .unwrap();
        common::pump_until(TIMEOUT, || doc.has_line_states());
        assert_exact(&doc, "the background scan and the edits made meanwhile");
        let lines = doc.line_index().line_count();
        assert_eq!(
            retags.borrow().last(),
            Some(&(0..lines)),
            "the finished scan retags every line"
        );
        // Typing afterwards is incremental again.
        retags.borrow_mut().clear();
        buffer.insert(&mut buffer.iter_at_line(100).unwrap(), "$");
        assert_exact(&doc, "typing after the scan");
        let retagged = retags.borrow();
        assert_eq!(retagged.len(), 1);
        assert!(
            retagged[0].start == 100 && retagged[0].len() < 1000,
            "{retagged:?}"
        );

        // Closing during a scan drops it; reopening scans again.
        let doc = open_doc(&text);
        assert!(!doc.has_line_states());
        doc.close_buffer();
        common::pump_for(Duration::from_millis(300));
        assert!(!doc.has_line_states(), "a closed document has no states");
        let buffer = document::new_buffer(doc.path());
        doc.open_in_buffer(&buffer);
        common::pump_until(TIMEOUT, || doc.has_line_states());
        assert_exact(&doc, "reopening a large document");
    }

    fn context_at_follows_the_text() {
        let doc = open_doc("a $x$ b\n\\begin{equation}\n  z\n\\end{equation}\n% c $\nend\n");
        let buffer = doc.buffer().unwrap();
        let at = |line: i32, col: i32| {
            let iter = buffer.iter_at_line_offset(line, col).unwrap();
            doc.context_at(&iter)
        };
        assert_eq!(at(0, 1), Context::Text);
        assert!(at(0, 3).is_math(), "inside $x$: {:?}", at(0, 3));
        assert_eq!(at(0, 6), Context::Text);
        assert!(at(2, 3).is_math(), "inside the equation: {:?}", at(2, 3));
        assert_eq!(at(4, 2), Context::Comment);
        assert_eq!(at(5, 1), Context::Text);
        // `context_at_byte` agrees with the iter version.
        let iter = buffer.iter_at_line_offset(2, 3).unwrap();
        assert_eq!(doc.context_at_byte(doc.byte_offset(&iter)), at(2, 3));

        // Opening a display at the top makes the following text math (until the blank line rule).
        buffer.insert(&mut buffer.start_iter(), "\\[\n");
        assert!(at(1, 1).is_math(), "after \\[: {:?}", at(1, 1));
        assert_exact(&doc, "the display");
        assert_eq!(doc.line_text(0).as_deref(), Some("\\["));
        assert_eq!(doc.line_text(1).as_deref(), Some("a $x$ b"));
        assert_eq!(doc.line_text(99), None);

        // CRLF lines keep their `\r` in the scanner's line text, as in `StrLines`.
        let doc = open_doc("x\r\n$y$\r\n");
        assert_eq!(doc.line_text(0).as_deref(), Some("x\r"));
        assert_exact(&doc, "CRLF text");
        let buffer = doc.buffer().unwrap();
        let iter = buffer.iter_at_line_offset(1, 1).unwrap();
        assert!(doc.context_at(&iter).is_math());
    }

    fn scan_config_changes() {
        let doc = open_doc("\\begin{mathpar}\n  x\n\\end{mathpar}\n");
        let buffer = doc.buffer().unwrap();
        let inside = || doc.context_at(&buffer.iter_at_line_offset(1, 2).unwrap());
        assert_eq!(inside(), Context::Text, "mathpar is not math by default");
        let retags: Rc<RefCell<Vec<Range<u32>>>> = Rc::default();
        let sink = retags.clone();
        doc.connect_retag(move |lines| sink.borrow_mut().push(lines));
        let mut cfg = ScanConfig::default();
        cfg.math_envs.push("mathpar".into());
        doc.set_scan_config(Arc::new(cfg.clone()));
        assert!(inside().is_math(), "{:?}", inside());
        assert_exact(&doc, "the new rules");
        assert_eq!(retags.borrow().len(), 1);
        assert_eq!(retags.borrow()[0], 0..4);
        // The same rules again change nothing.
        doc.set_scan_config(Arc::new(cfg));
        assert_eq!(retags.borrow().len(), 1);
    }

    fn closed_and_reopened() {
        let dir = common::temp_dir("line-states-closed");
        std::fs::write(dir.join("ch.tex"), "$x\ny$\n").unwrap();
        let ws = Workspace::new(ProjectRoot::new(&dir).unwrap());
        let mut cfg = ScanConfig::default();
        cfg.math_envs.push("mathpar".into());
        ws.set_scan_config(Arc::new(cfg));
        let doc = glib::MainContext::default()
            .block_on(ws.get_or_load(&dir.join("ch.tex")))
            .unwrap();
        assert!(!doc.is_open() && !doc.has_line_states());
        assert_eq!(doc.context_at_byte(1), Context::Text, "no states: text");
        assert_eq!(doc.line_text(1).as_deref(), Some("y$"));
        let opened = glib::MainContext::default()
            .block_on(ws.open(&dir.join("ch.tex")))
            .unwrap();
        assert!(Rc::ptr_eq(&doc, &opened));
        assert!(doc.has_line_states());
        assert!(
            doc.scan_config().math_envs.iter().any(|e| e == "mathpar"),
            "documents get the workspace's rules"
        );
        assert_exact(&doc, "opening a closed document");
        assert!(doc.context_at_byte(1).is_math());
        doc.close_buffer();
        assert!(!doc.has_line_states());

        // A document opened from disk gets the workspace's rules too.
        std::fs::write(dir.join("other.tex"), "x\n").unwrap();
        let other = glib::MainContext::default()
            .block_on(ws.open(&dir.join("other.tex")))
            .unwrap();
        assert!(other.scan_config().math_envs.iter().any(|e| e == "mathpar"));
        assert_exact(&other, "a document opened from disk");
    }

    fn change_and_apply_observers() {
        let doc = open_doc("alpha\nbeta\n");
        let buffer = doc.buffer().unwrap();
        let changed: Rc<RefCell<Vec<(TextEdit, Origin, String)>>> = Rc::default();
        let sink = changed.clone();
        doc.connect_changed(move |doc, edit, origin| {
            sink.borrow_mut().push((edit.clone(), origin, doc.text()));
        });
        let applied: Rc<RefCell<Vec<(usize, Origin, String)>>> = Rc::default();
        let sink = applied.clone();
        let id = doc.connect_before_apply(move |doc, edits, origin| {
            sink.borrow_mut().push((edits.len(), origin, doc.text()));
        });

        buffer.insert(&mut buffer.end_iter(), "g");
        assert_eq!(
            changed.borrow().last().cloned(),
            Some((
                TextEdit::insert(11, "g"),
                Origin::User,
                "alpha\nbeta\ng".to_owned()
            )),
            "after the change, with pre-edit offsets"
        );
        assert!(applied.borrow().is_empty(), "typing is not an apply_edits");

        doc.apply_edits(
            &[TextEdit::insert(6, "B"), TextEdit::delete(0..1)],
            Origin::Review,
        )
        .unwrap();
        assert_eq!(
            *applied.borrow(),
            [(2, Origin::Review, "alpha\nbeta\ng".to_owned())],
            "before anything is applied"
        );
        let seen = changed.borrow();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[1].1, Origin::Review);
        assert_eq!(seen[2].2, "lpha\nBbeta\ng");
        drop(seen);

        // Refused edits and empty lists are not announced.
        assert!(
            doc.apply_edits(&[TextEdit::delete(0..99)], Origin::Review)
                .is_err()
        );
        doc.apply_edits(&[], Origin::Review).unwrap();
        assert_eq!(applied.borrow().len(), 1);
        doc.disconnect(id);
        doc.apply_edits(&[TextEdit::insert(0, "x")], Origin::Agent { call: 2 })
            .unwrap();
        assert_eq!(applied.borrow().len(), 1, "disconnected");
    }

    /// Typing in the 60k-line fixture rescans a few lines per keystroke, never the document: the
    /// p99 time of a keystroke (the whole change pipeline) stays far below a full scan's.
    fn large_document_keystrokes() {
        let text =
            std::fs::read_to_string(common::fixtures().join("large.tex")).expect("large.tex");
        let doc = open_doc(&text);
        common::pump_until(TIMEOUT, || doc.has_line_states());
        let buffer = doc.buffer().unwrap();
        let full = {
            let started = std::time::Instant::now();
            let _ = fresh(&doc.text(), &doc.scan_config());
            started.elapsed()
        };
        let mut times = Vec::new();
        let mut line = 30_000;
        for (i, c) in "word $x^2$ {a} \\[ y \\] % c\n"
            .chars()
            .cycle()
            .take(300)
            .enumerate()
        {
            if i % 60 == 0 {
                line += 7;
            }
            let mut at = buffer.iter_at_line(line).unwrap();
            let started = std::time::Instant::now();
            buffer.insert(&mut at, &c.to_string());
            times.push(started.elapsed());
        }
        assert_exact(&doc, "typing in large.tex");
        times.sort();
        let p50 = times[times.len() / 2];
        let p99 = times[times.len() * 99 / 100];
        println!("  keystroke p50 {p50:?}, p99 {p99:?}; a full scan takes {full:?}");
        assert!(
            p99 * 4 < full,
            "a keystroke ({p99:?} p99) costs about as much as a full scan ({full:?})"
        );
    }
}

mod document_tests {
    //! Document, workspace and saver tests on real GtkSourceView buffers (WP0.2 acceptance 2 and 3).
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_document`.
    //! `LEMMA_TEST_SEED` and `LEMMA_TEST_OPS` (default 500) change the seed and length of the
    //! random-operations test.

    use super::common;

    use gtk::prelude::*;
    use lemma_app::document::{self, DocRef, Document, EditError};
    use lemma_app::saver::SaveError;
    use lemma_app::workspace::Workspace;
    use lemma_core::{LineIndex, Origin, ProjectRoot, TextEdit, fnv1a64};
    use std::cell::{Cell, RefCell};
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::Duration;

    pub(super) fn append_tests(tests: &mut Vec<common::Test>, ignored: bool) {
        tests.extend_from_slice(&[
            (
                "random_operations_keep_line_index_and_origins",
                random_operations,
            ),
            ("apply_edits_is_one_undo_step", apply_edits_is_one_undo_step),
            (
                "apply_edits_rejects_bad_edits",
                apply_edits_rejects_bad_edits,
            ),
            ("byte_offsets_and_iters_round_trip", byte_offsets_round_trip),
            ("closed_documents", closed_documents),
            (
                "replace_all_under_review_reports_every_change",
                replace_all_under_review,
            ),
            (
                "nested_apply_edits_reach_the_review_with_their_origin",
                nested_apply_edits_keep_their_origin,
            ),
            (
                "edits_move_past_what_closing_the_user_action_changed",
                edits_move_past_closing_changes,
            ),
            ("observers_and_disconnect", observers_and_disconnect),
            ("save_round_trip_is_byte_identical", save_round_trip),
            ("saves_are_coalesced", saves_are_coalesced),
            (
                "external_modification_is_refused",
                external_modification_is_refused,
            ),
            (
                "closed_document_save_and_reopen",
                closed_document_save_and_reopen,
            ),
            (
                "workspace_open_missing_file_and_dedup",
                workspace_open_missing_and_dedup,
            ),
        ]);
        #[cfg(unix)]
        tests.push((
            "saves_keep_links_and_permissions",
            saves_keep_links_and_permissions,
        ));
        #[cfg(unix)]
        tests.push((
            "closed_documents_are_never_read_from_a_pipe",
            closed_documents_never_read_a_pipe,
        ));
        #[cfg(unix)]
        tests.push((
            "a_save_never_reads_a_pipe_its_file_became",
            saves_never_read_a_pipe,
        ));
        #[cfg(windows)]
        tests.push((
            "a_save_that_cannot_replace_the_file_says_so_or_waits",
            saves_of_a_file_held_open,
        ));
        if ignored {
            tests.push(("perf_apply_edits_replace_all", perf_replace_all));
        }
    }

    fn open_doc(text: &str) -> DocRef {
        let path = PathBuf::from("/nonexistent/lemma-test/main.tex");
        let buffer = document::new_buffer(&path);
        buffer.set_text(text);
        buffer.set_modified(false);
        Document::new_open(path, buffer, sourceview5::File::new())
    }

    fn buffer_of(doc: &DocRef) -> sourceview5::Buffer {
        doc.buffer().expect("an open document")
    }

    fn assert_index_exact(doc: &DocRef, context: &str) {
        let text = doc.text();
        assert_eq!(
            *doc.line_index(),
            LineIndex::new(&text),
            "line index out of sync after {context}"
        );
    }

    /// Records the origin of every change the document reports.
    fn record_origins(doc: &DocRef) -> Rc<RefCell<Vec<Origin>>> {
        let log = Rc::new(RefCell::new(Vec::new()));
        let sink = log.clone();
        doc.connect_edit(move |_, _, origin| sink.borrow_mut().push(origin));
        log
    }

    const SNIPPETS: &[&str] = &[
        "x",
        "\n",
        "\n\n",
        "é",
        "∑_{i}",
        "𝔸",
        "\\begin{theorem}\n  $x$\n\\end{theorem}\n",
        "word ",
        "% comment\n",
        // CRLF, and with random deletes lone CRs, which GTK counts as line breaks but `\n` lines
        // do not.
        "\r\n",
        "\r",
        "\u{2029}",
    ];

    /// Acceptance 2: 500 random inserts, deletes, undos, redos and agent edits keep
    /// `LineIndex == LineIndex::new(buffer text)`; undo/redo sub-edits carry `History`, typing
    /// `User`, and `apply_edits` its own origin.
    fn random_operations() {
        let seed = std::env::var("LEMMA_TEST_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0x5eed_1e44a);
        let ops = std::env::var("LEMMA_TEST_OPS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(500u64);
        println!("  seed {seed}, {ops} operations");
        let fixture = std::fs::read_to_string(common::fixtures().join("proj/main.tex"))
            .expect("read the fixture");
        let doc = open_doc(&fixture);
        let buffer = buffer_of(&doc);
        let origins = record_origins(&doc);
        let line_count = Rc::new(Cell::new(doc.line_index().line_count()));
        let count = line_count.clone();
        doc.connect_lines_changed(move |_, removed, added| {
            count.set(count.get() - removed + added);
        });
        let mut rng = common::Rng::new(seed);
        let (mut undos, mut redos, mut history_edits) = (0, 0, 0);

        for step in 0..ops {
            origins.borrow_mut().clear();
            let chars = buffer.char_count();
            let expected = match rng.below(10) {
                0..=3 => {
                    let mut at = buffer.iter_at_offset(rng.below(chars as u64 + 1) as i32);
                    let text = SNIPPETS[rng.below(SNIPPETS.len() as u64) as usize];
                    buffer.begin_user_action();
                    buffer.insert(&mut at, text);
                    buffer.end_user_action();
                    Some(Origin::User)
                }
                4..=5 => {
                    let a = rng.below(chars as u64 + 1) as i32;
                    let b = (a + rng.below(40) as i32).min(chars);
                    let (mut s, mut e) = (buffer.iter_at_offset(a), buffer.iter_at_offset(b));
                    buffer.begin_user_action();
                    buffer.delete(&mut s, &mut e);
                    buffer.end_user_action();
                    Some(Origin::User)
                }
                6..=7 => {
                    let can = buffer.can_undo();
                    buffer.undo();
                    undos += usize::from(can);
                    Some(Origin::History)
                }
                8 => {
                    let can = buffer.can_redo();
                    buffer.redo();
                    redos += usize::from(can);
                    Some(Origin::History)
                }
                _ => {
                    let text = doc.text();
                    let len = text.len();
                    let mut cut = rng.below(len as u64 + 1) as usize;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    let edits = [
                        TextEdit::insert(len, "% agent\n"),
                        TextEdit {
                            range: cut..cut,
                            text: "∂".into(),
                        },
                    ];
                    let call = step;
                    doc.apply_edits(&edits, Origin::Agent { call })
                        .expect("valid edits");
                    Some(Origin::Agent { call })
                }
            };
            assert_index_exact(&doc, &format!("step {step}"));
            assert_eq!(
                line_count.get(),
                doc.line_index().line_count(),
                "lines_changed, step {step}"
            );
            if let Some(expected) = expected {
                let seen = origins.borrow();
                assert!(
                    seen.iter().all(|o| *o == expected),
                    "step {step}: expected only {expected:?}, saw {seen:?}"
                );
                if expected == Origin::History {
                    history_edits += seen.len();
                }
            }
            assert_eq!(
                doc.origin(),
                Origin::User,
                "origin restored after step {step}"
            );
        }
        println!("  {undos} undos, {redos} redos, {history_edits} history sub-edits");
        if ops >= 500 {
            assert!(
                undos >= 20 && redos >= 1 && history_edits >= 20,
                "the run exercised history"
            );
        }
    }

    fn apply_edits_is_one_undo_step() {
        let doc = open_doc("alpha\nbeta\ngamma\n");
        let buffer = buffer_of(&doc);
        let origins = record_origins(&doc);
        // Cursor at the start of "gamma" (byte 11).
        buffer.place_cursor(&buffer.iter_at_offset(11));
        let version = doc.version();
        doc.apply_edits(
            &[
                TextEdit::insert(17, "delta\n"),
                TextEdit {
                    range: 6..10,
                    text: "BETA".into(),
                },
                TextEdit::delete(0..1),
            ],
            Origin::Agent { call: 7 },
        )
        .unwrap();
        assert_eq!(doc.text(), "lpha\nBETA\ngamma\ndelta\n");
        assert!(doc.version() > version);
        assert!(
            origins
                .borrow()
                .iter()
                .all(|o| *o == Origin::Agent { call: 7 })
        );
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        assert_eq!(doc.byte_offset(&cursor), 10, "the cursor kept its place");
        assert_index_exact(&doc, "agent edits");

        origins.borrow_mut().clear();
        buffer.undo();
        assert_eq!(
            doc.text(),
            "alpha\nbeta\ngamma\n",
            "one undo reverts all edits"
        );
        assert!(!origins.borrow().is_empty());
        assert!(origins.borrow().iter().all(|o| *o == Origin::History));
        assert_index_exact(&doc, "undo");
        buffer.redo();
        assert_eq!(doc.text(), "lpha\nBETA\ngamma\ndelta\n");
        assert_index_exact(&doc, "redo");
        assert_eq!(doc.origin(), Origin::User);

        // with_origin restores the previous origin, also when nested.
        doc.with_origin(Origin::Review, || {
            assert_eq!(doc.origin(), Origin::Review);
            doc.with_origin(Origin::Reload, || assert_eq!(doc.origin(), Origin::Reload));
            assert_eq!(doc.origin(), Origin::Review);
        });
        assert_eq!(doc.origin(), Origin::User);
    }

    fn apply_edits_rejects_bad_edits() {
        let doc = open_doc("aé\nb");
        let len = doc.text().len();
        let bad = [
            TextEdit::insert(len + 1, "x"),
            TextEdit::delete(2..3), // inside 'é'
            // An inverted range (built at run time; a literal one is a lint error).
            TextEdit {
                range: std::ops::Range { start: 3, end: 1 },
                text: String::new(),
            },
        ];
        for edit in bad {
            assert_eq!(
                doc.apply_edits(std::slice::from_ref(&edit), Origin::User),
                Err(EditError::InvalidRange(edit.clone()))
            );
        }
        assert_eq!(
            doc.apply_edits(
                &[TextEdit::insert(0, "x"), TextEdit::insert(1, "y")],
                Origin::User
            ),
            Err(EditError::NotDescending)
        );
        assert_eq!(doc.text(), "aé\nb", "nothing was applied");
        assert_eq!(doc.apply_edits(&[], Origin::User), Ok(()));
    }

    fn byte_offsets_round_trip() {
        // With and without line breaks that only GTK counts (lone CR, U+2029).
        for text in ["a∑b\n\n𝔸x\r\nlast", "a∑b\rc\u{2029}d\n𝔸\r\nend"] {
            let doc = open_doc(text);
            for (offset, _) in text.char_indices().chain([(text.len(), ' ')]) {
                let iter = doc
                    .iter_at_byte(offset)
                    .unwrap_or_else(|| panic!("{text:?}: no iter at char boundary {offset}"));
                assert_eq!(doc.byte_offset(&iter), offset, "{text:?} at {offset}");
            }
            assert!(doc.iter_at_byte(2).is_none(), "inside '∑'");
            assert!(doc.iter_at_byte(text.len() + 1).is_none());
            doc.apply_edits(
                &[TextEdit::insert(text.len(), "\n∂"), TextEdit::delete(1..4)],
                Origin::User,
            )
            .unwrap();
            assert_index_exact(&doc, text);
        }
    }

    fn closed_documents() {
        let doc = Document::new_closed(PathBuf::from("/tmp/x/closed.tex"), "one\ntwo\n".into());
        assert!(!doc.is_open());
        assert!(!doc.is_dirty());
        assert!(doc.iter_at_byte(0).is_none());
        let origins = record_origins(&doc);
        doc.apply_edits(
            &[
                TextEdit::insert(8, "three\n"),
                TextEdit {
                    range: 0..3,
                    text: "ONE".into(),
                },
            ],
            Origin::Agent { call: 1 },
        )
        .unwrap();
        assert_eq!(doc.text(), "ONE\ntwo\nthree\n");
        assert_eq!(origins.borrow().len(), 2);
        assert!(doc.is_dirty());
        assert_index_exact(&doc, "closed edits");
        doc.with_text(|t| assert!(t.ends_with("three\n")));

        // Opening it in a buffer keeps the text and the dirty state, and is not undoable.
        let buffer = document::new_buffer(doc.path());
        doc.open_in_buffer(&buffer);
        assert!(doc.is_open());
        assert_eq!(doc.text(), "ONE\ntwo\nthree\n");
        assert!(doc.is_dirty());
        assert!(!buffer.can_undo());
        buffer.insert_at_cursor("% ");
        assert_index_exact(&doc, "typing after open_in_buffer");

        // Closing the buffer keeps the text as the shadow.
        doc.close_buffer();
        assert!(!doc.is_open());
        assert_eq!(doc.text(), "% ONE\ntwo\nthree\n");
        assert!(doc.is_dirty());
        buffer.insert_at_cursor("ignored");
        assert_eq!(
            doc.text(),
            "% ONE\ntwo\nthree\n",
            "the old buffer is disconnected"
        );
    }

    /// What a document reported while it changed: the edits (pre-edit offsets) and line deltas.
    type Reported = Rc<RefCell<(Vec<TextEdit>, Vec<(u32, u32, u32)>)>>;

    fn record_changes(doc: &DocRef) -> Reported {
        let log: Reported = Rc::default();
        let sink = log.clone();
        doc.connect_edit(move |_, edit, _| sink.borrow_mut().0.push(edit.clone()));
        let sink = log.clone();
        doc.connect_lines_changed(move |first, removed, added| {
            sink.borrow_mut().1.push((first, removed, added));
        });
        log
    }

    /// A replace_all with hundreds of matches in a file under review (agent edits, as the `edit`
    /// tool and Replace in Project apply them): the review gets the changes the document reports
    /// all at once (`FileReview::on_edits`) and ends as it would change by change; a closed document
    /// rebuilds its text and line index once and still reports every change (observers, line
    /// deltas, version) as it would one by one; an open one reports a delete and an insert per edit.
    fn replace_all_under_review() {
        let text: String = (0..200)
            .map(|i| format!("Line {i}: let $x_{i}$ and $é$ be given.\nPlain {i}.\n"))
            .collect();
        let agent = Origin::Agent { call: 1 };
        for open in [false, true] {
            let doc = if open {
                open_doc(&text)
            } else {
                Document::new_closed(PathBuf::from("/tmp/x/closed.tex"), text.clone())
            };
            // An earlier agent change, already a hunk.
            let mut review = lemma_review::FileReview::new(text.clone());
            review.set_turn(1);
            doc.review.replace(Some(review));
            let at = text.find("Plain 100.").unwrap();
            doc.apply_edits(&[TextEdit::delete(at..at + 6)], agent)
                .unwrap();
            doc.with_text(|t| doc.review.borrow_mut().as_mut().unwrap().recompute(t));
            let before = doc.review.borrow().clone().unwrap();
            let start = doc.text();
            let edits = lemma_review::str_replace(&start, "$", "\\(", true).unwrap();
            assert_eq!(edits.len(), 800);
            let reported = record_changes(&doc);
            let version = doc.version();
            doc.apply_edits(&edits, agent).unwrap();

            let mut want = start.clone();
            lemma_core::apply_all(&mut want, &edits);
            assert_eq!(doc.text(), want);
            assert_index_exact(&doc, "a replace_all");
            let (changes, lines) = reported.borrow().clone();
            let expected: Vec<TextEdit> = if open {
                edits
                    .iter()
                    .flat_map(|e| {
                        [
                            TextEdit::delete(e.range.clone()),
                            TextEdit::insert(e.range.start, e.text.clone()),
                        ]
                    })
                    .collect()
            } else {
                edits.clone()
            };
            assert_eq!(changes, expected, "open: {open}");
            assert_eq!(doc.version(), version + changes.len() as u64);
            let mut index = LineIndex::new(&start);
            let deltas: Vec<(u32, u32, u32)> = changes
                .iter()
                .map(|e| {
                    let delta = index.line_delta(e);
                    index.apply(e);
                    delta
                })
                .collect();
            assert_eq!(lines, deltas, "open: {open}");
            // The review: as fed change by change.
            let mut one_by_one = before;
            for e in &changes {
                one_by_one.on_edit(e, agent);
            }
            let mut review = doc.review.borrow_mut();
            let review = review.as_mut().unwrap();
            assert_eq!(review.hunks(), one_by_one.hunks());
            assert_eq!(
                review.to_persisted("x.tex".into(), &want),
                one_by_one.to_persisted("x.tex".into(), &want)
            );
            // Word spans get a time budget (they may differ under load); the rest is exact.
            let key = |r: &lemma_review::FileReview| -> Vec<_> {
                r.hunks()
                    .iter()
                    .map(|h| {
                        (
                            h.id,
                            h.cur_bytes.clone(),
                            h.base_bytes.clone(),
                            h.turns.clone(),
                        )
                    })
                    .collect()
            };
            review.recompute(&want);
            one_by_one.recompute(&want);
            assert_eq!(key(review), key(&one_by_one));
            // A hunk per changed line; the earlier change joins the lines around it into one.
            assert_eq!(review.hunks().len(), 199, "open: {open}");
        }
    }

    /// An `apply_edits` made while another one runs (an `end-user-action` handler's, as the
    /// environment rename's when an agent edit closes the user action Vim's insert mode keeps open)
    /// reaches the review with its own origin, in order: the user's change goes into the baseline,
    /// the agent's becomes a hunk.
    fn nested_apply_edits_keep_their_origin() {
        let text = "alpha\nbeta\ngamma\n";
        let doc = open_doc(text);
        doc.review
            .replace(Some(lemma_review::FileReview::new(text.to_owned())));
        let buffer = buffer_of(&doc);
        buffer.begin_user_action();
        let weak = Rc::downgrade(&doc);
        let once = Cell::new(true);
        let handler = buffer.connect_end_user_action(move |_| {
            if let Some(doc) = weak.upgrade()
                && once.replace(false)
            {
                let end = doc.text().len();
                doc.apply_edits(&[TextEdit::insert(end, "user\n")], Origin::User)
                    .unwrap();
            }
        });
        doc.apply_edits(
            &[TextEdit {
                range: 0..5,
                text: "ALPHA".into(),
            }],
            Origin::Agent { call: 1 },
        )
        .unwrap();
        buffer.disconnect(handler);
        buffer.end_user_action();
        let current = doc.text();
        assert_eq!(current, "ALPHA\nbeta\ngamma\nuser\n");
        let mut review = doc.review.borrow_mut();
        let review = review.as_mut().unwrap();
        review.recompute(&current);
        assert_eq!(review.baseline(), "alpha\nbeta\ngamma\nuser\n");
        let hunks: Vec<(usize, usize)> = review
            .hunks()
            .iter()
            .map(|h| (h.cur_bytes.start, h.cur_bytes.end))
            .collect();
        assert_eq!(hunks, [(0, 6)]);
    }

    /// Agent edits that close the user action left open (Vim's insert mode) after an
    /// `end-user-action` handler changed the text before them, as the environment rename does:
    /// they move past that change, so they still replace the text they were computed for, and the
    /// apply observers see them so; the review takes the user's change into the baseline and the
    /// agent's as hunks. An edit whose text the handler changed is refused with nothing of it
    /// applied, and the user action is open again either way.
    fn edits_move_past_closing_changes() {
        let text = "alpha\nbeta\ngamma\n";
        let doc = open_doc(text);
        doc.review
            .replace(Some(lemma_review::FileReview::new(text.to_owned())));
        let buffer = buffer_of(&doc);
        // The handler's next change, made once when the user action closes.
        let pending = Rc::new(RefCell::new(Some(TextEdit {
            range: 0..5,
            text: "ALPHA!".into(),
        })));
        let weak = Rc::downgrade(&doc);
        let next = pending.clone();
        let handler = buffer.connect_end_user_action(move |_| {
            let edit = next.borrow_mut().take();
            if let (Some(doc), Some(edit)) = (weak.upgrade(), edit) {
                doc.apply_edits(&[edit], Origin::User).unwrap();
            }
        });
        let applied = Rc::new(RefCell::new(Vec::new()));
        let sink = applied.clone();
        doc.connect_before_apply(move |_, edits, origin| {
            sink.borrow_mut().push((edits.to_vec(), origin));
        });
        let agent = Origin::Agent { call: 1 };
        buffer.begin_user_action();
        doc.apply_edits(
            &[
                TextEdit::insert(17, "delta\n"),
                TextEdit {
                    range: 6..10,
                    text: "BETA".into(),
                },
            ],
            agent,
        )
        .unwrap();
        let current = doc.text();
        assert_eq!(current, "ALPHA!\nBETA\ngamma\ndelta\n");
        assert_index_exact(&doc, "edits moved past a change");
        assert_eq!(
            applied.borrow().last(),
            Some(&(
                vec![
                    TextEdit::insert(18, "delta\n"),
                    TextEdit {
                        range: 7..11,
                        text: "BETA".into(),
                    },
                ],
                agent
            ))
        );
        {
            let mut review = doc.review.borrow_mut();
            let review = review.as_mut().unwrap();
            review.recompute(&current);
            assert_eq!(review.baseline(), "ALPHA!\nbeta\ngamma\n");
            let hunks: Vec<(usize, usize)> = review
                .hunks()
                .iter()
                .map(|h| (h.cur_bytes.start, h.cur_bytes.end))
                .collect();
            assert_eq!(hunks, [(7, 12), (18, 24)]);
        }
        // The handler changes "gamma" while an agent edit of it waits: refused.
        let at = current.find("gamma").unwrap();
        pending.replace(Some(TextEdit {
            range: at + 1..at + 4,
            text: "AMM".into(),
        }));
        let edit = TextEdit {
            range: at..at + 5,
            text: "Gamma".into(),
        };
        let refused = doc.apply_edits(std::slice::from_ref(&edit), agent);
        assert_eq!(refused, Err(EditError::Conflict(edit)));
        assert_eq!(doc.text(), current.replace("gamma", "gAMMa"));
        assert_eq!(
            applied.borrow().last().map(|(_, origin)| *origin),
            Some(Origin::User),
            "only the handler's edit was applied"
        );
        buffer.disconnect(handler);
        // Balanced: the user action is open again (GTK would log a critical otherwise).
        buffer.end_user_action();
        assert_eq!(doc.text(), current.replace("gamma", "gAMMa"));
    }

    /// `apply_edits` of a replace_all of `$` with 20 000 matches (5000 lines) in a file under
    /// review, closed and open (release builds; run with `cargo test --release -p lemma-app --test
    /// gtk_document -- --ignored perf`).
    fn perf_replace_all() {
        let text: String = (0..5000)
            .map(|i| format!("Line {i}: let $x_{i}$ and $y$ be given.\nPlain {i}.\n"))
            .collect();
        let edits = lemma_review::str_replace(&text, "$", "\\(", true).unwrap();
        for open in [false, true] {
            let doc = if open {
                open_doc(&text)
            } else {
                Document::new_closed(PathBuf::from("/tmp/x/closed.tex"), text.clone())
            };
            let mut review = lemma_review::FileReview::new(text.clone());
            review.set_turn(1);
            doc.review.replace(Some(review));
            let started = std::time::Instant::now();
            doc.apply_edits(&edits, Origin::Agent { call: 1 }).unwrap();
            let took = started.elapsed();
            eprintln!(
                "    apply_edits of {} matches under review, {}: {took:?}",
                edits.len(),
                if open { "open" } else { "closed" }
            );
            if cfg!(debug_assertions) {
                eprintln!("    debug build: the budget is checked in release builds only");
            } else {
                let budget = Duration::from_millis(if open { 1500 } else { 500 });
                assert!(took < budget, "{took:?}");
            }
        }
    }

    fn observers_and_disconnect() {
        let doc = open_doc("x\n");
        let calls = Rc::new(Cell::new(0));
        let c = calls.clone();
        let id = doc.connect_hunks_changed(move || c.set(c.get() + 1));
        doc.notify_hunks_changed();
        doc.notify_hunks_changed();
        assert_eq!(calls.get(), 2);
        doc.disconnect(id);
        doc.notify_hunks_changed();
        assert_eq!(calls.get(), 2);

        let lines = Rc::new(RefCell::new(Vec::new()));
        let l = lines.clone();
        doc.connect_lines_changed(move |first, removed, added| {
            l.borrow_mut().push((first, removed, added))
        });
        buffer_of(&doc).insert(&mut buffer_of(&doc).end_iter(), "a\nb\n");
        assert_eq!(*lines.borrow(), [(1, 1, 3)]);
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        glib::MainContext::default().block_on(future)
    }

    fn workspace(dir: &Path) -> Rc<Workspace> {
        Workspace::new(ProjectRoot::new(dir).expect("project root"))
    }

    /// Acceptance 3: loading with FileLoader and saving with FileSaver writes the file back byte for
    /// byte, including a file without a final newline, CRLF line ends and Latin-1.
    fn save_round_trip() {
        let dir = common::temp_dir("roundtrip");
        let fixture = std::fs::read(common::fixtures().join("proj/main.tex")).expect("fixture");
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("main.tex", fixture),
            ("no-final-newline.tex", "x = ∑_{i} a_i\nlast line".into()),
            ("crlf.tex", b"\\section{A}\r\nline\r\n".to_vec()),
            ("latin1.tex", b"caf\xe9 au lait\n".to_vec()),
            ("empty.tex", Vec::new()),
            ("bom.tex", b"\xef\xbb\xbf\\section{A}\nx\n".to_vec()),
        ];
        let ws = workspace(&dir);
        for (name, bytes) in cases {
            let path = dir.join(name);
            std::fs::write(&path, &bytes).unwrap();
            let doc = block_on(ws.open(&path)).expect("open");
            assert!(!doc.is_dirty(), "{name}: clean after loading");
            if std::str::from_utf8(&bytes).is_ok_and(|s| !s.contains('\r')) {
                assert_eq!(
                    doc.text().as_bytes(),
                    bytes,
                    "{name}: the buffer holds the file"
                );
            }
            block_on(doc.save()).expect("save");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                bytes,
                "{name}: unchanged round trip"
            );

            // An edit is written exactly, and the write is recognised as our own.
            doc.apply_edits(&[TextEdit::insert(0, "% edited\n")], Origin::User)
                .unwrap();
            assert!(doc.is_dirty());
            block_on(doc.save()).expect("save after edit");
            assert!(!doc.is_dirty(), "{name}: clean after saving");
            let disk = std::fs::read(&path).unwrap();
            if name != "crlf.tex" && name != "latin1.tex" {
                assert_eq!(
                    disk,
                    doc.text().as_bytes(),
                    "{name}: disk equals the buffer"
                );
                assert!(doc.is_own_write(fnv1a64(&[&disk])), "{name}: own write");
            } else {
                assert!(disk.starts_with(b"% edited"), "{name}");
                assert!(
                    disk.ends_with(&bytes),
                    "{name}: original encoding and line ends kept"
                );
            }
            assert!(!doc.is_own_write(fnv1a64(&[b"something else"])));
        }
    }

    fn saves_are_coalesced() {
        let dir = common::temp_dir("coalesce");
        let path = dir.join("doc.tex");
        std::fs::write(&path, "start\n").unwrap();
        let ws = workspace(&dir);
        let doc = block_on(ws.open(&path)).unwrap();
        let mut saves = Vec::new();
        for i in 0..5 {
            let end = doc.text().len();
            doc.apply_edits(
                &[TextEdit::insert(end, format!("line {i}\n"))],
                Origin::User,
            )
            .unwrap();
            saves.push(doc.save());
        }
        let results = block_on(async {
            let mut results = Vec::new();
            for save in saves {
                results.push(save.await);
            }
            results
        });
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), doc.text());
        assert!(!doc.is_dirty());
    }

    fn external_modification_is_refused() {
        let dir = common::temp_dir("external");
        let path = dir.join("doc.tex");
        std::fs::write(&path, "mine\n").unwrap();
        let ws = workspace(&dir);
        let doc = block_on(ws.open(&path)).unwrap();
        // Another program writes the file later.
        std::fs::write(&path, "theirs\n").unwrap();
        let later = std::time::SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_modified(later))
            .unwrap();
        doc.apply_edits(&[TextEdit::insert(0, "% ")], Origin::User)
            .unwrap();
        assert_eq!(block_on(doc.save()), Err(SaveError::ExternallyModified));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "theirs\n",
            "nothing written"
        );
        assert!(doc.is_dirty());
        block_on(doc.save_overwriting()).expect("overwrite");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "% mine\n");
        // Later saves work normally again.
        doc.apply_edits(&[TextEdit::insert(0, "%")], Origin::User)
            .unwrap();
        block_on(doc.save()).expect("save after overwrite");
    }

    /// Windows does not let a file be replaced while a program holds it open without sharing
    /// deletes, as the C library's `open` does (a viewer, a virus scanner, TeX reading the file, or
    /// Lemma's own file monitor reading it after the last save). A save during a short hold waits
    /// for it and writes the file; a save during a long one fails, says so, writes nothing, leaves no
    /// temporary file and keeps the document modified. (GIO's asynchronous replace reported such a
    /// save as written: the document was marked saved while the file held the old text.)
    #[cfg(windows)]
    fn saves_of_a_file_held_open() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;
        let dir = common::temp_dir("held-open");
        let path = dir.join("doc.tex");
        std::fs::write(&path, "old\n").unwrap();
        let ws = workspace(&dir);
        let doc = block_on(ws.open(&path)).unwrap();
        let hold = || {
            std::fs::File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&path)
                .expect("open the file as another program would")
        };
        let disk = || std::fs::read_to_string(&path).unwrap();
        let listing = || {
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        // Held for as long as the save tries.
        let held = hold();
        doc.apply_edits(&[TextEdit::insert(0, "new ")], Origin::User)
            .unwrap();
        let result = block_on(doc.save());
        assert!(matches!(result, Err(SaveError::Io(_))), "{result:?}");
        println!("  the save of a file held open: {result:?}");
        assert_eq!(disk(), "old\n", "nothing written");
        assert!(doc.is_dirty(), "the document stays modified");
        assert_eq!(listing(), ["doc.tex"], "no temporary file is left");
        drop(held);
        block_on(doc.save()).expect("save once the file is free");
        assert_eq!(disk(), "new old\n");
        assert!(!doc.is_dirty());

        // Held for a moment, as another program's read of the file takes.
        let held = hold();
        doc.apply_edits(&[TextEdit::insert(0, "newer ")], Origin::User)
            .unwrap();
        let save = doc.save();
        glib::timeout_add_local_once(Duration::from_millis(200), move || drop(held));
        block_on(save).expect("the save waits for the file");
        assert_eq!(disk(), "newer new old\n");
        assert!(!doc.is_dirty());
        assert_eq!(listing(), ["doc.tex"]);
    }

    fn closed_document_save_and_reopen() {
        let dir = common::temp_dir("closed");
        let path = dir.join("chapter.tex");
        std::fs::write(&path, "\\section{One}\n").unwrap();
        let ws = workspace(&dir);
        let doc = block_on(ws.get_or_load(&path)).expect("load closed");
        assert!(!doc.is_open());
        assert!(Rc::ptr_eq(&doc, &block_on(ws.get_or_load(&path)).unwrap()));
        doc.apply_edits(
            &[TextEdit::insert(14, "Text.\n")],
            Origin::Agent { call: 3 },
        )
        .unwrap();
        assert_eq!(ws.dirty_documents().len(), 1);
        block_on(ws.save_all_dirty()).expect("save all");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\\section{One}\nText.\n"
        );
        assert!(doc.is_own_write(fnv1a64(&[b"\\section{One}\nText.\n"])));
        assert!(!doc.is_dirty());

        // Opening it in an editor reuses the document.
        let opened = block_on(ws.open(&path)).unwrap();
        assert!(Rc::ptr_eq(&doc, &opened));
        assert!(opened.is_open());
        assert_eq!(opened.text(), "\\section{One}\nText.\n");
        // Without a review, releasing the editor drops the document.
        ws.release(&opened);
        assert!(ws.get(&path).is_none());
    }

    fn workspace_open_missing_and_dedup() {
        let dir = common::temp_dir("missing");
        let ws = workspace(&dir);
        let path = dir.join("new.tex");
        let doc = block_on(ws.open(&path)).expect("a missing file opens empty");
        assert_eq!(doc.text(), "");
        buffer_of(&doc).insert_at_cursor("\\documentclass{article}\n");
        block_on(doc.save()).expect("the first save creates the file");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\\documentclass{article}\n"
        );

        let again = block_on(ws.open(&dir.join("./new.tex"))).unwrap();
        assert!(Rc::ptr_eq(&doc, &again), "paths are normalized");
        assert_eq!(ws.documents().len(), 1);
        let err = block_on(ws.open(&dir)).expect_err("a directory is not a document");
        assert!(err.contains("cannot open"), "{err}");
        let err = block_on(ws.get_or_load(&dir.join("absent.tex"))).expect_err("missing");
        assert!(err.contains("cannot read"), "{err}");
    }

    /// A named pipe is not read as a closed document (`Workspace::get_or_load`, which an agent's
    /// tool calls on a project file go through): opening it would wait for a writer forever, and the
    /// tool call would never be answered. It is refused at once, as a tab refuses it.
    #[cfg(unix)]
    fn closed_documents_never_read_a_pipe() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let dir = common::temp_dir("pipe");
        let fifo = dir.join("pipe.tex");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a plain system call on a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let ws = workspace(&dir);
        let read = block_on(glib::future_with_timeout(
            Duration::from_secs(3),
            ws.get_or_load(&fifo),
        ));
        // A reader blocked in open() goes on (and reads nothing) once a writer opens the pipe.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo);
        let read = read.expect("answered at once, without waiting for a writer");
        let err = read.expect_err("a pipe is no document");
        assert!(err.contains("not a regular file"), "{err}");
        assert!(ws.get(&fifo).is_none());
    }

    /// A save checks that the file still holds what the document read, and reads it when its time
    /// or size changed. A file that another program replaced by a named pipe meanwhile is not read
    /// (that would wait for a writer forever, and the save with it): the save fails with a message
    /// and the document keeps its changes.
    #[cfg(unix)]
    fn saves_never_read_a_pipe() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let dir = common::temp_dir("save-pipe");
        let path = dir.join("a.tex");
        std::fs::write(&path, "one\n").unwrap();
        let ws = workspace(&dir);
        let doc = block_on(ws.get_or_load(&path)).expect("load");
        doc.apply_edits(&[TextEdit::insert(0, "x")], Origin::User)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a plain system call on a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let saved = block_on(glib::future_with_timeout(
            Duration::from_secs(3),
            doc.save(),
        ));
        // A reader blocked in open() goes on (and reads nothing) once a writer opens the pipe.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);
        let saved = saved.expect("answered at once, without waiting for a writer");
        let error = saved.expect_err("a pipe is not written over").to_string();
        assert!(error.contains("not a regular file"), "{error}");
        assert!(doc.is_dirty());
        assert_eq!(doc.text(), "xone\n");
    }

    /// What a save keeps of the file it writes (Unix): its permissions, and a hard link to it; a file
    /// in a directory where the user may not create files is written in place. A read-only file is
    /// refused, and the document keeps its changes.
    #[cfg(unix)]
    fn saves_keep_links_and_permissions() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = common::temp_dir("links-and-modes");
        let ws = workspace(&dir);
        let edit = |doc: &DocRef| {
            doc.apply_edits(&[TextEdit::insert(0, "% edited\n")], Origin::User)
                .unwrap();
        };
        // Permissions, the execute bit among them.
        let mode = dir.join("mode.tex");
        std::fs::write(&mode, "x\n").unwrap();
        std::fs::set_permissions(&mode, std::fs::Permissions::from_mode(0o750)).unwrap();
        let doc = block_on(ws.open(&mode)).unwrap();
        edit(&doc);
        block_on(doc.save()).expect("save");
        let meta = std::fs::metadata(&mode).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o750);
        // A hard link sees the new text.
        let (a, b) = (dir.join("a.tex"), dir.join("b.tex"));
        std::fs::write(&a, "x\n").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let doc = block_on(ws.open(&a)).unwrap();
        edit(&doc);
        block_on(doc.save()).expect("save");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "% edited\nx\n");
        assert_eq!(std::fs::metadata(&b).unwrap().nlink(), 2);
        // A directory without write permission: written in place.
        let locked = dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let inside = locked.join("c.tex");
        std::fs::write(&inside, "x\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let doc = block_on(ws.open(&inside)).unwrap();
        edit(&doc);
        let saved = block_on(doc.save());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        saved.expect("save in a read-only directory");
        assert_eq!(std::fs::read_to_string(&inside).unwrap(), "% edited\nx\n");
        // A read-only file: refused, the changes stay.
        let readonly = dir.join("ro.tex");
        std::fs::write(&readonly, "x\n").unwrap();
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o444)).unwrap();
        let doc = block_on(ws.open(&readonly)).unwrap();
        edit(&doc);
        let saved = block_on(doc.save());
        assert!(matches!(saved, Err(SaveError::Io(_))), "{saved:?}");
        assert_eq!(std::fs::read_to_string(&readonly).unwrap(), "x\n");
        assert!(doc.is_dirty());
    }
}

mod git_gutter_tests {
    //! WP3.8: the git gutter (`git_gutter.rs`) on throwaway repositories: lines added, changed and
    //! deleted relative to `HEAD`, a file git does not track, a file added to the index, a file
    //! outside any repository, edits and commits, no git per keystroke, the renderer's place, the
    //! `[git] gutter` switch and closing tabs.
    //!
    //! Every repository is created in this test's temporary directory with `GIT_CONFIG_GLOBAL=/dev/null`
    //! and `GIT_CONFIG_NOSYSTEM=1`; `GIT_CEILING_DIRECTORIES` keeps git from looking above it (so
    //! "outside any repository" is true, and the project's own repository is never read).
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_git_gutter`; the perf
    //! test: `… --release … -- --ignored perf`. `LEMMA_TEST_SNAPSHOTS=dir` saves
    //! `p-git-gutter-test.png` there.

    use super::common;

    use common::Canonical as _;

    use adw::prelude::*;
    use lemma_app::editor::Editor;
    use lemma_app::editor::review_gutter::ReviewGutter;
    use lemma_app::git_gutter::{self, GitGutterRenderer, MarkKind, Marks, Status};
    use lemma_app::testmode;
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::Config;
    use lemma_core::ProjectRoot;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    pub(super) fn configure_env() {
        let tmp = common::target_tmpdir();
        std::fs::create_dir_all(&tmp).expect("create the temporary directory");
        // SAFETY: no other thread exists yet.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("GIT_CEILING_DIRECTORIES", &tmp);
            std::env::set_var("GIT_AUTHOR_NAME", "Lemma Test");
            std::env::set_var("GIT_AUTHOR_EMAIL", "test@example.invalid");
            std::env::set_var("GIT_COMMITTER_NAME", "Lemma Test");
            std::env::set_var("GIT_COMMITTER_EMAIL", "test@example.invalid");
            std::env::remove_var("GIT_DIR");
            std::env::remove_var("GIT_WORK_TREE");
        }
    }

    pub(super) fn append_tests(tests: &mut Vec<common::Test>, ignored: bool) {
        // Every test makes a repository with git.
        if Command::new("git").arg("--version").output().is_err() {
            println!("SKIP: git is not installed");
            return;
        }
        tests.extend_from_slice(&[
            ("marks_follow_edits_against_head", edits),
            ("untracked_staged_and_committed_files", index_and_commits),
            ("outside_any_repository", outside),
            ("marks_clear_after_a_commit", commit_clears),
            ("no_git_per_keystroke", no_git_per_keystroke),
            ("marks_equal_a_full_diff_after_random_edits", random_edits),
            ("head_text_is_read_once_per_commit", head_cached),
            ("line_ends_and_subdirectories", crlf_and_subdirectories),
            ("renderer_sits_left_of_the_review_gutter", renderer_place),
            ("config_switch_and_closing_tabs", config_and_close),
            ("a_repository_cannot_make_git_run_a_command", no_lazy_fetch),
            (
                "new_files_without_a_final_newline_and_odd_folder_names",
                added_files_and_folder_names,
            ),
            #[cfg(unix)]
            ("a_git_that_hangs_is_stopped", hung_git),
        ]);
        if ignored {
            tests.push(("perf_git_gutter_keystrokes_large_tex", perf_large));
        }
    }

    const TIMEOUT: Duration = Duration::from_secs(20);

    const TEXT: &str = "\\documentclass{article}\n\
    \\begin{document}\n\
    one\n\
    two\n\
    three\n\
    four\n\
    five\n\
    six\n\
    \\end{document}\n";

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    /// Runs git in `dir`; panics when it fails.
    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repository in a fresh directory with `files` committed.
    fn repository(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = common::temp_dir(name);
        write(&dir, files);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "first"]);
        dir.canonical().unwrap()
    }

    fn write(dir: &Path, files: &[(&str, &str)]) {
        for (file, text) in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    struct Fixture {
        state: Rc<WindowState>,
        dir: PathBuf,
    }

    fn fixture(dir: &Path) -> Fixture {
        fixture_with(dir, |_| {})
    }

    fn fixture_with(dir: &Path, configure: impl FnOnce(&mut Config)) -> Fixture {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_cursor_blink(false);
            settings.set_gtk_enable_animations(false);
        }
        let mut config = Config::default();
        config.build.on_save = false;
        config.editor.vim = false;
        config.spell.enabled = false;
        config.history.enabled = false;
        configure(&mut config);
        let ws = Workspace::new(ProjectRoot::new(dir).unwrap());
        let state = WindowState::new(&common::application(), Rc::new(config), None, ws, true);
        state.window.set_default_size(1000, 700);
        state.pdf_pane.set_visible(false);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        Fixture {
            state,
            dir: dir.to_path_buf(),
        }
    }

    impl Fixture {
        fn open(&self, file: &str) -> Rc<Editor> {
            let editor = block_on(self.state.open_file(&self.dir.join(file))).expect("open");
            let view = editor.view().clone();
            common::pump_until(TIMEOUT, || view.is_mapped() && view.height() > 0);
            assert!(block_on(testmode::wait_for_frames(&self.state.window, 1)));
            self.settle();
            editor
        }

        /// Waits until the gutter has nothing to do.
        fn settle(&self) {
            common::pump_until(TIMEOUT, || git_gutter::is_idle(&self.state));
        }

        /// Waits until `editor`'s marks satisfy `done`.
        fn wait_marks(&self, editor: &Editor, what: &str, done: impl Fn(&Marks) -> bool) -> Marks {
            let deadline = Instant::now() + TIMEOUT;
            loop {
                let marks = git_gutter::marks(editor).expect("the gutter follows the editor");
                if done(&marks) && git_gutter::is_idle(&self.state) {
                    return marks;
                }
                assert!(Instant::now() < deadline, "{what}: marks are {marks:?}");
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        fn wait_status(&self, editor: &Editor, status: Status) {
            let deadline = Instant::now() + TIMEOUT;
            while git_gutter::status(editor) != Some(status.clone())
                || !git_gutter::is_idle(&self.state)
            {
                assert!(
                    Instant::now() < deadline,
                    "status {:?}, wanted {status:?}",
                    git_gutter::status(editor)
                );
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.state.window.destroy();
            common::pump_for(Duration::from_millis(20));
        }
    }

    /// The marks as one character per line: `.` same, `A` added, `C` changed, preceded by `^` when
    /// lines were deleted just before it (the last entry is the line after the last).
    fn picture(marks: &Marks, lines: u32) -> String {
        (0..=lines)
            .map(|l| {
                let mut s = String::new();
                if marks.deleted_before(l) {
                    s.push('^');
                }
                s.push(match marks.kind_of(l) {
                    Some(MarkKind::Added) => 'A',
                    Some(MarkKind::Changed) => 'C',
                    None => '.',
                });
                s
            })
            .collect()
    }

    fn set_text(editor: &Editor, text: &str) {
        editor.buffer().set_text(text);
    }

    fn line_count(editor: &Editor) -> u32 {
        editor.document().line_index().line_count()
    }

    // ----- the tests -----

    fn edits() {
        let dir = repository("edits", &[("main.tex", TEXT)]);
        let f = fixture(&dir);
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::Tracked { in_head: true });
        assert!(git_gutter::marks(&editor).unwrap().is_empty(), "clean");
        assert!(git_gutter::has_renderer(&editor));

        // Change "two", add two lines after "four", delete "six".
        let edited = TEXT
            .replace("two\n", "TWO\n")
            .replace("four\n", "four\nnew 1\nnew 2\n")
            .replace("six\n", "");
        set_text(&editor, &edited);
        let marks = f.wait_marks(&editor, "after the edits", |m| !m.is_empty());
        assert_eq!(
            picture(&marks, line_count(&editor)),
            "...C..AA.^...",
            "{marks:?}"
        );
        // The edit back to HEAD clears everything.
        set_text(&editor, TEXT);
        f.wait_marks(&editor, "back to HEAD", Marks::is_empty);
        // Everything deleted: one wedge, at the top.
        set_text(&editor, "");
        let marks = f.wait_marks(&editor, "emptied", |m| !m.is_empty());
        assert!(marks.deleted_before(0), "{marks:?}");
        assert!(marks.lines.is_empty() || marks.kind_of(0) == Some(MarkKind::Changed));
    }

    /// A project that comes with a `.git` of its own (an archive, a download) is not trusted: git
    /// reads the repository's configuration, and a "partial clone" whose `HEAD` text is missing makes
    /// git fetch it from the remote that configuration names, which may be a command (`ext::`).
    /// Reading `HEAD` must never fetch.
    fn no_lazy_fetch() {
        let dir = repository("lazy-fetch", &[("main.tex", TEXT)]);
        let marker = dir.with_extension("fetched");
        let _ = std::fs::remove_file(&marker);
        let blob = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["rev-parse", "HEAD:main.tex"])
            .output()
            .expect("run git");
        let blob = String::from_utf8(blob.stdout).unwrap().trim().to_owned();
        let url = format!("ext::sh -c touch% {}", marker.display());
        for (key, value) in [
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.url", url.as_str()),
            ("remote.origin.promisor", "true"),
            ("protocol.ext.allow", "always"),
        ] {
            git(&dir, &["config", key, value]);
        }
        std::fs::remove_file(dir.join(".git/objects").join(&blob[..2]).join(&blob[2..]))
            .expect("the HEAD text is a loose object");
        let f = fixture(&dir);
        let editor = f.open("main.tex");
        f.settle();
        common::pump_for(Duration::from_millis(300));
        f.settle();
        assert!(git_gutter::status(&editor).is_some());
        assert!(
            !marker.exists(),
            "git ran the command the repository's configuration names"
        );
        // The same for the text the watcher of the agent's writes reads from `HEAD`.
        assert_eq!(git_gutter::head_bytes(&dir, "main.tex"), None);
        assert!(
            !marker.exists(),
            "reading a file of HEAD ran the command the repository's configuration names"
        );
        let intact = repository("head-bytes", &[("ch/a b.tex", "x\n")]);
        assert_eq!(
            git_gutter::head_bytes(&intact, "ch/a b.tex").as_deref(),
            Some(&b"x\n"[..])
        );
        assert_eq!(git_gutter::head_bytes(&intact, "missing.tex"), None);
    }

    /// Every line of a file that is not in `HEAD` is added, also when the file does not end with a
    /// line break (its first line is not "changed" against nothing). A repository whose folder name
    /// ends in a space is a repository like any other.
    fn added_files_and_folder_names() {
        let dir = repository("added-no-newline", &[("main.tex", TEXT)]);
        write(&dir, &[("new.tex", "a\nb"), ("one.tex", "x")]);
        git(&dir, &["add", "new.tex", "one.tex"]);
        let f = fixture(&dir);
        let editor = f.open("new.tex");
        f.wait_status(&editor, Status::Tracked { in_head: false });
        let marks = f.wait_marks(&editor, "staged", |m| !m.is_empty());
        assert_eq!(picture(&marks, line_count(&editor)), "AA.", "{marks:?}");
        let one = f.open("one.tex");
        let marks = f.wait_marks(&one, "staged", |m| !m.is_empty());
        assert_eq!(picture(&marks, line_count(&one)), "A.", "{marks:?}");
        drop(f);

        let base = common::temp_dir("folder-names");
        let dir = base.join("thesis ");
        write(&dir, &[("main.tex", TEXT)]);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "first"]);
        let dir = dir.canonical().unwrap();
        let f = fixture(&dir);
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::Tracked { in_head: true });
    }

    fn index_and_commits() {
        let dir = repository("index", &[("main.tex", TEXT)]);
        write(&dir, &[("new.tex", "a\nb\nc\n")]);
        let f = fixture(&dir);
        let editor = f.open("new.tex");
        f.wait_status(&editor, Status::Untracked);
        assert!(git_gutter::marks(&editor).unwrap().is_empty(), "untracked");
        assert!(
            !git_gutter::has_renderer(&editor),
            "no strip: the gutter keeps its width"
        );
        // Added to the index: the file monitor notices; every line is new relative to HEAD.
        git(&dir, &["add", "new.tex"]);
        f.wait_status(&editor, Status::Tracked { in_head: false });
        assert!(git_gutter::has_renderer(&editor));
        let marks = f.wait_marks(&editor, "staged", |m| !m.is_empty());
        assert_eq!(picture(&marks, line_count(&editor)), "AAA..");
        // Committed: HEAD moved; nothing differs any more.
        git(&dir, &["commit", "-q", "-m", "add new"]);
        f.wait_status(&editor, Status::Tracked { in_head: true });
        f.wait_marks(&editor, "committed", Marks::is_empty);
        // Removed from the index again (still in HEAD): still compared with HEAD.
        git(&dir, &["rm", "-q", "--cached", "new.tex"]);
        git_gutter::refresh(&f.state);
        f.settle();
        assert_eq!(
            git_gutter::status(&editor),
            Some(Status::Tracked { in_head: true })
        );

        // A repository without commits: tracked files are all added, untracked ones unmarked.
        let empty = common::temp_dir("index-unborn");
        write(&empty, &[("a.tex", "x\ny\n"), ("b.tex", "z\n")]);
        git(&empty, &["init", "-q"]);
        git(&empty, &["add", "a.tex"]);
        let g = fixture(&empty.canonical().unwrap());
        let a = g.open("a.tex");
        let b = g.open("b.tex");
        g.wait_status(&a, Status::Tracked { in_head: false });
        g.wait_status(&b, Status::Untracked);
        assert_eq!(
            picture(&g.wait_marks(&a, "unborn", |m| !m.is_empty()), 3),
            "AA.."
        );
        // The first commit.
        git(&empty, &["commit", "-q", "-m", "first"]);
        g.wait_status(&a, Status::Tracked { in_head: true });
        g.wait_marks(&a, "first commit", Marks::is_empty);
    }

    /// A git that hangs (here on a named pipe in the repository that nobody writes, as on a network
    /// file system that does not answer) is stopped after the timeout, with no git information for
    /// what it was asked, and the gutter goes on for the other repositories. The same for the text
    /// the watcher of the agent's writes reads from `HEAD`.
    #[cfg(unix)]
    fn hung_git() {
        use std::os::unix::ffi::OsStrExt as _;
        let fifo = |path: &Path| {
            std::fs::remove_file(path).unwrap();
            let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        };
        // Looking for the repository hangs: its `HEAD` is a pipe.
        let discovery = repository("hung-discovery", &[("main.tex", TEXT)]);
        fifo(&discovery.join(".git/HEAD"));
        // Resolving `HEAD` hangs: the branch it names is a pipe.
        let head = repository("hung-head", &[("main.tex", TEXT)]);
        fifo(&head.join(".git/refs/heads/main"));
        let healthy = repository("not-hung", &[("main.tex", TEXT)]);
        git_gutter::set_timeout(Some(Duration::from_millis(500)));
        let started = Instant::now();
        let f = fixture(&discovery);
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::OutsideRepository);
        let open = |path: &Path| {
            let editor = block_on(f.state.open_file(path)).expect("open");
            f.settle();
            editor
        };
        let unknown = open(&head.join("main.tex"));
        f.wait_status(&unknown, Status::Untracked);
        assert!(git_gutter::marks(&unknown).unwrap().is_empty());
        assert!(!git_gutter::has_renderer(&unknown));
        // The gutter is still on.
        let tracked = open(&healthy.join("main.tex"));
        f.wait_status(&tracked, Status::Tracked { in_head: true });
        assert_eq!(git_gutter::head_bytes(&discovery, "main.tex"), None);
        assert_eq!(git_gutter::head_bytes(&head, "main.tex"), None);
        assert_eq!(
            git_gutter::head_bytes(&healthy, "main.tex").as_deref(),
            Some(TEXT.as_bytes())
        );
        assert!(started.elapsed() < TIMEOUT, "{:?}", started.elapsed());
        // No git is left waiting on the pipes.
        #[cfg(target_os = "linux")]
        {
            let waiting = |dir: &Path| {
                std::fs::read_dir("/proc")
                    .unwrap()
                    .flatten()
                    .filter_map(|e| std::fs::read(e.path().join("cmdline")).ok())
                    .filter(|cmdline| {
                        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
                        args.iter().any(|a| a.ends_with(b"git"))
                            && args.contains(&dir.as_os_str().as_bytes())
                    })
                    .count()
            };
            assert_eq!((waiting(&discovery), waiting(&head)), (0, 0));
        }
        git_gutter::set_timeout(None);
    }

    fn outside() {
        let dir = common::temp_dir("outside");
        write(&dir, &[("main.tex", TEXT)]);
        let runs = git_gutter::git_runs();
        let f = fixture(&dir.canonical().unwrap());
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::OutsideRepository);
        assert!(!git_gutter::has_renderer(&editor));
        set_text(&editor, "changed\n");
        common::pump_for(git_gutter::DIFF_DELAY * 3);
        f.settle();
        assert!(git_gutter::marks(&editor).unwrap().is_empty());
        // One look for the repository; another tab in the same directory asks nothing more.
        assert_eq!(git_gutter::git_runs() - runs, 1, "one discovery");
        write(&dir, &[("other.tex", "x\n")]);
        let other = f.open("other.tex");
        f.wait_status(&other, Status::OutsideRepository);
        git_gutter::refresh(&f.state);
        f.settle();
        assert_eq!(git_gutter::git_runs() - runs, 1, "cached per directory");
    }

    fn commit_clears() {
        let dir = repository("commit", &[("main.tex", TEXT)]);
        let f = fixture(&dir);
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::Tracked { in_head: true });
        let edited = TEXT.replace("three\n", "three\nmore\n");
        set_text(&editor, &edited);
        assert_eq!(block_on(editor.document().save()), Ok(()));
        let marks = f.wait_marks(&editor, "edited", |m| !m.is_empty());
        assert_eq!(marks.kind_of(5), Some(MarkKind::Added));
        // Committed from a terminal: the monitor sees HEAD move, the marks go.
        git(&dir, &["commit", "-q", "-am", "more"]);
        f.wait_marks(&editor, "after the commit", Marks::is_empty);
        // New edits are compared with the new HEAD.
        set_text(&editor, &edited.replace("more\n", "MORE\n"));
        let marks = f.wait_marks(&editor, "edited again", |m| !m.is_empty());
        assert_eq!(picture(&marks, line_count(&editor)), ".....C......");
        // `git reset --soft HEAD~1` from a terminal: HEAD moves back (the buffer keeps its text).
        git(&dir, &["reset", "-q", "--soft", "HEAD~1"]);
        let marks = f.wait_marks(&editor, "after a reset", |m| {
            m.kind_of(5) == Some(MarkKind::Added)
        });
        assert_eq!(marks.kind_of(5), Some(MarkKind::Added));
        // The same on a branch in a folder of `refs/heads` (`feature/x`), whose file the monitors
        // do not see change: the reset leaves the index alone, but HEAD's log changes.
        git(&dir, &["checkout", "-q", "-b", "feature/x"]);
        git(&dir, &["commit", "-q", "-m", "more again"]);
        f.wait_marks(&editor, "committed on feature/x", |m| {
            m.kind_of(5) == Some(MarkKind::Changed)
        });
        git(&dir, &["reset", "-q", "--soft", "HEAD~1"]);
        f.wait_marks(&editor, "after a reset on feature/x", |m| {
            m.kind_of(5) == Some(MarkKind::Added)
        });
    }

    fn no_git_per_keystroke() {
        let dir = repository("keys", &[("main.tex", TEXT)]);
        let f = fixture(&dir);
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::Tracked { in_head: true });
        let runs = git_gutter::git_runs();
        let buffer = editor.buffer();
        buffer.place_cursor(&buffer.iter_at_line(4).unwrap());
        for c in "typed on the line ".chars().cycle().take(120) {
            buffer.insert_at_cursor(&c.to_string());
            common::pump_for(Duration::from_millis(3));
        }
        let marks = f.wait_marks(&editor, "typed", |m| !m.is_empty());
        assert_eq!(marks.kind_of(4), Some(MarkKind::Changed), "{marks:?}");
        // A line break typed at the end of it: a new line after it.
        let mut end = buffer.iter_at_line(4).unwrap();
        end.forward_to_line_end();
        buffer.place_cursor(&end);
        buffer.insert_at_cursor("\n");
        let marks = f.wait_marks(&editor, "a line break", |m| m.kind_of(5).is_some());
        assert_eq!(picture(&marks, 5), "....CA", "{marks:?}");
        assert_eq!(git_gutter::git_runs(), runs, "typing never runs git");
        // Marks move with inserted lines before the next diff.
        let line_before = marks.lines[0].0.start;
        buffer.insert(&mut buffer.start_iter(), "x\ny\n");
        let moved = git_gutter::marks(&editor).unwrap();
        assert_eq!(moved.lines[0].0.start, line_before + 2, "{moved:?}");
        f.wait_marks(&editor, "rediffed", |m| {
            m.kind_of(0) == Some(MarkKind::Added)
        });
        assert_eq!(git_gutter::git_runs(), runs);
    }

    /// The line hashes the gutter keeps up to date edit by edit give the marks a diff of the whole
    /// texts gives, through random inserts, deletions, line joins and splits, undo and redo.
    fn random_edits() {
        let dir = repository("random", &[("main.tex", TEXT)]);
        let f = fixture(&dir);
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::Tracked { in_head: true });
        let buffer = editor.buffer();
        let mut rng = common::Rng::new(0x38);
        for round in 0..12 {
            for _ in 0..25 {
                let len = buffer.char_count();
                let at = rng.below(len as u64 + 1) as i32;
                match rng.below(5) {
                    0 | 1 => {
                        let piece = ["x", "\n", "ab\ncd", "\\[\n", "é\n\n"][rng.below(5) as usize];
                        buffer.insert(&mut buffer.iter_at_offset(at), piece);
                    }
                    2 | 3 if len > 0 => {
                        let end = (at + 1 + rng.below(12) as i32).min(len);
                        let (mut a, mut b) =
                            (buffer.iter_at_offset(at), buffer.iter_at_offset(end));
                        buffer.delete(&mut a, &mut b);
                    }
                    _ => {
                        if buffer.can_undo() && rng.below(2) == 0 {
                            buffer.undo();
                        } else if buffer.can_redo() {
                            buffer.redo();
                        }
                    }
                }
            }
            let expected = git_gutter::compute_marks(TEXT, &editor.document().text());
            let marks = f.wait_marks(&editor, &format!("round {round}"), |m| *m == expected);
            assert_eq!(marks, expected, "round {round}");
        }
    }

    fn head_cached() {
        let dir = repository("cached", &[("main.tex", TEXT), ("b.tex", "b\n")]);
        let f = fixture(&dir);
        let main = f.open("main.tex");
        // The directory is known to be in a work tree: the strip is there before git answers, so
        // the text does not move.
        let b = block_on(f.state.open_file(&dir.join("b.tex"))).unwrap();
        assert!(git_gutter::has_renderer(&b));
        assert_eq!(git_gutter::status(&b), Some(Status::Pending));
        f.wait_status(&main, Status::Tracked { in_head: true });
        f.wait_status(&b, Status::Tracked { in_head: true });
        // A refresh (focus, a save, the index) resolves HEAD once; the texts stay cached.
        let runs = git_gutter::git_runs();
        git_gutter::refresh(&f.state);
        f.settle();
        assert_eq!(git_gutter::git_runs() - runs, 1, "one rev-parse");
        // A save refreshes too (debounced).
        assert_eq!(block_on(main.document().save()), Ok(()));
        common::pump_for(git_gutter::REFRESH_DELAY * 2);
        f.settle();
        assert_eq!(git_gutter::git_runs() - runs, 2);
        // A new commit reads both texts again.
        write(&dir, &[("c.tex", "c\n")]);
        git(&dir, &["add", "c.tex"]);
        git(&dir, &["commit", "-q", "-m", "c"]);
        common::pump_for(git_gutter::REFRESH_DELAY * 2);
        f.settle();
        let after = git_gutter::git_runs() - runs;
        assert!((5..=8).contains(&after), "rev-parse and two reads: {after}");
    }

    fn crlf_and_subdirectories() {
        let crlf = TEXT.replace('\n', "\r\n");
        let dir = repository("crlf", &[("main.tex", &crlf), ("ch/one.tex", "a\nb\n")]);
        let f = fixture(&dir);
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::Tracked { in_head: true });
        assert!(git_gutter::marks(&editor).unwrap().is_empty());
        // The same text with LF ends: no line changed.
        set_text(&editor, TEXT);
        common::pump_for(git_gutter::DIFF_DELAY * 3);
        f.settle();
        assert!(git_gutter::marks(&editor).unwrap().is_empty());
        let sub = f.open("ch/one.tex");
        f.wait_status(&sub, Status::Tracked { in_head: true });
        set_text(&sub, "a\nB\n");
        let marks = f.wait_marks(&sub, "subdirectory", |m| !m.is_empty());
        assert_eq!(picture(&marks, line_count(&sub)), ".C..");
    }

    fn renderer_place() {
        let dir = repository("place", &[("main.tex", TEXT)]);
        let f = fixture(&dir);
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::Tracked { in_head: true });
        let view = editor.view();
        let gutter = sourceview5::prelude::ViewExt::gutter(
            view.upcast_ref::<sourceview5::View>(),
            gtk::TextWindowType::Left,
        );
        let mut ours = None;
        let mut review = None;
        let mut child = gutter.first_child();
        while let Some(widget) = child {
            if widget.is::<GitGutterRenderer>() {
                ours = widget.compute_bounds(&gutter).map(|b| (b.x(), b.width()));
            }
            if widget.is::<ReviewGutter>() {
                review = widget.compute_bounds(&gutter).map(|b| b.x());
            }
            child = widget.next_sibling();
        }
        let (x, width) = ours.expect("the git renderer is in the gutter");
        let review = review.expect("the review gutter is there");
        println!("  git renderer at x={x} ({width} px), review gutter at x={review}");
        assert!(x + width <= review, "left of the line numbers");
        assert!(width <= 8.0, "a thin bar");
        // Something to draw: the frame draws the bar without warnings.
        set_text(&editor, &TEXT.replace("one", "ONE"));
        f.wait_marks(&editor, "edited", |m| !m.is_empty());
        assert!(block_on(testmode::wait_for_frames(&f.state.window, 1)));
        if let Some(dir) = std::env::var_os("LEMMA_TEST_SNAPSHOTS") {
            let png = PathBuf::from(dir).join("p-git-gutter-test.png");
            block_on(testmode::snapshot_next_frame(&f.state.window, &png)).unwrap();
        }
    }

    fn config_and_close() {
        let dir = repository("config", &[("main.tex", TEXT), ("b.tex", "b\n")]);
        let f = fixture(&dir);
        let editor = f.open("main.tex");
        f.wait_status(&editor, Status::Tracked { in_head: true });
        set_text(&editor, &TEXT.replace("one", "ONE"));
        f.wait_marks(&editor, "edited", |m| !m.is_empty());
        // Off: the renderer goes and git rests.
        let mut config = (*f.state.config.get()).clone();
        config.git.gutter = false;
        f.state.set_config(Rc::new(config.clone()));
        assert!(!git_gutter::has_renderer(&editor));
        assert_eq!(git_gutter::status(&editor), Some(Status::Off));
        let runs = git_gutter::git_runs();
        git_gutter::refresh(&f.state);
        let b = f.open("b.tex");
        assert!(!git_gutter::has_renderer(&b));
        assert_eq!(git_gutter::git_runs(), runs, "no git while off");
        // On again: both tabs get their marks.
        config.git.gutter = true;
        f.state.set_config(Rc::new(config));
        assert!(git_gutter::has_renderer(&editor), "known to be tracked");
        f.wait_status(&b, Status::Tracked { in_head: true });
        assert!(git_gutter::has_renderer(&b), "tracked once git answered");
        f.wait_marks(&editor, "on again", |m| {
            m.kind_of(2) == Some(MarkKind::Changed)
        });
        // Closing a tab removes the renderer and forgets the file.
        let weak = editor.view().downgrade();
        f.state.close_editor(&editor, true);
        common::pump_for(Duration::from_millis(50));
        assert!(git_gutter::marks(&editor).is_none());
        drop(editor);
        common::pump_for(Duration::from_millis(50));
        assert!(weak.upgrade().is_none(), "the closed view was freed");
        f.settle();
    }

    /// The git gutter's cost on `large.tex` (60k lines; release builds check the budgets): per
    /// keystroke on the main thread (typing with the gutter on against typing with it off), and
    /// per diff (the main thread only copies the text; hashing and diffing run on the jobs thread).
    fn perf_large() {
        let text = std::fs::read_to_string(common::fixtures().join("large.tex")).unwrap();
        let dir = repository("perf", &[("large.tex", &text)]);
        let f = fixture(&dir);
        let editor = f.open("large.tex");
        f.wait_status(&editor, Status::Tracked { in_head: true });
        let buffer = editor.buffer();
        buffer.place_cursor(&buffer.iter_at_line(30_000).unwrap());
        let type_keys = |n: usize| -> Vec<Duration> {
            let mut times = Vec::new();
            for i in 0..n {
                let started = Instant::now();
                buffer.insert_at_cursor(if i % 20 == 19 { "\n" } else { "x" });
                times.push(started.elapsed());
                common::pump_for(Duration::from_millis(2));
            }
            times.sort();
            times
        };
        let on = type_keys(300);
        let marks = f.wait_marks(&editor, "typed", |m| !m.is_empty());
        assert!(marks.kind_of(30_000).is_some(), "{marks:?}");
        let (main, jobs) = git_gutter::last_diff_cost(&editor).expect("a diff ran");
        let mut config = (*f.state.config.get()).clone();
        config.git.gutter = false;
        f.state.set_config(Rc::new(config));
        let off = type_keys(300);
        let median = |t: &[Duration]| t[t.len() / 2];
        let p99 = |t: &[Duration]| t[t.len() * 99 / 100];
        println!(
            "  keystroke p50 {:?} on / {:?} off, p99 {:?} on / {:?} off; diff: {main:?} main \
             thread, {jobs:?} jobs thread",
            median(&on),
            median(&off),
            p99(&on),
            p99(&off)
        );
        if !cfg!(debug_assertions) {
            assert!(
                median(&on).saturating_sub(median(&off)) < Duration::from_micros(200),
                "the gutter's share of a keystroke"
            );
            assert!(
                main < Duration::from_millis(2),
                "main thread per diff: {main:?}"
            );
            assert!(
                jobs < Duration::from_millis(60),
                "jobs thread per diff: {jobs:?}"
            );
        }
    }
}
