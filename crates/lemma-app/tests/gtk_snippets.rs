//! Snippet expansion through real GtkSourceView chunks (WP1.8 acceptance, ARCHITECTURE §9
//! risk 9).
//!
//! Every default snippet is expanded with `editor::snippets::expand` on a 4-space-indented
//! line of a real `TexView` + `Document`, then "X" is typed at the first focus position. The
//! buffer must equal the hand-written expansion (first stop filled, mirrors updated live,
//! continuation lines indented), the cursor must sit right after the X, the snippet's chunk
//! focus positions must equal the expected list, the document's `LineIndex` must stay exact,
//! and GLib must log no warnings or criticals.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_snippets`.

mod broadway_input;
mod common;

use gtk::prelude::*;
use lemma_app::document::{self, DocRef, Document};
use lemma_app::editor::TexView;
use lemma_app::editor::snippets::{self, ExpandError, build_gsv_snippet, expand, expand_chunks};
use lemma_config::EditorCfg;
use lemma_core::LineIndex;
use lemma_snippets::{Chunk, Compiled, SnippetMatch, SnippetSet};
use lemma_syntax::Context;
use sourceview5::prelude::*;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    if broadway_input::is_child() {
        return common::run(&[
            (
                regress2_e2::REAL_CHILD,
                regress2_e2::real_nested_snippets_child,
            ),
            (autosnippets::REAL_CHILD, autosnippets::real_child),
        ]);
    }
    let mut tests: Vec<common::Test> = vec![
        ("warnings_are_counted", warnings_are_counted),
        ("chunks_map_onto_gsv_chunks", chunks_map_onto_gsv_chunks),
        (
            "every_default_expands_on_an_indented_line",
            every_default_expands,
        ),
        (
            "undefined_macros_expand_the_alternative_body",
            undefined_macros_expand_the_alternative,
        ),
        (
            "one_undo_restores_the_trigger",
            one_undo_restores_the_trigger,
        ),
        (
            "undo_after_typing_into_a_stop",
            undo_after_typing_into_a_stop,
        ),
        ("manual_prefix_is_replaced", manual_prefix_is_replaced),
        (
            "text_around_the_trigger_is_kept",
            text_around_the_trigger_is_kept,
        ),
        ("tab_indentation_is_copied", tab_indentation_is_copied),
        (
            "nested_expansion_inside_a_stop",
            nested_expansion_inside_a_stop,
        ),
        ("sessions_can_be_ended", sessions_can_be_ended),
        ("stale_match_changes_nothing", stale_match_changes_nothing),
        (
            "read_only_view_changes_nothing",
            read_only_view_changes_nothing,
        ),
    ];
    tests.extend_from_slice(regress2_e2::TESTS);
    tests.extend_from_slice(autosnippets::TESTS);
    common::run(&tests)
}

// ───────────── Expected expansions ─────────────

/// One default snippet, expanded on the line `INDENT + trigger` with "X" typed at the first
/// focus position (stop 1, or `$0` when the snippet has no numbered stops).
struct Case {
    trigger: &'static str,
    /// The lines that replace `INDENT + trigger`.
    lines: &'static [&'static str],
    /// The focus position of each chunk (−1 = text or mirror).
    focus: &'static [i32],
}

const fn case(
    trigger: &'static str,
    lines: &'static [&'static str],
    focus: &'static [i32],
) -> Case {
    Case {
        trigger,
        lines,
        focus,
    }
}

/// `\begin{env}$1` / `  $0` / `\end{env}`.
const ENV_WITH_TITLE: &[i32] = &[-1, 1, -1, 0, -1];
/// `\begin{env}` / `  $0` / `\end{env}`.
const ENV_BODY: &[i32] = &[-1, 0, -1];
/// Text, `$1`, text, `$0`.
const ONE_STOP: &[i32] = &[-1, 1, -1, 0];
/// Text, `$1`, text, `$2`, text, `$0`.
const TWO_STOPS: &[i32] = &[-1, 1, -1, 2, -1, 0];
/// Text and the implicit `$0` at its end.
const PLAIN: &[i32] = &[-1, 0];

const CASES: &[Case] = &[
    // Environments: manual, line_begin.
    case(
        "thm",
        &[r"    \begin{theorem}X", "      ", r"    \end{theorem}"],
        ENV_WITH_TITLE,
    ),
    case(
        "lem",
        &[r"    \begin{lemma}X", "      ", r"    \end{lemma}"],
        ENV_WITH_TITLE,
    ),
    case(
        "prop",
        &[
            r"    \begin{proposition}X",
            "      ",
            r"    \end{proposition}",
        ],
        ENV_WITH_TITLE,
    ),
    case(
        "cor",
        &[r"    \begin{corollary}X", "      ", r"    \end{corollary}"],
        ENV_WITH_TITLE,
    ),
    case(
        "def",
        &[
            r"    \begin{definition}X",
            "      ",
            r"    \end{definition}",
        ],
        ENV_WITH_TITLE,
    ),
    case(
        "rem",
        &[r"    \begin{remark}X", "      ", r"    \end{remark}"],
        ENV_WITH_TITLE,
    ),
    case(
        "pf",
        &[r"    \begin{proof}X", "      ", r"    \end{proof}"],
        ENV_WITH_TITLE,
    ),
    case(
        "eg",
        &[r"    \begin{example}X", "      ", r"    \end{example}"],
        ENV_WITH_TITLE,
    ),
    case(
        "eq",
        &[r"    \begin{equation}", "      X", r"    \end{equation}"],
        ENV_BODY,
    ),
    case(
        "eqs",
        &[r"    \begin{equation*}", "      X", r"    \end{equation*}"],
        ENV_BODY,
    ),
    case(
        "ali",
        &[r"    \begin{align}", "      X", r"    \end{align}"],
        ENV_BODY,
    ),
    case(
        "alis",
        &[r"    \begin{align*}", "      X", r"    \end{align*}"],
        ENV_BODY,
    ),
    case(
        "gat",
        &[r"    \begin{gather}", "      X", r"    \end{gather}"],
        ENV_BODY,
    ),
    case(
        "gats",
        &[r"    \begin{gather*}", "      X", r"    \end{gather*}"],
        ENV_BODY,
    ),
    case(
        "alid",
        &[r"    \begin{aligned}", "      X", r"    \end{aligned}"],
        ENV_BODY,
    ),
    case(
        "pmat",
        &[r"    \begin{pmatrix}", "      X", r"    \end{pmatrix}"],
        ENV_BODY,
    ),
    case(
        "bmat",
        &[r"    \begin{bmatrix}", "      X", r"    \end{bmatrix}"],
        ENV_BODY,
    ),
    case(
        "tcd",
        &[r"    \begin{tikzcd}", "      X", r"    \end{tikzcd}"],
        ENV_BODY,
    ),
    case(
        "beg",
        &[r"    \begin{X}", "      ", r"    \end{X}"],
        &[-1, 1, -1, 0, -1, -1, -1],
    ),
    case(
        "itm",
        &[
            r"    \begin{itemize}",
            r"      \item X",
            r"    \end{itemize}",
        ],
        ENV_BODY,
    ),
    case(
        "enum",
        &[
            r"    \begin{enumerate}",
            r"      \item X",
            r"    \end{enumerate}",
        ],
        ENV_BODY,
    ),
    case("ii", &[r"    \item X"], PLAIN),
    case(
        "fig",
        &[
            r"    \begin{figure}[htbp]",
            r"      \centering",
            r"      \includegraphics[width=X\textwidth]{}",
            r"      \caption{}",
            r"      \label{fig:}",
            r"    \end{figure}",
            "    ",
        ],
        &[-1, 1, -1, 2, -1, 3, -1, 4, -1, 0],
    ),
    // Sections: manual.
    case("sec", &[r"    \section{X}\label{sec:}", "    "], TWO_STOPS),
    case(
        "sub",
        &[r"    \subsection{X}\label{sub:}", "    "],
        TWO_STOPS,
    ),
    case(
        "ssub",
        &[r"    \subsubsection{X}\label{ssub:}", "    "],
        TWO_STOPS,
    ),
    // Text autosnippets.
    case("mk", &["    $X$"], ONE_STOP),
    case("dm", &[r"    \[", "      X", r"    \]", "    "], ONE_STOP),
    // Math autosnippets: structure.
    case("ff", &[r"    \frac{X}{}"], TWO_STOPS),
    case("sq", &[r"    \sqrt{X}"], ONE_STOP),
    case("td", &["    ^{X}"], ONE_STOP),
    case("__", &["    _{X}"], ONE_STOP),
    case("inv", &["    ^{-1}X"], PLAIN),
    case("sum", &[r"    \sum_{X}^{}"], TWO_STOPS),
    case("prod", &[r"    \prod_{X}^{}"], TWO_STOPS),
    case("lim", &[r"    \lim_{X}"], ONE_STOP),
    case("int", &[r"    \int_{X}^{}"], TWO_STOPS),
    case(
        "cas",
        &[r"    \begin{cases}", "      X", r"    \end{cases}"],
        ONE_STOP,
    ),
    case("set", &[r"    \{X\}"], ONE_STOP),
    // Fonts and accents.
    case("cal", &[r"    \mathcal{X}"], ONE_STOP),
    case("scr", &[r"    \mathscr{X}"], ONE_STOP),
    case("op", &[r"    \operatorname{X}"], ONE_STOP),
    case("bb", &[r"    \mathbb{X}"], ONE_STOP),
    case("mfr", &[r"    \mathfrak{X}"], ONE_STOP),
    case("ol", &[r"    \overline{X}"], ONE_STOP),
    case("hat", &[r"    \hat{X}"], ONE_STOP),
    case("til", &[r"    \tilde{X}"], ONE_STOP),
    case("wt", &[r"    \widetilde{X}"], ONE_STOP),
    case("wh", &[r"    \widehat{X}"], ONE_STOP),
    case("tt", &[r"    \text{X}"], ONE_STOP),
    // Delimiters.
    case("lr(", &[r"    \left( X \right)"], ONE_STOP),
    case("lr[", &[r"    \left[ X \right]"], ONE_STOP),
    case("lr{", &[r"    \left\{ X \right\}"], ONE_STOP),
    case("lr|", &[r"    \left| X \right|"], ONE_STOP),
    case("lr<", &[r"    \left\langle X \right\rangle"], ONE_STOP),
    // Arrows, relations, symbols.
    case("->", &[r"    \toX"], PLAIN),
    case("=>", &[r"    \impliesX"], PLAIN),
    case("<=", &[r"    \leqX"], PLAIN),
    case(">=", &[r"    \geqX"], PLAIN),
    case("!=", &[r"    \neqX"], PLAIN),
    case("~=", &[r"    \congX"], PLAIN),
    case("...", &[r"    \dotsX"], PLAIN),
    case("map", &[r"    \mapstoX"], PLAIN),
    case("inj", &[r"    \hookrightarrowX"], PLAIN),
    case("surj", &[r"    \twoheadrightarrowX"], PLAIN),
    case("iff", &[r"    \iffX"], PLAIN),
    case("inn", &[r"    \inX"], PLAIN),
    case("xx", &[r"    \timesX"], PLAIN),
    case("ox", &[r"    \otimesX"], PLAIN),
    case("o+", &[r"    \oplusX"], PLAIN),
    case("AA", &[r"    \forallX"], PLAIN),
    case("EE", &[r"    \existsX"], PLAIN),
    // Operators and number sets, with the project's macros defined.
    case("hom", &[r"    \HomX"], PLAIN),
    case("spec", &[r"    \SpecX"], PLAIN),
    case("proj", &[r"    \ProjX"], PLAIN),
    case("ker", &[r"    \KerX"], PLAIN),
    case("coker", &[r"    \cokerX"], PLAIN),
    case("ext", &[r"    \ExtX"], PLAIN),
    case("NN", &[r"    \NX"], PLAIN),
    case("ZZ", &[r"    \ZX"], PLAIN),
    case("QQ", &[r"    \QX"], PLAIN),
    case("RR", &[r"    \RX"], PLAIN),
    case("CC", &[r"    \CX"], PLAIN),
    case("KK", &[r"    \KX"], PLAIN),
    case("FF", &[r"    \FX"], PLAIN),
    // Greek letters.
    case(";a", &[r"    \alphaX"], PLAIN),
    case(";b", &[r"    \betaX"], PLAIN),
    case(";g", &[r"    \gammaX"], PLAIN),
    case(";d", &[r"    \deltaX"], PLAIN),
    case(";e", &[r"    \varepsilonX"], PLAIN),
    case(";l", &[r"    \lambdaX"], PLAIN),
    case(";m", &[r"    \muX"], PLAIN),
    case(";p", &[r"    \piX"], PLAIN),
    case(";s", &[r"    \sigmaX"], PLAIN),
    case(";f", &[r"    \varphiX"], PLAIN),
    case(";w", &[r"    \omegaX"], PLAIN),
    case(";G", &[r"    \GammaX"], PLAIN),
    case(";D", &[r"    \DeltaX"], PLAIN),
    case(";L", &[r"    \LambdaX"], PLAIN),
    case(";S", &[r"    \SigmaX"], PLAIN),
    case(";O", &[r"    \OmegaX"], PLAIN),
];

/// The `if_undefined` defaults: (trigger, macro name, expansion when the macro is undefined).
const ALT_CASES: &[(&str, &str, &str)] = &[
    ("hom", "Hom", r"    \operatorname{Hom}X"),
    ("spec", "Spec", r"    \operatorname{Spec}X"),
    ("proj", "Proj", r"    \operatorname{Proj}X"),
    ("ker", "Ker", r"    \operatorname{Ker}X"),
    ("coker", "coker", r"    \operatorname{coker}X"),
    ("ext", "Ext", r"    \operatorname{Ext}X"),
    ("NN", "N", r"    \mathbb{N}X"),
    ("ZZ", "Z", r"    \mathbb{Z}X"),
    ("QQ", "Q", r"    \mathbb{Q}X"),
    ("RR", "R", r"    \mathbb{R}X"),
    ("CC", "C", r"    \mathbb{C}X"),
    ("KK", "K", r"    \mathbb{K}X"),
    ("FF", "F", r"    \mathbb{F}X"),
];

const INDENT: &str = "    ";
const BEFORE: &str = "% before\n";
const AFTER: &str = "\n% after";

// ───────────── Tests ─────────────

fn chunks_map_onto_gsv_chunks() {
    let problems = common::logged_problems();
    let chunks = [
        Chunk::Text(r"\$a$".into()),
        stop(1, ""),
        stop(2, r"\alpha"),
        Chunk::Mirror(1),
        stop(0, ""),
    ];
    let snippet = build_gsv_snippet(&chunks);
    assert_eq!(snippet.n_chunks(), 5);
    let chunk = |i| snippet.nth_chunk(i);

    assert_eq!(chunk(0).text().as_str(), r"\$a$");
    assert!(chunk(0).is_text_set());
    assert_eq!(chunk(0).focus_position(), -1);
    assert!(chunk(0).spec().unwrap_or_default().is_empty());

    assert_eq!(chunk(1).focus_position(), 1);
    assert!(!chunk(1).is_text_set());

    assert_eq!(chunk(2).focus_position(), 2);
    assert_eq!(chunk(2).text().as_str(), r"\alpha");
    assert!(chunk(2).is_text_set());

    assert_eq!(chunk(3).focus_position(), -1);
    assert_eq!(chunk(3).spec().map(String::from), Some("$1".to_owned()));
    assert!(!chunk(3).is_text_set());

    assert_eq!(chunk(4).focus_position(), 0);
    assert!(!chunk(4).is_text_set());

    // Pushed into a view, the literal `\$` and `$` survive and the mirror follows stop 1.
    let fx = Fixture::new("");
    let mut start = fx.buffer().start_iter();
    fx.view.push_snippet(&snippet, Some(&mut start));
    fx.type_text("x");
    assert_eq!(fx.text(), r"\$a$x\alphax");
    fx.assert_line_index_exact();
    common::assert_no_new_problems(problems);
}

fn every_default_expands() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    assert_cases_cover(&set, CASES.iter().map(|c| c.trigger));

    let mut failures = Vec::new();
    for compiled in set.iter() {
        let trigger = compiled.def.trigger.as_str();
        let case = CASES
            .iter()
            .find(|c| c.trigger == trigger)
            .expect("checked by assert_cases_cover");
        let mut asked = Vec::new();
        let got = expand_on_indented_line(compiled, |name| {
            asked.push(name.to_owned());
            true
        });
        let expected_asks: Vec<&str> = compiled.def.required_macro().into_iter().collect();
        failures.extend(got.mismatches(trigger, &case.lines.join("\n"), case.focus));
        if asked != expected_asks {
            failures.push(format!(
                "{trigger}: asked about {asked:?}, expected {expected_asks:?}"
            ));
        }
        if got.selected != first_default(&compiled.chunks) {
            failures.push(format!(
                "{trigger}: pre-selected {:?}, expected {:?}",
                got.selected,
                first_default(&compiled.chunks)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} problems:\n{}",
        failures.len(),
        failures.join("\n")
    );
    common::assert_no_new_problems(problems);
}

fn undefined_macros_expand_the_alternative() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    let with_alt: Vec<&Compiled> = set.iter().filter(|c| c.alt.is_some()).collect();
    assert_cases_cover_subset(&with_alt, ALT_CASES.iter().map(|c| c.0));

    let mut failures = Vec::new();
    for compiled in with_alt {
        let trigger = compiled.def.trigger.as_str();
        let &(_, name, expected) = ALT_CASES
            .iter()
            .find(|c| c.0 == trigger)
            .expect("checked by assert_cases_cover_subset");
        let mut asked = Vec::new();
        let got = expand_on_indented_line(compiled, |name| {
            asked.push(name.to_owned());
            false
        });
        failures.extend(got.mismatches(trigger, expected, PLAIN));
        if asked != [name] {
            failures.push(format!(
                "{trigger}: asked about {asked:?}, expected [{name:?}]"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    // An alternative body with a tab stop (a user snippet).
    let user = SnippetSet::from_toml(
        r"
        [[snippet]]
        trigger = 'OO'
        body = '\O'
        if_undefined = '\mathcal{O}_{$1}'
        auto = true
        context = 'math'
        ",
    )
    .expect("a valid snippet file");
    let compiled = user.iter().next().expect("one snippet");
    let got = expand_on_indented_line(compiled, |_| false);
    let mismatches = got.mismatches("OO", r"    \mathcal{O}_{X}", ONE_STOP);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    let got = expand_on_indented_line(compiled, |_| true);
    let mismatches = got.mismatches("OO", r"    \OX", PLAIN);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    common::assert_no_new_problems(problems);
}

fn one_undo_restores_the_trigger() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    // (trigger, expansion, context of an autosnippet or `None` for a manual one)
    let cases = [
        ("ff", r"    \frac{}{}", Some(math())),
        (
            "thm",
            "    \\begin{theorem}\n      \n    \\end{theorem}",
            None,
        ),
        ("mk", "    $$", Some(Context::Text)),
    ];
    for (trigger, expanded, auto) in cases {
        let fx = Fixture::new(&format!("{BEFORE}{INDENT}"));
        fx.cursor_to_line_end(1);
        for c in trigger.chars() {
            fx.type_text(&c.to_string());
        }
        let line = format!("{INDENT}{trigger}");
        let m = match &auto {
            Some(ctx) => set
                .auto_match(&line, ctx)
                .unwrap_or_else(|| panic!("{trigger} fires after {line:?}")),
            None => manual_match(&set, trigger, trigger),
        };
        expand(&fx.view, &m, |_| true).expect("expands");
        assert_eq!(fx.text(), format!("{BEFORE}{expanded}"), "{trigger}");

        let buffer = fx.buffer();
        assert!(buffer.can_undo());
        buffer.undo();
        assert_eq!(fx.text(), format!("{BEFORE}{line}"), "{trigger}: one undo");
        assert_eq!(
            fx.cursor(),
            char_len(&format!("{BEFORE}{line}")),
            "{trigger}: the cursor is back after the trigger"
        );
        fx.assert_line_index_exact();

        assert!(buffer.can_redo());
        buffer.redo();
        assert_eq!(fx.text(), format!("{BEFORE}{expanded}"), "{trigger}: redo");
        fx.assert_line_index_exact();
    }
    common::assert_no_new_problems(problems);
}

fn undo_after_typing_into_a_stop() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    let env = |name: &str| format!("{BEFORE}    \\begin{{{name}}}\n      \n    \\end{{{name}}}");
    let trigger_line = format!("{BEFORE}{INDENT}beg");

    // A mirrored stop: GtkSourceView rewrites the mirror while the session is active, so the
    // session must end before undo replays the history (see `snippets::end_snippet_sessions`).
    let fx = Fixture::new(&trigger_line);
    fx.cursor_to_line_end(1);
    expand(&fx.view, &manual_match(&set, "beg", "beg"), |_| true).expect("expands");
    for c in "pf".chars() {
        fx.type_text(&c.to_string());
    }
    assert_eq!(fx.text(), env("pf"));
    let buffer = fx.buffer();
    let mut seen = vec![fx.text()];
    while fx.text() != trigger_line {
        assert!(buffer.can_undo(), "stuck at {:?}", fx.text());
        assert!(seen.len() < 10, "too many undo steps: {seen:#?}");
        buffer.undo();
        let text = fx.text();
        assert!(
            [env(""), env("p"), trigger_line.clone()].contains(&text),
            "undo step {} gave {text:?}",
            seen.len()
        );
        fx.assert_line_index_exact();
        seen.push(text);
    }
    // Each keystroke is its own undo step (its mirror update keeps GTK from merging them).
    assert_eq!(seen, [env("pf"), env("p"), env(""), trigger_line.clone()]);
    while buffer.can_redo() {
        buffer.redo();
        fx.assert_line_index_exact();
    }
    assert_eq!(
        fx.text(),
        env("pf"),
        "redo replays the expansion and the typing"
    );

    // Without mirrors: the first undo empties the stop, the second restores the trigger.
    let fx = Fixture::new(&format!("{BEFORE}{INDENT}ff"));
    fx.cursor_to_line_end(1);
    expand(&fx.view, &whole_trigger(compiled(&set, "ff")), |_| true).expect("expands");
    fx.type_text("a");
    assert_eq!(fx.text(), format!("{BEFORE}    \\frac{{a}}{{}}"));
    fx.buffer().undo();
    assert_eq!(fx.text(), format!("{BEFORE}    \\frac{{}}{{}}"));
    fx.buffer().undo();
    assert_eq!(fx.text(), format!("{BEFORE}{INDENT}ff"));
    fx.assert_line_index_exact();
    common::assert_no_new_problems(problems);
}

fn sessions_can_be_ended() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    let fx = Fixture::new(&format!("{INDENT}beg"));
    fx.cursor_to_line_end(0);
    let snippet = expand(&fx.view, &manual_match(&set, "beg", "beg"), |_| true).expect("expands");
    assert!(
        snippet.buffer().is_some(),
        "the session is active at stop 1"
    );
    fx.type_text("a");
    let enabled = fx.view.enables_snippets();
    snippets::end_snippet_sessions(&fx.view);
    assert!(snippet.buffer().is_none(), "the session has ended");
    assert_eq!(
        fx.view.enables_snippets(),
        enabled,
        "the setting is restored"
    );
    // Typing no longer updates the mirror.
    fx.type_text("b");
    assert_eq!(fx.text(), "    \\begin{ab}\n      \n    \\end{a}");

    // A snippet without numbered stops ends as soon as it is pushed.
    let fx = Fixture::new("x->");
    fx.cursor_to_line_end(0);
    let snippet =
        expand(&fx.view, &whole_trigger(compiled(&set, "->")), |_| true).expect("expands");
    assert!(snippet.buffer().is_none());
    assert_eq!(fx.text(), r"x\to");
    common::assert_no_new_problems(problems);
}

fn manual_prefix_is_replaced() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    let fx = Fixture::new(&format!("{BEFORE}{INDENT}th"));
    fx.cursor_to_line_end(1);
    let m = manual_match(&set, "th", "thm");
    assert_eq!(m.trigger_len, 2);
    expand(&fx.view, &m, |_| true).expect("expands");
    fx.type_text("[Yoneda]");
    assert_eq!(
        fx.text(),
        format!("{BEFORE}    \\begin{{theorem}}[Yoneda]\n      \n    \\end{{theorem}}")
    );
    fx.assert_line_index_exact();
    common::assert_no_new_problems(problems);
}

fn text_around_the_trigger_is_kept() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    let fx = Fixture::new("  $α ff$ é\nnext");
    let cursor = fx.buffer().iter_at_line_offset(0, 7).expect("line 0");
    fx.buffer().place_cursor(&cursor);
    let m = set.auto_match("  $α ff", &math()).expect("ff fires");
    expand(&fx.view, &m, |_| true).expect("expands");
    fx.type_text("1");
    assert_eq!(fx.text(), "  $α \\frac{1}{}$ é\nnext");
    assert_eq!(fx.cursor(), char_len(r"  $α \frac{1"));

    let fx = Fixture::new("  $x$ dm tail");
    let cursor = fx.buffer().iter_at_line_offset(0, 8).expect("line 0");
    fx.buffer().place_cursor(&cursor);
    let m = set
        .auto_match("  $x$ dm", &Context::Text)
        .expect("dm fires");
    expand(&fx.view, &m, |_| true).expect("expands");
    fx.type_text("y");
    assert_eq!(fx.text(), "  $x$ \\[\n    y\n  \\]\n   tail");
    fx.assert_line_index_exact();

    // A multibyte trigger: exactly its characters are replaced.
    let user = SnippetSet::from_toml(
        r"
        [[snippet]]
        trigger = 'αα'
        body = '\alpha'
        auto = true
        context = 'math'
        ",
    )
    .expect("a valid snippet file");
    let fx = Fixture::new("é αα");
    fx.cursor_to_line_end(0);
    let m = user.auto_match("é αα", &math()).expect("αα fires");
    assert_eq!(m.trigger_len, 4);
    expand(&fx.view, &m, |_| true).expect("expands");
    assert_eq!(fx.text(), r"é \alpha");
    fx.assert_line_index_exact();
    common::assert_no_new_problems(problems);
}

fn warnings_are_counted() {
    let before = common::logged_problems();
    common::expect_logged_problems(1);
    glib::g_warning!(
        "lemma-test",
        "an expected warning (checks the warning counter)"
    );
    assert_eq!(common::logged_problems(), before + 1);
}

fn tab_indentation_is_copied() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    let fx = Fixture::new("\t\tbeg");
    fx.cursor_to_line_end(0);
    let m = manual_match(&set, "beg", "beg");
    expand(&fx.view, &m, |_| true).expect("expands");
    fx.type_text("proof");
    assert_eq!(fx.text(), "\t\t\\begin{proof}\n\t\t  \n\t\t\\end{proof}");

    // A line without indentation stays unindented.
    let fx = Fixture::new("beg");
    fx.cursor_to_line_end(0);
    let m = manual_match(&set, "beg", "beg");
    expand(&fx.view, &m, |_| true).expect("expands");
    assert_eq!(fx.text(), "\\begin{}\n  \n\\end{}");
    common::assert_no_new_problems(problems);
}

fn nested_expansion_inside_a_stop() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    let ctx = math();
    let fx = Fixture::new(&format!("{INDENT}ff"));
    fx.cursor_to_line_end(0);
    let m = set.auto_match("    ff", &ctx).expect("ff fires");
    expand(&fx.view, &m, |_| true).expect("expands");
    fx.type_text("f");
    fx.type_text("f");
    let line = fx.line_before_cursor();
    assert_eq!(line, r"    \frac{ff");
    let m = set.auto_match(&line, &ctx).expect("ff fires after `{`");
    expand(&fx.view, &m, |_| true).expect("expands inside the outer stop");
    fx.type_text("a");
    assert_eq!(fx.text(), r"    \frac{\frac{a}{}}{}");
    fx.assert_line_index_exact();
    common::assert_no_new_problems(problems);
}

fn stale_match_changes_nothing() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    let fx = Fixture::new(&format!("{INDENT}xx"));
    fx.cursor_to_line_end(0);
    let m = whole_trigger(compiled(&set, "ff"));
    let err = expand(&fx.view, &m, |_| true).expect_err("the trigger is not there");
    assert_eq!(err, ExpandError::TriggerNotBeforeCursor("ff".into()));
    assert_eq!(fx.text(), "    xx");
    assert!(!fx.buffer().can_undo());

    // A `trigger_len` longer than the trigger.
    let bad = SnippetMatch {
        trigger_len: 5,
        ..whole_trigger(compiled(&set, "ff"))
    };
    let err = expand(&fx.view, &bad, |_| true).expect_err("an invalid match");
    assert_eq!(err, ExpandError::TriggerNotBeforeCursor("ff".into()));

    // `expand_chunks` checks the typed text the same way.
    let err = expand_chunks(&fx.view, &[stop(0, "")], "yy").expect_err("not before the cursor");
    assert_eq!(err, ExpandError::TriggerNotBeforeCursor("yy".into()));
    assert_eq!(fx.text(), "    xx");
    common::assert_no_new_problems(problems);
}

fn read_only_view_changes_nothing() {
    let problems = common::logged_problems();
    let set = SnippetSet::defaults();
    let fx = Fixture::new(&format!("{INDENT}ff"));
    fx.cursor_to_line_end(0);
    fx.view.set_editable(false);
    let m = whole_trigger(compiled(&set, "ff"));
    assert_eq!(
        expand(&fx.view, &m, |_| true).expect_err("read-only"),
        ExpandError::NotEditable
    );
    assert_eq!(fx.text(), "    ff");
    common::assert_no_new_problems(problems);
}

// ───────────── Helpers ─────────────

/// What expanding one snippet and typing "X" produced.
struct Expanded {
    /// The selection right after the push (a pre-selected default).
    selected: String,
    /// The buffer after typing.
    text: String,
    /// The cursor after typing, as a char offset.
    cursor: i32,
    /// The focus position of each chunk of the pushed snippet.
    focus: Vec<i32>,
    /// Whether the document's `LineIndex` matched its text after typing.
    line_index_exact: bool,
}

impl Expanded {
    /// Differences from `expected` (the expanded lines; "X" marks the typed text, whose first
    /// occurrence must be just before the cursor) and the expected focus positions.
    fn mismatches(&self, trigger: &str, expected: &str, focus: &[i32]) -> Vec<String> {
        let mut out = Vec::new();
        let text = format!("{BEFORE}{expected}{AFTER}");
        if self.text != text {
            out.push(format!(
                "{trigger}: buffer {:?}, expected {text:?}",
                self.text
            ));
        }
        let x = text.find('X').expect("expected text contains X");
        let cursor = char_len(&text[..=x]);
        if self.cursor != cursor {
            out.push(format!(
                "{trigger}: cursor at {}, expected {cursor} (after the typed X)",
                self.cursor
            ));
        }
        if self.focus != focus {
            out.push(format!(
                "{trigger}: focus positions {:?}, expected {focus:?}",
                self.focus
            ));
        }
        if !self.line_index_exact {
            out.push(format!("{trigger}: the document's LineIndex is stale"));
        }
        out
    }
}

/// Expands `compiled` (whole trigger typed) on the line `INDENT + trigger` between two other
/// lines and types "X" at the first focus position.
fn expand_on_indented_line(
    compiled: &Compiled,
    macro_defined: impl FnOnce(&str) -> bool,
) -> Expanded {
    let trigger = &compiled.def.trigger;
    let fx = Fixture::new(&format!("{BEFORE}{INDENT}{trigger}{AFTER}"));
    fx.cursor_to_line_end(1);
    let snippet = expand(&fx.view, &whole_trigger(compiled), macro_defined)
        .unwrap_or_else(|e| panic!("{trigger}: {e}"));
    let selected = fx.selection();
    fx.type_text("X");
    Expanded {
        selected,
        text: fx.text(),
        cursor: fx.cursor(),
        focus: (0..snippet.n_chunks())
            .map(|i| snippet.nth_chunk(i).focus_position())
            .collect(),
        line_index_exact: fx.line_index_exact(),
    }
}

/// The match for `compiled` with its whole trigger typed (what `auto_match` returns).
fn whole_trigger(compiled: &Compiled) -> SnippetMatch<'_> {
    SnippetMatch {
        def: &compiled.def,
        chunks: &compiled.chunks,
        trigger_len: compiled.def.trigger.len(),
        alt_chunks: compiled.alt.as_deref(),
    }
}

fn compiled<'a>(set: &'a SnippetSet, trigger: &str) -> &'a Compiled {
    set.iter()
        .find(|c| c.def.trigger == trigger)
        .unwrap_or_else(|| panic!("no snippet {trigger:?}"))
}

/// The manual match of `trigger` for `prefix` typed on an indented line in text.
fn manual_match<'a>(set: &'a SnippetSet, prefix: &str, trigger: &str) -> SnippetMatch<'a> {
    set.manual(prefix, &format!("{INDENT}{prefix}"), &Context::Text)
        .into_iter()
        .find(|m| m.def.trigger == trigger)
        .unwrap_or_else(|| panic!("{prefix:?} offers {trigger:?}"))
}

/// The default of the stop the cursor visits first: the lowest numbered stop, else `$0`.
fn first_default(chunks: &[Chunk]) -> &str {
    let stops = chunks.iter().filter_map(|c| match c {
        Chunk::Stop { n, default } => Some((*n, default.as_str())),
        _ => None,
    });
    stops
        .min_by_key(|&(n, _)| if n == 0 { u8::MAX } else { n })
        .map_or("", |(_, default)| default)
}

fn assert_cases_cover<'a>(set: &SnippetSet, triggers: impl Iterator<Item = &'a str>) {
    assert_eq!(set.len(), 101, "the curated defaults");
    let all: Vec<&Compiled> = set.iter().collect();
    assert_cases_cover_subset(&all, triggers);
}

/// The table lists each snippet of `compiled` exactly once and nothing else.
fn assert_cases_cover_subset<'a>(compiled: &[&Compiled], triggers: impl Iterator<Item = &'a str>) {
    let mut table: Vec<&str> = triggers.collect();
    let mut snippets: Vec<&str> = compiled.iter().map(|c| c.def.trigger.as_str()).collect();
    table.sort_unstable();
    snippets.sort_unstable();
    let unique = {
        let mut u = snippets.clone();
        u.dedup();
        u.len()
    };
    assert_eq!(unique, snippets.len(), "default triggers are unique");
    assert_eq!(
        table, snippets,
        "the expected table covers exactly these snippets"
    );
}

fn stop(n: u8, default: &str) -> Chunk {
    Chunk::Stop {
        n,
        default: default.into(),
    }
}

fn math() -> Context {
    Context::Math {
        display: false,
        env: None,
    }
}

fn char_len(s: &str) -> i32 {
    i32::try_from(s.chars().count()).expect("short text")
}

/// A `TexView` on an open `Document`, as an editor tab has them, inside an unshown window.
struct Fixture {
    doc: DocRef,
    view: TexView,
    window: gtk::Window,
}

impl Fixture {
    fn new(text: &str) -> Self {
        let path = PathBuf::from("/nonexistent/lemma-test/main.tex");
        let buffer = document::new_buffer(&path);
        buffer.set_text(text);
        buffer.set_modified(false);
        let doc = Document::new_open(path, buffer, sourceview5::File::new());
        let view = TexView::new(&doc, &EditorCfg::default()).expect("an open document");
        let window = gtk::Window::new();
        window.set_child(Some(&view));
        Self { doc, view, window }
    }

    fn buffer(&self) -> gtk::TextBuffer {
        self.view.buffer()
    }

    fn text(&self) -> String {
        self.doc.text()
    }

    fn cursor_to_line_end(&self, line: i32) {
        let mut iter = self.buffer().iter_at_line(line).expect("the line exists");
        if !iter.ends_line() {
            iter.forward_to_line_end();
        }
        self.buffer().place_cursor(&iter);
    }

    /// The cursor as a char offset.
    fn cursor(&self) -> i32 {
        let buffer = self.buffer();
        buffer.iter_at_mark(&buffer.get_insert()).offset()
    }

    fn selection(&self) -> String {
        self.buffer()
            .selection_bounds()
            .map(|(a, b)| a.slice(&b).to_string())
            .unwrap_or_default()
    }

    fn line_before_cursor(&self) -> String {
        let buffer = self.buffer();
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        let mut start = cursor;
        start.set_line_offset(0);
        start.slice(&cursor).to_string()
    }

    /// Types `text` the way GtkTextView commits input-method text: one user action that
    /// replaces the selection.
    fn type_text(&self, text: &str) {
        let buffer = self.buffer();
        buffer.begin_user_action();
        buffer.delete_selection(true, true);
        buffer.insert_interactive_at_cursor(text, true);
        buffer.end_user_action();
    }

    fn line_index_exact(&self) -> bool {
        *self.doc.line_index() == LineIndex::new(&self.doc.text())
    }

    fn assert_line_index_exact(&self) {
        assert!(self.line_index_exact(), "the document's LineIndex is stale");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.window.destroy();
    }
}

mod regress2_e2 {
    //! Regression tests for verified area-E2 defects of the second review pass (completion,
    //! snippets, the key layer, Vim, the project index). Each test reproduces one defect and fails
    //! until it is fixed.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_regress2_e2`.
    //!
    //! - Defects that need GtkSourceView's own Tab handling (snippet stops) run on real key events
    //!   in a child on a private Broadway daemon (`broadway_input`).
    //!
    //! No test can start a real agent: the configuration points at no adapter and the agent
    //! scenario does not exist.

    use super::broadway_input;
    use super::common;

    use super::broadway_input::Browser;
    use adw::prelude::*;
    use gtk::gdk;
    use lemma_app::agent::AgentState;
    use lemma_app::agent::panel::{self, PanelCommand};
    use lemma_app::editor::Editor;
    use lemma_app::editor::completion;
    use lemma_app::editor::keys::{self, KeyEvent};
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::Config;
    use lemma_core::ProjectRoot;
    use std::cell::RefCell;
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    pub(super) const REAL_CHILD: &str = "real_input_nested_snippets";

    pub(super) const TESTS: &[common::Test] = &[
        // E2-1
        (
            "regress2_agentstop_bang_keeps_the_agent_stopped",
            regress2_agentstop_bang_keeps_the_agent_stopped,
        ),
        // E2-3
        (
            "regress2_no_latex_autosnippets_in_other_files",
            regress2_no_latex_autosnippets_in_other_files,
        ),
        // E2-4
        (
            "regress2_begin_accept_closes_nested_and_commented",
            regress2_begin_accept_closes_nested_and_commented,
        ),
        // E2-8
        (
            "regress2_crlf_environment_expansion_keeps_crlf",
            regress2_crlf_environment_expansion_keeps_crlf,
        ),
        // E2-9
        (
            "regress2_tab_step_out_skips_opening_and_escaped_dollars",
            regress2_tab_step_out_skips_opening_and_escaped_dollars,
        ),
        // E2-12
        (
            "regress2_sibling_sharing_macros_is_not_promoted",
            regress2_sibling_sharing_macros_is_not_promoted,
        ),
        // E2-13
        (
            "regress2_closed_tab_leaves_the_index",
            regress2_closed_tab_leaves_the_index,
        ),
        // E2-14
        (
            "regress2_reindex_never_merges_an_older_result_last",
            regress2_reindex_never_merges_an_older_result_last,
        ),
        // E2-16 / E2-17 / E2-18
        (
            "regress2_nested_and_replacement_snippets_on_real_keys",
            regress2_nested_and_replacement_snippets_on_real_keys,
        ),
    ];

    const TIMEOUT: Duration = Duration::from_secs(10);
    /// Marks the cursor in the texts given to [`Fixture::set`].
    const CURSOR: char = '‸';

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    // ───────────── Fixture ─────────────

    struct Fixture {
        state: Rc<WindowState>,
        editor: Rc<Editor>,
        dir: PathBuf,
    }

    fn write_files(dir: &Path, files: &[(&str, &str)]) {
        for (file, text) in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    /// A window on `dir` (the workspace root) showing `open`.
    fn fixture_in(dir: &Path, open: &str, vim: bool) -> Fixture {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_cursor_blink(false);
            settings.set_gtk_enable_animations(false);
        }
        let mut config = Config::default();
        config.build.on_save = false;
        config.build.on_agent_turn_end = false;
        config.editor.vim = vim;
        config.spell.word_lists = Vec::new();
        config.spell.enabled = false;
        // Never a real agent: no adapter can be found here.
        config.agent.node = "/nonexistent/lemma-test/node".into();
        config.agent.claude = "/nonexistent/lemma-test/claude".into();
        config.agent.adapter_dir = dir.join(".no-adapter");
        let app = common::application();
        let ws = Workspace::new(ProjectRoot::new(dir).unwrap());
        let state = WindowState::new(&app, Rc::new(config), None, ws, true);
        lemma_app::app::set_accels(&app, &state.config.keys);
        state.window.set_default_size(900, 700);
        state.pdf_pane.set_visible(false);
        if let Some(agent) = state.agent_controller() {
            agent.set_scenario(Some(dir.join("no-such-scenario.json")));
        }
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        let editor = block_on(state.open_file(&dir.join(open))).expect("open");
        common::pump_until(TIMEOUT, || editor.view().is_focus());
        let f = Fixture {
            state,
            editor,
            dir: dir.to_path_buf(),
        };
        f.settle();
        f
    }

    fn fixture(name: &str, files: &[(&str, &str)], open: &str, vim: bool) -> Fixture {
        let dir = common::temp_dir(name);
        write_files(&dir, files);
        fixture_in(&dir, open, vim)
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.state.window.destroy();
            common::pump_for(Duration::from_millis(20));
        }
    }

    impl Fixture {
        fn open(&self, rel: &str) -> Rc<Editor> {
            let editor = block_on(self.state.open_file(&self.dir.join(rel))).expect("open");
            common::pump_until(TIMEOUT, || editor.view().is_focus());
            self.settle();
            editor
        }

        /// Waits until the project feed has nothing left to do.
        fn settle(&self) {
            completion::refresh_project(&self.state);
            common::pump_until(TIMEOUT, || !completion::project_busy(&self.state));
        }

        /// Replaces `editor`'s text with `marked` (without the [`CURSOR`] mark) and puts the cursor
        /// at the mark. Not `set_text`: Vim's insert mode keeps a user action open.
        fn set(&self, editor: &Editor, marked: &str) {
            lemma_app::editor::snippets::end_snippet_sessions(editor.view());
            let at = marked.find(CURSOR).expect("a cursor mark");
            let cursor = i32::try_from(marked[..at].chars().count()).unwrap();
            let text = marked.replace(CURSOR, "");
            let buffer = editor.buffer();
            let (mut start, mut end) = buffer.bounds();
            buffer.delete(&mut start, &mut end);
            buffer.insert(&mut start, &text);
            buffer.place_cursor(&buffer.iter_at_offset(cursor));
            common::pump_for(Duration::from_millis(5));
        }

        /// One key press as GTK delivers it: the key layer, then Vim, then the text view's
        /// insertion (a Tab nobody consumed indents by two spaces, as the view does).
        fn press(&self, editor: &Editor, keyval: gdk::Key, state: gdk::ModifierType) {
            let display = WidgetExt::display(&self.state.window);
            let key = display
                .map_keyval(keyval)
                .and_then(|keys| keys.into_iter().min_by_key(gdk::KeymapKey::level));
            let state = match &key {
                Some(k) if k.level() > 0 => state | gdk::ModifierType::SHIFT_MASK,
                _ => state,
            };
            let event = KeyEvent {
                keyval,
                keycode: key.map_or(0, |k| k.keycode()),
                state,
                vim: editor.vim().is_some(),
            };
            let layer = keys::dispatch(editor.view(), &event);
            if layer == glib::Propagation::Proceed && !editor.vim_blocks_key(keyval, state) {
                let consumed = editor
                    .vim()
                    .is_some_and(|im| common::feed_vim_key(&im, editor.view(), keyval, state));
                let modified =
                    state.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
                if !consumed && !modified {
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

        fn type_text(&self, editor: &Editor, text: &str) {
            for c in text.chars() {
                let key = match c {
                    '\t' => gdk::Key::Tab,
                    '\n' => gdk::Key::Return,
                    '\x1b' => gdk::Key::Escape,
                    c => broadway_input::keyval(c),
                };
                self.press(editor, key, gdk::ModifierType::empty());
            }
        }

        fn labels(&self, editor: &Editor) -> Vec<String> {
            completion::items_at_cursor(&self.state, editor)
                .into_iter()
                .map(|i| i.label)
                .collect()
        }

        fn accept(&self, editor: &Editor, label: &str) {
            let item = completion::items_at_cursor(&self.state, editor)
                .into_iter()
                .find(|i| i.label == label)
                .unwrap_or_else(|| {
                    panic!("no proposal {label:?}; proposals {:?}", self.labels(editor))
                });
            completion::accept(&self.state, editor, &item);
            common::pump_for(Duration::from_millis(5));
        }

        fn cursor_offset(&self, editor: &Editor) -> i32 {
            let buffer = editor.buffer();
            buffer.iter_at_mark(&buffer.get_insert()).offset()
        }
    }

    // ───────────── E2-1: `:AgentStop!` behind the panel's back ─────────────

    /// `:AgentStop!` must stop the agent as the panel's "Stop Agent (Free Memory)" does: showing the
    /// pane again must not start it.
    fn regress2_agentstop_bang_keeps_the_agent_stopped() {
        let f = fixture(
            "agentstop",
            &[("main.tex", "line 0\nline 1\n")],
            "main.tex",
            true,
        );
        let agent = f.state.agent_controller().expect("an agent").clone();
        let commands: Rc<RefCell<Vec<PanelCommand>>> = Rc::default();
        let log = commands.clone();
        // Every command is handled here, so no agent process is ever started.
        panel::set_command_hook(
            &f.state,
            Some(Box::new(move |command: &PanelCommand| {
                log.borrow_mut().push(command.clone());
                true
            })),
        );
        f.state.agent.split.set_show_sidebar(true);
        common::pump_for(Duration::from_millis(30));
        agent.set_state(AgentState::Idle);
        common::pump_for(Duration::from_millis(30));
        // Back to the editor, in normal mode, and stop the agent process.
        f.state.agent.split.set_show_sidebar(false);
        f.editor.view().grab_focus();
        common::pump_for(Duration::from_millis(30));
        for key in [":", "A", "g", "e", "n", "t", "S", "t", "o", "p", "!"] {
            let c = key.chars().next().unwrap();
            f.press(
                &f.editor,
                broadway_input::keyval(c),
                gdk::ModifierType::empty(),
            );
        }
        f.press(&f.editor, gdk::Key::Return, gdk::ModifierType::empty());
        common::pump_until(TIMEOUT, || agent.state() == AgentState::Stopped);
        commands.borrow_mut().clear();
        // The user looks at the transcript: hide and show the pane.
        f.state.agent.split.set_show_sidebar(true);
        common::pump_for(Duration::from_millis(50));
        let seen = commands.borrow().clone();
        let card = panel::get(&f.state).and_then(|p| p.setup());
        panel::set_command_hook(&f.state, None);
        assert!(
            !seen.contains(&PanelCommand::Start),
            "showing the pane after :AgentStop! started the agent again: commands {seen:?}, card \
             {card:?}"
        );
    }

    // ───────────── E2-3: LaTeX autosnippets in other files ─────────────

    fn regress2_no_latex_autosnippets_in_other_files() {
        let f = fixture(
            "non-latex",
            &[
                (
                    "main.tex",
                    "\\documentclass{article}\n\\begin{document}\nText.\n\\end{document}\n",
                ),
                ("NOTES.md", "# Notes\n\n"),
                ("latexmkrc", "# rc\n\n"),
            ],
            "main.tex",
            false,
        );
        let notes = f.open("NOTES.md");
        f.set(&notes, "# Notes\n\n‸");
        f.type_text(&notes, "Run mkdir build first.");
        let rc = f.open("latexmkrc");
        f.set(&rc, "# rc\n‸\n");
        f.type_text(&rc, "$a ff");
        let (notes_text, rc_text) = (notes.document().text(), rc.document().text());
        assert!(
            notes_text.contains("Run mkdir build first.") && rc_text.contains("$a ff"),
            "LaTeX autosnippets changed typed text in non-LaTeX files: NOTES.md {notes_text:?}, \
             latexmkrc {rc_text:?}"
        );
    }

    // ───────────── E2-4: `\begin{` accepted inside a same-name environment ─────────────

    fn regress2_begin_accept_closes_nested_and_commented() {
        let f = fixture(
            "begin-nested",
            &[(
                "main.tex",
                "\\documentclass{article}\n\\begin{document}\nText.\n\\end{document}\n",
            )],
            "main.tex",
            false,
        );
        // Inside an itemize: a new nested itemize.
        f.set(
            &f.editor,
            "\\documentclass{article}\n\\begin{document}\n\\begin{itemize}\n  \\item a\n  \
             \\begin{it‸\n  \\item b\n\\end{itemize}\n\\end{document}\n",
        );
        f.accept(&f.editor, "itemize");
        let nested = f.editor.document().text();
        // A commented-out `\end{center}` further down.
        f.set(
            &f.editor,
            "\\documentclass{article}\n\\begin{document}\n\\begin{cen‸\n\nText.\n% old: \
             \\end{center}\n\\end{document}\n",
        );
        f.accept(&f.editor, "center");
        let commented = f.editor.document().text();
        let uncommented_ends = |text: &str, env: &str| {
            text.lines()
                .map(|l| l.split('%').next().unwrap_or(""))
                .map(|l| l.matches(&format!("\\end{{{env}}}")).count())
                .sum::<usize>()
        };
        let begins = |text: &str, env: &str| text.matches(&format!("\\begin{{{env}}}")).count();
        let mut failures = Vec::new();
        if begins(&nested, "itemize") != uncommented_ends(&nested, "itemize") {
            failures.push(format!("nested itemize left unbalanced: {nested:?}"));
        }
        if begins(&commented, "center") != uncommented_ends(&commented, "center") {
            failures.push(format!(
                "a commented \\end{{center}} counted as closing: {commented:?}"
            ));
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    // ───────────── E2-8: CRLF documents ─────────────

    fn regress2_crlf_environment_expansion_keeps_crlf() {
        let text = "\\documentclass{article}\r\n\\begin{document}\r\nText.\r\n\\end{document}\r\n";
        let f = fixture("crlf", &[("main.tex", text)], "main.tex", false);
        f.set(
            &f.editor,
            "\\documentclass{article}\r\n\\begin{document}\r\n\\begin{al‸\r\n\\end{document}\r\n",
        );
        f.accept(&f.editor, "align");
        let result = f.editor.document().text();
        assert!(result.contains("\\begin{align}"), "{result:?}");
        let bare_lf = result
            .char_indices()
            .filter(|&(i, c)| c == '\n' && (i == 0 || result.as_bytes()[i - 1] != b'\r'))
            .count();
        assert_eq!(
            bare_lf, 0,
            "LF-only line breaks in a CRLF document: {result:?}"
        );
    }

    // ───────────── E2-9: Tab step-out ─────────────

    fn regress2_tab_step_out_skips_opening_and_escaped_dollars() {
        use lemma_app::editor::snippets::step_out_chars;
        let mut failures = Vec::new();
        // An escaped `\$` or `\}` is no closing delimiter: the `}` at the end is.
        if step_out_chars(r"50\$ off}") != Some(9) {
            failures.push(format!(
                r"step_out_chars('50\$ off}}') = {:?}, expected Some(9)",
                step_out_chars(r"50\$ off}")
            ));
        }
        if step_out_chars(r"a\} b}") != Some(6) {
            failures.push(format!(
                r"step_out_chars('a\}} b}}') = {:?}, expected Some(6)",
                step_out_chars(r"a\} b}")
            ));
        }
        // In text before an inline formula, Tab must not jump past its opening `$` into it.
        let doc =
            "\\documentclass{article}\n\\begin{document}\n‸$f$ is injective\n\\end{document}\n";
        let f = fixture(
            "step-out",
            &[("main.tex", &doc.replace('‸', ""))],
            "main.tex",
            false,
        );
        f.set(&f.editor, doc);
        let line_start = f.cursor_offset(&f.editor);
        f.press(&f.editor, gdk::Key::Tab, gdk::ModifierType::empty());
        let line = f
            .editor
            .document()
            .text()
            .lines()
            .nth(2)
            .unwrap()
            .to_owned();
        let col = f.cursor_offset(&f.editor) - line_start;
        if line == "$f$ is injective" && col == 1 {
            failures.push(format!(
                "Tab before `$f$` in text moved the cursor into the formula (line {line:?}, column \
                 {col})"
            ));
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    // ───────────── E2-12: siblings that share an included file ─────────────

    fn regress2_sibling_sharing_macros_is_not_promoted() {
        let f = fixture(
            "sibling",
            &[
                (
                    "paper.tex",
                    "\\documentclass{article}\n\\input{macros}\n\\begin{document}\n\
                     \\section{Intro}\\label{p:intro}\nText.\n\\end{document}\n",
                ),
                ("macros.tex", "\\newcommand{\\R}{\\mathbb{R}}\n"),
                (
                    "talk.tex",
                    "% Slides for the paper.\n\\documentclass{beamer}\n\\input{macros}\n\
                     \\newcommand{\\N}{N}\n\\begin{document}\n\\begin{frame}\\label{talk:only}\
                     \\end{frame}\n\\end{document}\n",
                ),
            ],
            "paper.tex",
            false,
        );
        f.settle();
        let files: Vec<String> = f
            .state
            .workspace
            .index
            .borrow()
            .files
            .keys()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        f.set(
            &f.editor,
            "\\documentclass{article}\n\\input{macros}\n\\begin{document}\n\
             \\section{Intro}\\label{p:intro}\nSee \\ref{‸}.\n\\end{document}\n",
        );
        let refs = f.labels(&f.editor);
        let n_defined = completion::macro_defined(&f.state, "N");
        assert!(
            !files.iter().any(|f| f == "talk.tex")
                && !refs.iter().any(|l| l == "talk:only")
                && !n_defined,
            "an unrelated sibling that inputs the same macros file joined the project: index files \
             {files:?}, \\ref{{ proposals {refs:?}, \\N defined {n_defined}"
        );
    }

    // ───────────── E2-13: closed tabs stay in the index ─────────────

    fn regress2_closed_tab_leaves_the_index() {
        let dir = common::temp_dir("stale-index");
        write_files(
            &dir,
            &[
                (
                    "a/paperA.tex",
                    "\\documentclass{article}\n\\newcommand{\\N}{\\mathbb{N}}\n\\begin{document}\n\
                     \\section{A}\\label{a:secret}\n\\end{document}\n",
                ),
                (
                    "b/paperB.tex",
                    "\\documentclass{article}\n\\begin{document}\n\\section{B}\\label{b:own}\n\
                     Text.\n\\end{document}\n",
                ),
            ],
        );
        let f = fixture_in(&dir, "a/paperA.tex", false);
        let a = f.editor.clone();
        let b = f.open("b/paperB.tex");
        f.state.close_editor(&a, true);
        common::pump_until(TIMEOUT, || f.state.editors().len() == 1);
        drop(a);
        f.settle();
        f.set(
            &b,
            "\\documentclass{article}\n\\begin{document}\n\\section{B}\\label{b:own}\n\
             See \\ref{‸}.\n\\end{document}\n",
        );
        let refs = f.labels(&b);
        let n_defined = completion::macro_defined(&f.state, "N");
        let files: Vec<String> = f
            .state
            .workspace
            .index
            .borrow()
            .files
            .keys()
            .map(|p| p.display().to_string())
            .collect();
        assert!(
            !refs.iter().any(|l| l == "a:secret") && !n_defined,
            "a closed document of another project still feeds completion: \\ref{{ in paperB \
             {refs:?}, \\N defined {n_defined}, index files {files:?}"
        );
    }

    // ───────────── E2-14: re-index jobs out of order ─────────────

    fn regress2_reindex_never_merges_an_older_result_last() {
        // A block that takes the structure pass a long time (unclosed `\label{` arguments).
        let slow: String = "\\label{x \n".repeat(6000);
        let text = format!(
            "\\documentclass{{article}}\n\\begin{{document}}\n\\section{{S}}\\label{{stale:one}}\n\
             {slow}\\end{{document}}\n"
        );
        // How long one pass takes here.
        let started = Instant::now();
        let _ = lemma_syntax::index_file(&text);
        let pass = started.elapsed();
        println!("  one structure pass over the slow block: {pass:?}");
        let f = fixture("reindex-race", &[("main.tex", &text)], "main.tex", false);
        let buffer = f.editor.buffer();
        let fast = "\\documentclass{article}\n\\begin{document}\n\\section{S}\nText.\n\
                    \\end{document}\n";
        let replace_all = |text: &str| {
            let (mut start, mut end) = buffer.bounds();
            buffer.delete(&mut start, &mut end);
            buffer.insert(&mut start, text);
        };
        let wait_idle = || {
            let deadline = Instant::now() + Duration::from_secs(120);
            common::pump_until(Duration::from_secs(121), || {
                !completion::project_busy(&f.state) || Instant::now() > deadline
            });
            common::pump_for(Duration::from_millis(20));
        };
        let main = f.dir.join("main.tex");
        let indexed_stale = || {
            f.state
                .workspace
                .index
                .borrow()
                .files
                .iter()
                .filter(|(p, _)| **p == main)
                .any(|(_, file)| file.labels.iter().any(|l| l.name == "stale:one"))
        };
        assert!(indexed_stale(), "control: the label is indexed at first");
        // Control: the same final edit once the feed is idle drops the label.
        replace_all(fast);
        wait_idle();
        assert!(
            !indexed_stale(),
            "control: an edit after an idle feed is indexed"
        );
        replace_all(&text);
        wait_idle();
        assert!(indexed_stale(), "control: the slow text is indexed again");
        // A few small edits, each after a pause longer than the re-index delay (300 ms): their jobs
        // run at the same time when one pass takes longer than the pause.
        for _ in 0..3 {
            let mut end = buffer.end_iter();
            buffer.insert(&mut end, "%");
            common::pump_for(Duration::from_millis(350));
        }
        // Then the slow block and the label go away.
        replace_all(fast);
        wait_idle();
        assert!(
            !f.editor.document().text().contains("stale:one"),
            "the text no longer has the label"
        );
        assert!(
            !indexed_stale(),
            "an older re-index result was merged after the newest: the index still has stale:one"
        );
    }

    // ───────────── E2-16 / E2-17 / E2-18: snippet sessions on real keys ─────────────

    fn regress2_nested_and_replacement_snippets_on_real_keys() {
        broadway_input::run_child(REAL_CHILD, 7);
    }

    /// Line 2 is text.
    const DOC: &str = "\\documentclass{article}\n\\begin{document}\nText: \n\n\\end{document}\n";
    const TEXT_LINE: i32 = 2;

    /// Real key events; each key waits until the key layer has seen it.
    struct Real {
        browser: Browser,
        seen: Rc<std::cell::Cell<u64>>,
    }

    impl Real {
        fn new(f: &Fixture) -> Self {
            let seen: Rc<std::cell::Cell<u64>> = Rc::default();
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

        fn key(&mut self, f: &Fixture, key: gdk::Key, mods: i32) {
            let before = self.seen.get();
            self.browser.key(key, mods);
            let deadline = Instant::now() + TIMEOUT;
            while self.seen.get() <= before {
                assert!(Instant::now() < deadline, "the key never arrived");
                common::pump_for(Duration::from_millis(2));
            }
            common::pump_for(Duration::from_millis(5));
            let _ = f;
        }

        fn text(&mut self, f: &Fixture, text: &str) {
            for c in text.chars() {
                match c {
                    '\t' => self.key(f, gdk::Key::Tab, 0),
                    '\n' => self.key(f, gdk::Key::Return, 0),
                    c => {
                        let mods = if c.is_uppercase() {
                            broadway_input::SHIFT
                        } else {
                            0
                        };
                        self.key(f, broadway_input::keyval(c), mods);
                    }
                }
            }
        }

        /// `text` in the buffer, typing from the end of `line` (plain editing).
        fn start(&mut self, f: &Fixture, text: &str, line: i32) {
            self.key(f, gdk::Key::Escape, 0);
            let buffer = f.editor.buffer();
            lemma_app::editor::snippets::end_snippet_sessions(f.editor.view());
            buffer.set_text(text);
            let mut iter = buffer.iter_at_line(line).unwrap();
            if !iter.ends_line() {
                iter.forward_to_line_end();
            }
            buffer.place_cursor(&iter);
            common::pump_for(Duration::from_millis(5));
        }
    }

    fn line_of(f: &Fixture, line: i32) -> String {
        f.editor
            .document()
            .text()
            .split('\n')
            .nth(usize::try_from(line).unwrap())
            .unwrap_or_default()
            .to_owned()
    }

    pub(super) fn real_nested_snippets_child() {
        let f = fixture("real-nested", &[("main.tex", DOC)], "main.tex", false);
        let mut typist = Real::new(&f);
        let mut failures = Vec::new();
        let mut case =
            |typist: &mut Real, name: &str, keys: &[&str], check: &dyn Fn(&str) -> bool| {
                typist.start(&f, DOC, TEXT_LINE);
                for part in keys {
                    typist.text(&f, part);
                    println!(
                        "  {name}: after {part:?}: {:?} (snippet active {})",
                        line_of(&f, TEXT_LINE),
                        completion::snippet_active(&f.state, &f.editor)
                    );
                }
                let line = line_of(&f, TEXT_LINE);
                if !check(&line) {
                    failures.push(format!("{name}: {line:?}"));
                }
            };
        // E2-16: an inner \frac in the numerator, then the outer denominator.
        case(
            &mut typist,
            "E2-16 ff in ff, then the outer denominator",
            &["$ff", "ff", "1", "\t", "2", "\t", "3"],
            &|line| line.contains("\\frac{\\frac{1}{2}}{3}"),
        );
        // E2-17: one more Tab after the nested snippet is done must not select the formula.
        case(
            &mut typist,
            "E2-17 extra Tab after ff in mk",
            &["mk", "ff", "1", "\t", "2", "\t", "\t", " after"],
            &|line| line.contains("$\\frac{1}{2}$") && line.contains("after"),
        );
        // E2-18: a replacement autosnippet inside a stop keeps the session.
        case(
            &mut typist,
            "E2-18 -> inside the numerator, Tab to the denominator",
            &["$ff", "a -> b", "\t", "c"],
            &|line| line.contains("\\frac{a \\to b}{c}"),
        );
        assert!(failures.is_empty(), "{failures:#?}");
    }
}

mod autosnippets {
    //! Autosnippets through typed characters (ARCHITECTURE §5 "Snippets").
    //!
    //! - **Real input** (`typed_characters_on_real_key_events`): a private Broadway daemon and a
    //!   child process (see `broadway_input`); every key takes GDK's real path through the key
    //!   layer, Vim and the text view's input method. It covers the whole fire/no-fire table
    //!   (below) in plain editing and in Vim insert mode, pastes, undo and redo, IM preedit,
    //!   `if_undefined` bodies, an agent edit during an active snippet, and
    //!   `typing.autosnippets = false`.
    //! - **In process**: the same table through `keys::dispatch` and the text view's insertion, as
    //!   in M1 (fast, and a check that `dispatch` agrees with real input), and edits that are not
    //!   typing.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_autosnippets`.

    use super::{broadway_input, common};

    use adw::prelude::*;
    use broadway_input::{Browser, CONTROL};
    use gtk::gdk;
    use lemma_agent::EditorRequest;
    use lemma_app::editor::keys::{self, KeyEvent};
    use lemma_app::editor::{Editor, VimMode, completion};
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::Config;
    use lemma_core::ProjectRoot;
    use std::future::Future;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Duration;

    pub const REAL_CHILD: &str = "real_input_typed_characters";

    pub const TESTS: &[common::Test] = &[
        (
            "typed_characters_on_real_key_events",
            typed_characters_on_real_key_events,
        ),
        (
            "fire_table_through_the_key_layer_plain",
            fire_table_in_process_plain,
        ),
        (
            "fire_table_through_the_key_layer_vim_insert",
            fire_table_in_process_vim,
        ),
        (
            "paste_undo_and_agent_edits_never_type",
            non_typing_edits_in_process,
        ),
        ("snippet_sets_reload_live", snippet_sets_reload_live),
    ];

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn block_on<F: Future>(f: F) -> F::Output {
        glib::MainContext::default().block_on(f)
    }

    // ───────────── Fixture ─────────────

    /// Lines: 2 text, 3 a comment, 5 display math, 7 an empty text line (two spaces).
    const DOC: &str = "\\documentclass{article}\n\\begin{document}\nText: \n% note: \n\\[\n  \n\\]\n  \n\\end{document}\n";
    const TEXT_LINE: i32 = 2;
    const COMMENT_LINE: i32 = 3;
    const MATH_LINE: i32 = 5;
    const BLANK_LINE: i32 = 7;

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
        // No personal word lists in tests; spell checking (WP2.9b) is not under test here.
        config.spell.word_lists = Vec::new();
        config.spell.enabled = false;
        // Never a real agent.
        config.agent.node = "/nonexistent/lemma-test/node".into();
        config.agent.claude = "/nonexistent/lemma-test/claude".into();
        config
    }

    fn fixture(name: &str, text: &str, vim: bool) -> Fixture {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_cursor_blink(false);
            settings.set_gtk_enable_animations(false);
        }
        let dir = common::temp_dir(name);
        std::fs::write(dir.join("main.tex"), text).unwrap();
        let mut config = config(vim);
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
        // The view is the window's focus widget. (Not `has_focus`: on the shared Broadway display
        // another test process's window may be the active one.)
        common::pump_until(TIMEOUT, || editor.view().is_focus());
        let f = Fixture { state, editor, dir };
        f.settle_index();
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

        fn line(&self, line: i32) -> String {
            self.text()
                .split('\n')
                .nth(usize::try_from(line).unwrap())
                .unwrap_or_default()
                .to_owned()
        }

        fn mode(&self) -> Option<VimMode> {
            self.editor.vim_status().map(|s| s.mode)
        }

        /// Re-indexes the project and waits for the feed.
        fn settle_index(&self) {
            completion::refresh_project(&self.state);
            common::pump_until(TIMEOUT, || !completion::project_busy(&self.state));
        }

        /// Puts `text` in the buffer with the cursor at the end of `line`.
        fn set(&self, text: &str, line: i32) {
            let buffer = self.buffer();
            buffer.set_text(text);
            let mut iter = buffer.iter_at_line(line).expect("the line exists");
            if !iter.ends_line() {
                iter.forward_to_line_end();
            }
            buffer.place_cursor(&iter);
            common::pump_for(Duration::from_millis(5));
        }

        fn wait(&self, what: &str, mut done: impl FnMut() -> bool) {
            let deadline = std::time::Instant::now() + TIMEOUT;
            while !done() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}; text {:?}",
                    self.text()
                );
                common::pump_for(Duration::from_millis(5));
            }
        }
    }

    // ───────────── The fire / no-fire table ─────────────

    /// One row: on `line`, type `typed`, then the line reads `expected`.
    struct Row {
        line: i32,
        typed: &'static str,
        expected: &'static str,
    }

    const fn row(line: i32, typed: &'static str, expected: &'static str) -> Row {
        Row {
            line,
            typed,
            expected,
        }
    }

    const ROWS: &[Row] = &[
        // `xff` ✗, `x ff` ✓, `)ff` ✓.
        row(MATH_LINE, "xff", "  xff"),
        row(MATH_LINE, "x ff", "  x \\frac{}{}"),
        row(MATH_LINE, ")ff", "  )\\frac{}{}"),
        // `xtd` ✓ (in-word).
        row(MATH_LINE, "xtd", "  x^{}"),
        // `\sum` ✗: never right after `\`.
        row(MATH_LINE, "\\sum", "  \\sum"),
        // `\mathbb` typed letter by letter: `bb` never fires (after `h`).
        row(MATH_LINE, "\\mathbb", "  \\mathbb"),
        // `a__` ✓.
        row(MATH_LINE, "a__", "  a_{}"),
        // `mk` in a comment ✗, in math ✗ (text only), in text ✓.
        row(COMMENT_LINE, " mk", "% note:  mk"),
        row(MATH_LINE, "mk", "  mk"),
        row(TEXT_LINE, "mk", "Text: $$"),
        // `ff` in text ✗.
        row(TEXT_LINE, "ff", "Text: ff"),
        // More of the defaults: in-word arrows and relations, sets with `if_undefined`, delimiters.
        row(MATH_LINE, "a->", "  a\\to"),
        row(MATH_LINE, "x<=", "  x\\leq"),
        row(MATH_LINE, "x NN", "  x \\mathbb{N}"),
        row(MATH_LINE, "lr(", "  \\left(  \\right)"),
    ];

    /// The manual rows: `thm` with only spaces before it expands on Tab; `x thm` does not.
    const THM_EXPANDED: &str = "  \\begin{theorem}\n    \n  \\end{theorem}";

    /// Something that types: real key events or the in-process emulation.
    trait Typist {
        /// Presses `key` with GDK modifiers `state`.
        fn key(&mut self, f: &Fixture, key: gdk::Key, state: gdk::ModifierType);

        /// Types `text` (`\t` = Tab, `\n` = Return).
        fn text(&mut self, f: &Fixture, text: &str) {
            for c in text.chars() {
                let key = match c {
                    '\t' => gdk::Key::Tab,
                    '\n' => gdk::Key::Return,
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

        /// Puts `text` in the buffer and starts typing at the end of `line` (in Vim: `A`).
        fn start(&mut self, f: &Fixture, text: &str, line: i32) {
            if f.editor.vim().is_some() {
                if f.mode() != Some(VimMode::Normal) {
                    self.escape(f);
                }
                f.set(text, line);
                self.key(f, gdk::Key::A, gdk::ModifierType::SHIFT_MASK);
                f.wait("insert mode", || f.mode() == Some(VimMode::Insert));
            } else {
                self.escape(f);
                f.set(text, line);
            }
        }
    }

    /// Real key events through the private Broadway daemon. Each key waits until the editor's key
    /// layer has seen it (a probe handler counts them), so the text is checked after the key took
    /// effect.
    struct Real {
        browser: Browser,
        seen: Rc<std::cell::Cell<u64>>,
    }

    impl Real {
        fn new(f: &Fixture) -> Self {
            let seen: Rc<std::cell::Cell<u64>> = Rc::default();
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
                mods |= broadway_input::SHIFT;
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

    /// What GTK does with a key, emulated: the key layer, then Vim, then the text view's insertion
    /// (a Tab the layer lets through indents by two spaces, as the view does).
    struct Emulated;

    impl Typist for Emulated {
        fn key(&mut self, f: &Fixture, keyval: gdk::Key, state: gdk::ModifierType) {
            let display = WidgetExt::display(&f.state.window);
            let keycode = display
                .map_keyval(keyval)
                .and_then(|keys| keys.into_iter().min_by_key(gdk::KeymapKey::level))
                .map_or(0, |k| k.keycode());
            let event = KeyEvent {
                keyval,
                keycode,
                state,
                vim: f.editor.vim().is_some(),
            };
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
                    let text = match keyval {
                        gdk::Key::Return => Some("\n".to_owned()),
                        gdk::Key::Tab => Some("  ".to_owned()),
                        k => k.to_unicode().filter(|c| !c.is_control()).map(String::from),
                    };
                    if let Some(text) = text {
                        f.buffer().insert_interactive_at_cursor(&text, true);
                    }
                }
            }
            common::pump_for(Duration::from_millis(2));
        }
    }

    /// Runs the table with `typist`; `label` names the mode in failures.
    fn fire_table(f: &Fixture, typist: &mut dyn Typist, label: &str) {
        for row in ROWS {
            typist.start(f, DOC, row.line);
            typist.text(f, row.typed);
            assert_eq!(
                f.line(row.line),
                row.expected,
                "{label}: typing {:?}",
                row.typed
            );
        }
        // The cursor waits in the first stop.
        typist.start(f, DOC, MATH_LINE);
        typist.text(f, "x ffa");
        assert_eq!(f.line(MATH_LINE), "  x \\frac{a}{}", "{label}: first stop");
        // `mk` leaves the cursor between the dollars.
        typist.start(f, DOC, TEXT_LINE);
        typist.text(f, "mkx");
        assert_eq!(f.line(TEXT_LINE), "Text: $x$", "{label}: mk");
        // `thm` with only spaces before it: Tab expands the manual snippet.
        typist.start(f, DOC, BLANK_LINE);
        typist.text(f, "thm\t");
        assert!(
            f.text().contains(THM_EXPANDED),
            "{label}: thm + Tab at the line start: {:?}",
            f.text()
        );
        // `x thm`: no line-begin match, Tab indents.
        typist.start(f, DOC, TEXT_LINE);
        typist.text(f, "x thm\t");
        assert!(
            f.line(TEXT_LINE).starts_with("Text: x thm") && !f.text().contains("\\begin{theorem}"),
            "{label}: x thm + Tab: {:?}",
            f.text()
        );
        typist.escape(f);
    }

    // ───────────── Real input ─────────────

    fn typed_characters_on_real_key_events() {
        broadway_input::run_child(REAL_CHILD, 1);
    }

    /// The child: everything on real key events, plain and in Vim insert mode.
    pub fn real_child() {
        let f = fixture("real", DOC, false);
        let mut typist = Real::new(&f);
        for vim in [false, true] {
            f.state.set_vim_enabled(vim);
            common::pump_for(Duration::from_millis(30));
            let label = if vim { "vim insert" } else { "plain" };
            fire_table(&f, &mut typist, label);
            undo_gives_back_the_trigger(&f, &mut typist, vim);
            paste_never_expands(&f, &mut typist, vim);
            agent_edit_during_a_snippet(&f, &mut typist);
            if_undefined_bodies(&f, &mut typist);
            typist.escape(&f);
        }
        f.state.set_vim_enabled(false);
        preedit_never_expands(&f, &mut typist);
        switched_off(&f, &mut typist);
    }

    /// One undo after an expansion gives the literal trigger back (Ctrl+Z, or `u` after `<Esc>`);
    /// redo brings the expansion back.
    fn undo_gives_back_the_trigger(f: &Fixture, typist: &mut dyn Typist, vim: bool) {
        typist.start(f, DOC, MATH_LINE);
        typist.text(f, "x ff");
        assert_eq!(f.line(MATH_LINE), "  x \\frac{}{}");
        if vim {
            typist.escape(f);
            typist.text(f, "u");
        } else {
            typist.key(
                f,
                broadway_input::keyval('z'),
                gdk::ModifierType::CONTROL_MASK,
            );
        }
        f.wait("the undo", || f.line(MATH_LINE) != "  x \\frac{}{}");
        assert_eq!(f.line(MATH_LINE), "  x ff", "undo gives back the trigger");
        if vim {
            typist.key(
                f,
                broadway_input::keyval('r'),
                gdk::ModifierType::CONTROL_MASK,
            );
        } else {
            typist.key(
                f,
                broadway_input::keyval('Z'),
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK,
            );
        }
        f.wait("the redo", || f.line(MATH_LINE) == "  x \\frac{}{}");
    }

    /// A paste of `ff` in math is not typing.
    fn paste_never_expands(f: &Fixture, typist: &mut dyn Typist, vim: bool) {
        if vim {
            // Yank `ff` and put it after `x `.
            let doc = DOC.replace("\\[\n  \n", "\\[\n  ff x \n");
            typist.start(f, &doc, MATH_LINE);
            typist.escape(f);
            let start = f.buffer().iter_at_line_offset(MATH_LINE, 2).unwrap();
            f.buffer().place_cursor(&start);
            typist.text(f, "y2l$p");
            f.wait("the put", || f.line(MATH_LINE) == "  ff x ff");
        } else {
            f.editor.view().clipboard().set_text("ff");
            common::pump_for(Duration::from_millis(20));
            typist.start(f, DOC, MATH_LINE);
            typist.text(f, "x ");
            typist.key(
                f,
                broadway_input::keyval('v'),
                gdk::ModifierType::CONTROL_MASK,
            );
            f.wait("the paste", || f.line(MATH_LINE) == "  x ff");
        }
        common::pump_for(Duration::from_millis(30));
        assert!(
            !f.text().contains("\\frac"),
            "a paste expanded: {:?}",
            f.text()
        );
    }

    /// An agent edit while a snippet is active ends the session first; nothing breaks.
    fn agent_edit_during_a_snippet(f: &Fixture, typist: &mut dyn Typist) {
        typist.start(f, DOC, MATH_LINE);
        typist.text(f, "x ff");
        assert!(completion::snippet_active(&f.state, &f.editor));
        let reply = block_on(lemma_app::agent_edits::apply(
            &f.state.workspace,
            7,
            EditorRequest::Edit {
                path: f.dir.join("main.tex"),
                old_string: "Text: ".into(),
                new_string: "Changed text: ".into(),
                replace_all: false,
            },
        ));
        assert!(!reply.is_error, "{reply:?}");
        common::pump_for(Duration::from_millis(30));
        assert!(
            !completion::snippet_active(&f.state, &f.editor),
            "the agent edit ended the session"
        );
        assert_eq!(f.line(TEXT_LINE), "Changed text: ");
        // Typing goes on where the cursor is; Tab no longer jumps between stops but steps out.
        typist.text(f, "a\tb");
        assert_eq!(f.line(MATH_LINE), "  x \\frac{a}b{}");
    }

    /// `hom` uses the project's `\Hom` when it is defined, else `\operatorname{Hom}`.
    fn if_undefined_bodies(f: &Fixture, typist: &mut dyn Typist) {
        typist.start(f, DOC, MATH_LINE);
        f.settle_index();
        assert!(!completion::macro_defined(&f.state, "Hom"));
        typist.text(f, "x hom");
        assert_eq!(f.line(MATH_LINE), "  x \\operatorname{Hom}");
        let defined = DOC.replace(
            "\\begin{document}",
            "\\DeclareMathOperator{\\Hom}{Hom}\n\\begin{document}",
        );
        typist.start(f, &defined, MATH_LINE + 1);
        f.settle_index();
        assert!(completion::macro_defined(&f.state, "Hom"));
        typist.text(f, "x hom");
        assert_eq!(f.line(MATH_LINE + 1), "  x \\Hom");
    }

    /// A key that completes an IM compose sequence (dead key + `f`) is not a typed `f`.
    fn preedit_never_expands(f: &Fixture, typist: &mut dyn Typist) {
        typist.start(f, DOC, MATH_LINE);
        typist.text(f, "x f");
        typist.key(f, gdk::Key::dead_acute, gdk::ModifierType::empty());
        typist.text(f, "f");
        common::pump_for(Duration::from_millis(30));
        assert!(
            !f.line(MATH_LINE).contains("\\frac"),
            "a compose sequence expanded: {:?}",
            f.line(MATH_LINE)
        );
        typist.escape(f);
    }

    /// `typing.autosnippets = false` switches them off (read at use time: a reload applies at once).
    fn switched_off(f: &Fixture, typist: &mut dyn Typist) {
        let mut config = (*f.state.config.get()).clone();
        config.typing.autosnippets = false;
        f.state.set_config(Rc::new(config.clone()));
        typist.start(f, DOC, MATH_LINE);
        typist.text(f, "x ff");
        assert_eq!(f.line(MATH_LINE), "  x ff");
        config.typing.autosnippets = true;
        f.state.set_config(Rc::new(config));
        typist.text(f, " ff");
        assert_eq!(f.line(MATH_LINE), "  x ff \\frac{}{}");
        typist.escape(f);
    }

    // ───────────── In process ─────────────

    fn fire_table_in_process_plain() {
        let f = fixture("table-plain", DOC, false);
        fire_table(&f, &mut Emulated, "plain (dispatch)");
    }

    fn fire_table_in_process_vim() {
        let f = fixture("table-vim", DOC, true);
        fire_table(&f, &mut Emulated, "vim insert (dispatch)");
    }

    /// Edits that are not key presses of a character never expand: text inserted in one go (a
    /// paste, a drop), single characters inserted without a key press, undo/redo, agent edits.
    fn non_typing_edits_in_process() {
        let f = fixture("non-typing", DOC, false);
        let mut typist = Emulated;
        typist.start(&f, DOC, MATH_LINE);
        typist.text(&f, "x ");
        f.buffer().insert_interactive_at_cursor("ff", true);
        common::pump_for(Duration::from_millis(10));
        assert_eq!(f.line(MATH_LINE), "  x ff");
        f.buffer().insert_interactive_at_cursor(" f", true);
        f.buffer().insert_interactive_at_cursor("f", true);
        common::pump_for(Duration::from_millis(10));
        assert_eq!(f.line(MATH_LINE), "  x ff ff");
        f.buffer().undo();
        f.buffer().redo();
        common::pump_for(Duration::from_millis(10));
        assert!(!f.text().contains("\\frac"), "{:?}", f.text());
        let reply = block_on(lemma_app::agent_edits::apply(
            &f.state.workspace,
            3,
            EditorRequest::Edit {
                path: f.dir.join("main.tex"),
                old_string: "  x ff ff\n".into(),
                new_string: "  x ff ff ff\n".into(),
                replace_all: false,
            },
        ));
        assert!(!reply.is_error, "{reply:?}");
        common::pump_for(Duration::from_millis(10));
        assert!(!f.text().contains("\\frac"), "{:?}", f.text());
        // Typing still works afterwards.
        typist.start(&f, DOC, MATH_LINE);
        typist.text(&f, "x ff");
        assert_eq!(f.line(MATH_LINE), "  x \\frac{}{}");
    }

    /// A reloaded `snippets.toml` applies to the next typed character.
    fn snippet_sets_reload_live() {
        let f = fixture("reload", DOC, false);
        let user = lemma_snippets::SnippetSet::from_toml(
            "[[snippet]]\ntrigger = 'ff'\nbody = '\\dfrac{$1}{$2}'\nauto = true\ncontext = 'math'\n",
        )
        .unwrap();
        f.state
            .set_snippets(Rc::new(lemma_snippets::SnippetSet::merged(
                lemma_snippets::SnippetSet::defaults(),
                user,
            )));
        let mut typist = Emulated;
        typist.start(&f, DOC, MATH_LINE);
        typist.text(&f, "x ff");
        assert_eq!(f.line(MATH_LINE), "  x \\dfrac{}{}");
    }
}
