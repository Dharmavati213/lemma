//! Environment tools (M5 WP5.3, from M4): live rename, Change Environment, Toggle Star and
//! Delete Environment. No Vim bindings.
//!
//! - **Live rename:** editing the name in `\begin{…}` or `\end{…}` renames its partner, in the
//!   same undo step. The partner is found with the M3 pairs code ([`pairs::pair_at`]: the
//!   environment cache, never a scan of the document per keystroke) **before** the first edit
//!   of the name, while both names still match; from then on the two names are a *link* whose
//!   ranges follow every edit, until an edit lands outside the name (or is not the user's:
//!   undo, agent, review, reload). The partner is renamed when the user action ends (GTK groups
//!   that edit with the typing; Vim's insert mode keeps its action open, so there it happens
//!   from an idle inside the action). A name with braces, a backslash, `%`, `#`, `$` or white
//!   space is not copied and ends the link; an empty one is (the user is typing a new name).
//! - **Change Environment…** (`win.change-environment`, Ctrl+Shift+E, palette): a popover at
//!   the innermost environment around the cursor ([`pairs::enclosing_env`]) asks for the new
//!   name and renames both ends.
//! - **Toggle Star** (`win.toggle-environment-star`, Ctrl+* = Ctrl+Shift+8 on US layouts):
//!   `align` ↔ `align*` at both ends.
//! - **Delete Environment** (`win.delete-environment`, palette): removes `\begin{…}` (with its
//!   arguments when they are alone on the line) and `\end{…}`, keeps the body and dedents it by
//!   the body's extra indentation.
//!
//! Every command is one undo step (`Document::apply_edits`, origin `User`). The text
//! transformations are pure functions ([`rename_edits`], [`toggle_star`], [`delete_edits`],
//! [`name_problem`]) with table tests; `tests/gtk_envtools.rs` drives the actions, the popover,
//! live rename and undo in a window.
//!
//! Hooks: [`install`] once per window (actions, accelerators, descriptions); [`attach`] /
//! [`detach`] per editor tab (live rename; after `pairs::attach`). Test API: [`linked`],
//! [`prompt_entry`], [`change_environment_in`], [`toggle_star_in`], [`delete_environment_in`].

use super::Editor;
use super::pairs::{self, EnvSpan, MathKind, PairKind, Partner, Side};
use crate::app::{self, ShortcutGroup};
use crate::document::{Document, ObserverId};
use crate::window::WindowState;
use adw::prelude::*;
use gtk::gdk;
use lemma_core::{Origin, TextEdit};
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashSet};
use std::ops::Range;
use std::rc::{Rc, Weak};

/// The tag applied over both `\begin{…}` and `\end{…}` names during live rename.
pub const LINK_TAG: &str = "lemma-env-link";

/// Display-math bracket target (`\[…\]`) offered by Change Environment.
pub const DISPLAY_BRACKETS: &str = "\\[…\\]";

/// Common LaTeX environments suggested in the Change / Wrap Environment prompt.
const COMMON_ENVS: &[&str] = &[
    "equation",
    "equation*",
    "align",
    "align*",
    "gather",
    "gather*",
    "multline*",
    "aligned",
    "cases",
    "pmatrix",
    "bmatrix",
    "tikzcd",
    "theorem",
    "lemma",
    "proposition",
    "corollary",
    "definition",
    "remark",
    "example",
    "proof",
    "itemize",
    "enumerate",
    "figure",
    "table",
    "tabular",
    "frame",
];

/// Theorem-like environments prioritized together in Change Environment.
const THEOREM_FAMILY: &[&str] = &[
    "theorem",
    "lemma",
    "proposition",
    "corollary",
    "definition",
    "remark",
    "example",
    "conjecture",
    "claim",
    "proof",
];

/// Display math environments prioritized together in Change Environment.
const DISPLAY_MATH_FAMILY: &[&str] = &[
    "equation",
    "equation*",
    "align",
    "align*",
    "gather",
    "gather*",
    "multline*",
    "multline",
    "flalign*",
    "flalign",
    "alignat*",
    "alignat",
];

/// Additional display math base names recognized for family detection.
const DISPLAY_MATH_EXTRA_BASES: &[&str] = &[
    "xalignat",
    "xxalignat",
    "eqnarray",
    "split",
    "dmath",
    "dgroup",
    "empheq",
    "IEEEeqnarray",
];

/// Matrix and inner-math environments prioritized together in Change Environment.
const MATRIX_FAMILY: &[&str] = &[
    "pmatrix",
    "bmatrix",
    "Bmatrix",
    "vmatrix",
    "Vmatrix",
    "matrix",
    "smallmatrix",
    "cases",
    "aligned",
    "array",
    "tikzcd",
];

/// Additional matrix/diagram base names recognized for family detection.
const MATRIX_EXTRA_BASES: &[&str] = &["dcases", "rcases", "drcases", "alignedat", "gathered", "cd"];

/// List environments prioritized together in Change Environment.
const LIST_FAMILY: &[&str] = &["itemize", "enumerate", "description"];

/// The actions (without `win.`), their labels and default accelerators.
const ACTIONS: &[(&str, &str, &[&str])] = &[
    (
        "change-environment",
        "Change Environment…",
        &["<Control><Shift>e"],
    ),
    (
        "wrap-environment",
        "Wrap in Environment…",
        &["<Control><Alt>e"],
    ),
    (
        "toggle-environment-star",
        "Toggle Environment Star",
        &["<Control>asterisk"],
    ),
    ("delete-environment", "Delete Environment", &[]),
];

const NO_ENV: &str = "Put the cursor inside an environment";

// ───────────── Pure text functions ─────────────

/// The byte range of the name inside a `\begin{name}` or `\end{name}` delimiter's text.
pub fn name_range(token: &str) -> Option<Range<usize>> {
    let open = token.find('{')? + 1;
    let close = token.rfind('}')?;
    (open <= close).then_some(open..close)
}

/// Why `name` cannot be an environment name (`None`: it can): empty, or with braces, a
/// backslash, `%`, `#` or white space.
pub fn name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("Type an environment name")
    } else if name
        .chars()
        .any(|c| matches!(c, '{' | '}' | '\\' | '%' | '#' | '$') || c.is_whitespace())
    {
        Some("An environment name cannot contain braces, \\, %, #, $ or spaces")
    } else {
        None
    }
}

/// The name with its star toggled: `align` → `align*`, `align*` → `align`.
pub fn toggle_star(name: &str) -> String {
    match name.strip_suffix('*') {
        Some(plain) => plain.to_owned(),
        None => format!("{name}*"),
    }
}

/// True when `name` refers to `\[…\]` display math brackets in Change Environment.
fn is_display_bracket_target(name: &str) -> bool {
    matches!(name, "\\[" | "\\[\\]" | "\\[…\\]" | "\\[...\\]")
}

/// Validation for Change Environment (accepts `\[…\]` in addition to regular environment names).
fn change_name_problem(name: &str) -> Option<&'static str> {
    if is_display_bracket_target(name) {
        None
    } else {
        name_problem(name)
    }
}

/// The edits that promote `\[…\]` (`begin` and `end` byte ranges) to `\begin{new}…\end{new}`
/// (descending).
pub fn bracket_to_env_edits(begin: &Range<usize>, end: &Range<usize>, new: &str) -> Vec<TextEdit> {
    vec![
        TextEdit {
            range: end.clone(),
            text: format!("\\end{{{new}}}"),
        },
        TextEdit {
            range: begin.clone(),
            text: format!("\\begin{{{new}}}"),
        },
    ]
}

/// The edits that convert `\begin{…}…\end{…}` (`span`) to `\[…\]` (descending).
pub fn env_to_bracket_edits(span: &EnvSpan) -> Vec<TextEdit> {
    vec![
        TextEdit {
            range: span.end.clone(),
            text: "\\]".to_owned(),
        },
        TextEdit {
            range: span.begin.clone(),
            text: "\\[".to_owned(),
        },
    ]
}

/// The edits that rename the environment `span` of `text` to `new` (descending).
pub fn rename_edits(text: &str, span: &EnvSpan, new: &str) -> Option<Vec<TextEdit>> {
    let at = |tok: &Range<usize>| -> Option<Range<usize>> {
        let r = name_range(text.get(tok.clone())?)?;
        Some(tok.start + r.start..tok.start + r.end)
    };
    let (begin, end) = (at(&span.begin)?, at(&span.end)?);
    Some(vec![
        TextEdit {
            range: end,
            text: new.to_owned(),
        },
        TextEdit {
            range: begin,
            text: new.to_owned(),
        },
    ])
}

/// The bounds of the line holding byte `at`: (start, end without the `\n`).
pub(crate) fn line_bounds(text: &str, at: usize) -> Range<usize> {
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let end = text[at..].find('\n').map_or(text.len(), |i| at + i);
    start..end
}

/// The leading white space of `line`.
pub(crate) fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// The length of the bracket and brace groups (`[pos]{cols}`) at the start of `s`, white space
/// between them included; `brackets_only` skips only `[…]` groups.
pub(crate) fn arguments_len(s: &str, brackets_only: bool) -> usize {
    let b = s.as_bytes();
    let mut end = 0;
    let mut i = 0;
    loop {
        while i < b.len() && matches!(b[i], b' ' | b'\t') {
            i += 1;
        }
        let close = match b.get(i) {
            Some(b'[') => b']',
            Some(b'{') if !brackets_only => b'}',
            _ => return end,
        };
        let open = b[i];
        let mut depth = 0i32;
        let mut j = i;
        let mut done = false;
        while j < b.len() {
            match b[j] {
                b'\\' => j += 1,
                b'\n' => break,
                c if c == open => depth += 1,
                c if c == close => {
                    depth -= 1;
                    if depth == 0 {
                        done = true;
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        if !done {
            return end;
        }
        i = j + 1;
        end = i;
    }
}

/// The edits that delete the environment `span` of `text` but keep its body (descending):
///
/// - `\begin{x}` alone on its line (with its arguments, white space and nothing else) goes
///   with its line; else the delimiter and its `[…]` arguments go (and the white space before
///   it when nothing follows it);
/// - `\end{x}` likewise;
/// - the lines in between lose the body's extra indentation: the least indentation beyond the
///   `\begin` line's of their non-blank lines.
pub fn delete_edits(text: &str, span: &EnvSpan) -> Vec<TextEdit> {
    let mut edits = Vec::new();
    // `\end`.
    let end_line = line_bounds(text, span.end.start);
    let before_end = &text[end_line.start..span.end.start];
    let after_end = &text[span.end.end..end_line.end];
    if before_end.trim().is_empty() && after_end.trim().is_empty() {
        edits.push(TextEdit::delete(whole_line(text, end_line.clone())));
    } else if after_end.trim().is_empty() {
        let from = end_line.start + before_end.trim_end().len();
        // A CRLF line keeps its `\r`.
        let to = end_line.end - usize::from(after_end.ends_with('\r'));
        edits.push(TextEdit::delete(from..to));
    } else {
        edits.push(TextEdit::delete(span.end.clone()));
    }
    // The body.
    let begin_line = line_bounds(text, span.begin.start);
    let mut dedents = Vec::new();
    if end_line.start > begin_line.end {
        let body = begin_line.end + 1..end_line.start;
        let base = indent_of(&text[begin_line.clone()]);
        let lines: Vec<(usize, &str)> = text[body.clone()]
            .split_inclusive('\n')
            .scan(body.start, |at, l| {
                let start = *at;
                *at += l.len();
                Some((start, l.trim_end_matches('\n')))
            })
            .collect();
        let extra = lines
            .iter()
            .filter(|(_, l)| !l.trim().is_empty())
            .map(|(_, l)| l.strip_prefix(base).map_or(0, |rest| indent_of(rest).len()))
            .min()
            .unwrap_or(0);
        if extra > 0 {
            for (start, l) in lines.iter().rev() {
                if !l.trim().is_empty() {
                    let from = start + base.len();
                    dedents.push(TextEdit::delete(from..from + extra));
                }
            }
        }
    }
    edits.extend(dedents);
    // `\begin`.
    let before_begin = &text[begin_line.start..span.begin.start];
    let rest = &text[span.begin.end..begin_line.end];
    let args = arguments_len(rest, false);
    if before_begin.trim().is_empty() && rest[args..].trim().is_empty() {
        edits.push(TextEdit::delete(whole_line(text, begin_line)));
    } else {
        let args = arguments_len(rest, true);
        let mut to = span.begin.end + args;
        let after = &text[to..begin_line.end];
        if before_begin.trim().is_empty() {
            to += after.len() - after.trim_start().len();
        }
        let from = if after.trim().is_empty() {
            begin_line.start + before_begin.trim_end().len()
        } else {
            span.begin.start
        };
        edits.push(TextEdit::delete(from..to));
    }
    // Overlapping edits (begin and end on one line) are merged.
    edits.sort_by_key(|e| std::cmp::Reverse(e.range.start));
    let mut out: Vec<TextEdit> = Vec::new();
    for e in edits {
        match out.last_mut() {
            Some(last) if e.range.end > last.range.start => {
                last.range = last.range.start.min(e.range.start)..last.range.end.max(e.range.end);
            }
            _ => out.push(e),
        }
    }
    out
}

/// A line's range with its `\n` (or, for the last line, the line break before it: `\r\n` in a
/// CRLF text, so no `\r` is left at the end).
fn whole_line(text: &str, line: Range<usize>) -> Range<usize> {
    if line.end < text.len() {
        line.start..line.end + 1
    } else if line.start > 0 {
        let crlf = text[..line.start - 1].ends_with('\r');
        line.start - 1 - usize::from(crlf)..line.end
    } else {
        line
    }
}

/// The edits that wrap `start..end` (or the cursor's line when empty) in `\begin{name}…\end{name}`
/// and the byte offset where the cursor should land afterwards.
pub fn wrap_edits(text: &str, start: usize, end: usize, name: &str) -> (Vec<TextEdit>, usize) {
    let first = line_bounds(text, start);
    let crlf = text[..first.end].ends_with('\r');
    let eol = if crlf { "\r\n" } else { "\n" };

    // Blank line with no selection: insert an empty environment and place the cursor inside.
    if start == end {
        let content_end = first.end - usize::from(crlf);
        let line = &text[first.start..content_end];
        let base = indent_of(line);
        let step = if base.starts_with('\t') { "\t" } else { "  " };
        if line.trim().is_empty() {
            let body_prefix = format!("{base}\\begin{{{name}}}{eol}{base}{step}");
            let cursor = first.start + body_prefix.len();
            let inserted = format!("{body_prefix}{eol}{base}\\end{{{name}}}");
            return (
                vec![TextEdit {
                    range: first.start..content_end,
                    text: inserted,
                }],
                cursor,
            );
        }
        let body_prefix = format!("{base}\\begin{{{name}}}{eol}{step}");
        let inserted = format!("{body_prefix}{line}{eol}{base}\\end{{{name}}}");
        let cursor = first.start + body_prefix.len() + line.len();
        return (
            vec![TextEdit {
                range: first.start..content_end,
                text: inserted,
            }],
            cursor,
        );
    }

    // Non-empty selection: check whether it spans whole lines (ignoring leading/trailing spaces).
    let mut adj_end = end;
    if adj_end > start && text.as_bytes()[adj_end - 1] == b'\n' {
        adj_end -= 1;
        if adj_end > start && text.as_bytes()[adj_end - 1] == b'\r' {
            adj_end -= 1;
        }
    }
    let last = line_bounds(text, adj_end);
    let last_crlf = text[..last.end].ends_with('\r');
    let last_content_end = last.end - usize::from(last_crlf);
    let before_sel = &text[first.start..start];
    let after_sel = &text[adj_end..last_content_end];

    if !before_sel.trim().is_empty() || !after_sel.trim().is_empty() {
        let base = indent_of(&text[first.start..first.end]);
        let step = if base.starts_with('\t') { "\t" } else { "  " };
        let selected = &text[start..end];
        let body_prefix = format!("\\begin{{{name}}}{eol}{base}{step}");
        let inserted = format!("{body_prefix}{selected}{eol}{base}\\end{{{name}}}");
        let cursor = start + body_prefix.len() + selected.len();
        return (
            vec![TextEdit {
                range: start..end,
                text: inserted,
            }],
            cursor,
        );
    }

    let block = &text[first.start..last_content_end];
    let base = block
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| indent_of(l.trim_end_matches('\r')))
        .min_by_key(|i| i.len())
        .unwrap_or("");
    let step = if base.starts_with('\t') { "\t" } else { "  " };
    let mut indented = String::with_capacity(block.len() + 64);
    indented.push_str(base);
    indented.push_str("\\begin{");
    indented.push_str(name);
    indented.push('}');
    indented.push_str(eol);
    let body_start = first.start + indented.len();
    for (i, raw_line) in block.split('\n').enumerate() {
        if i > 0 {
            indented.push_str(eol);
        }
        let line = raw_line.trim_end_matches('\r');
        if !line.trim().is_empty() {
            indented.push_str(step);
        }
        indented.push_str(line);
    }
    indented.push_str(eol);
    indented.push_str(base);
    indented.push_str("\\end{");
    indented.push_str(name);
    indented.push('}');
    (
        vec![TextEdit {
            range: first.start..last_content_end,
            text: indented,
        }],
        body_start,
    )
}

// ───────────── Commands ─────────────

/// Adds the actions, their default accelerators and their palette descriptions.
pub fn install(state: &Rc<WindowState>) {
    for &(name, label, _) in ACTIONS {
        let action = gio::SimpleAction::new(name, None);
        let weak = Rc::downgrade(state);
        let name = name.to_owned();
        action.connect_activate(move |_, _| {
            if let Some(state) = weak.upgrade() {
                run(&state, &name);
            }
        });
        state.window.add_action(&action);
        app::describe_action(
            &format!("win.{}", action.name()),
            label,
            ShortcutGroup::Editing,
            None,
        );
    }
    let accels: Vec<(String, &[&str])> = ACTIONS
        .iter()
        .filter(|(_, _, keys)| !keys.is_empty())
        .map(|&(name, _, keys)| (format!("win.{name}"), keys))
        .collect();
    let accels: Vec<(&str, &[&str])> = accels.iter().map(|(n, k)| (n.as_str(), *k)).collect();
    app::set_default_accels(state, &accels);
}

fn run(state: &Rc<WindowState>, action: &str) {
    let Some(editor) = state.active_editor() else {
        return;
    };
    let result = match action {
        "change-environment" => {
            open_prompt(state, &editor);
            Ok(())
        }
        "wrap-environment" => {
            open_wrap_prompt(state, &editor);
            Ok(())
        }
        "toggle-environment-star" => toggle_star_in(&editor),
        "delete-environment" => delete_environment_in(&editor),
        _ => Ok(()),
    };
    if let Err(message) = result {
        state.toast(&message);
    }
}

/// The innermost environment or `\[…\]` display-math block around the cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Env(EnvSpan),
    MathBracket {
        begin: Range<usize>,
        end: Range<usize>,
    },
}

/// The innermost environment around `editor`'s cursor.
fn current_env(editor: &Editor) -> Result<EnvSpan, String> {
    pairs::enclosing_env(editor, editor.cursor_offset()).ok_or_else(|| NO_ENV.to_owned())
}

/// The innermost environment or `\[…\]` display math block around `editor`'s cursor.
fn current_target(editor: &Editor) -> Result<Target, String> {
    let offset = editor.cursor_offset();
    let env = pairs::enclosing_env(editor, offset);
    let bracket = pairs::enclosing_math(editor, offset)
        .and_then(|m| (m.kind == MathKind::Bracket).then_some((m.open, m.close)));
    match (env, bracket) {
        (Some(e), Some((begin, end))) => {
            if begin.start > e.begin.start {
                Ok(Target::MathBracket { begin, end })
            } else {
                Ok(Target::Env(e))
            }
        }
        (Some(e), None) => Ok(Target::Env(e)),
        (None, Some((begin, end))) => Ok(Target::MathBracket { begin, end }),
        (None, None) => Err(NO_ENV.to_owned()),
    }
}

/// Applies `edits` to `editor`'s document as one undo step (live rename stays out of it).
fn apply(editor: &Editor, edits: &[TextEdit]) -> Result<(), String> {
    SUSPENDED.with(|s| s.set(s.get() + 1));
    let result = editor.document().apply_edits(edits, Origin::User);
    SUSPENDED.with(|s| s.set(s.get() - 1));
    result.map_err(|e| format!("Could not change the text: {e}"))
}

/// Renames the innermost environment (or converts `\[…\]`) around `editor`'s cursor to `new`.
pub fn change_environment_in(editor: &Editor, new: &str) -> Result<(), String> {
    if let Some(problem) = change_name_problem(new) {
        return Err(problem.to_owned());
    }
    let to_brackets = is_display_bracket_target(new);
    match current_target(editor)? {
        Target::Env(span) => {
            if to_brackets {
                let edits = env_to_bracket_edits(&span);
                return apply(editor, &edits);
            }
            if span.name == new {
                return Ok(());
            }
            let edits = editor
                .document()
                .with_text(|text| rename_edits(text, &span, new))
                .ok_or_else(|| NO_ENV.to_owned())?;
            apply(editor, &edits)
        }
        Target::MathBracket { begin, end } => {
            if to_brackets {
                return Ok(());
            }
            let edits = bracket_to_env_edits(&begin, &end, new);
            apply(editor, &edits)
        }
    }
}

/// `win.toggle-environment-star` in `editor`: toggles `*` on an environment, or promotes `\[…\]`
/// to `\begin{equation}…\end{equation}` in one undo step.
pub fn toggle_star_in(editor: &Editor) -> Result<(), String> {
    match current_target(editor)? {
        Target::Env(span) => {
            let new = toggle_star(&span.name);
            let edits = editor
                .document()
                .with_text(|text| rename_edits(text, &span, &new))
                .ok_or_else(|| NO_ENV.to_owned())?;
            apply(editor, &edits)
        }
        Target::MathBracket { begin, end } => {
            let edits = bracket_to_env_edits(&begin, &end, "equation");
            apply(editor, &edits)
        }
    }
}

/// `win.delete-environment` in `editor`.
pub fn delete_environment_in(editor: &Editor) -> Result<(), String> {
    let span = current_env(editor)?;
    let edits = editor
        .document()
        .with_text(|text| delete_edits(text, &span));
    apply(editor, &edits)
}

/// Wraps the current selection (or line) of `editor` in `\begin{name}…\end{name}`.
pub fn wrap_environment_in(editor: &Editor, name: &str) -> Result<(), String> {
    if !super::completion::is_latex(editor.document().path()) {
        return Err("Wrap in Environment works in LaTeX documents".into());
    }
    if let Some(problem) = name_problem(name) {
        return Err(problem.to_owned());
    }
    let doc = editor.document();
    let buffer = editor.buffer();
    let (start, end) = match buffer.selection_bounds() {
        Some((a, b)) => (doc.byte_offset(&a), doc.byte_offset(&b)),
        None => {
            let at = editor.cursor_offset();
            (at, at)
        }
    };
    let (edits, cursor) = doc.with_text(|text| wrap_edits(text, start, end, name));
    apply(editor, &edits)?;
    editor.place_cursor_at(cursor);
    LAST_WRAP_ENV.with_borrow_mut(|last| {
        last.clear();
        last.push_str(name);
    });
    Ok(())
}

// ───────────── The Change Environment popover ─────────────

/// The open Change Environment popover.
struct Prompt {
    editor: Weak<Editor>,
    popover: gtk::Popover,
    entry: gtk::Entry,
}

thread_local! {
    static PROMPT: RefCell<Option<Prompt>> = const { RefCell::new(None) };
    /// Non-zero while this module (or align, format) applies its own edits.
    static SUSPENDED: Cell<u32> = const { Cell::new(0) };
    /// Last environment name used by Wrap in Environment.
    static LAST_WRAP_ENV: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Runs `f` without live rename (for other modules' edits of environment names).
pub fn without_live_rename<R>(f: impl FnOnce() -> R) -> R {
    SUSPENDED.with(|s| s.set(s.get() + 1));
    let r = f();
    SUSPENDED.with(|s| s.set(s.get() - 1));
    r
}

/// The entry of the open Change Environment popover (tests).
pub fn prompt_entry() -> Option<gtk::Entry> {
    PROMPT.with_borrow(|p| p.as_ref().map(|p| p.entry.clone()))
}

fn close_prompt() {
    if let Some(p) = PROMPT.take() {
        p.popover.popdown();
        p.popover.unparent();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnvFamily {
    Theorem,
    DisplayMath,
    Matrix,
    List,
    Other,
}

fn classify_family(current: Option<&str>, project_theorems: &[String]) -> EnvFamily {
    let Some(cur) = current else {
        return EnvFamily::Other;
    };
    if is_display_bracket_target(cur) {
        return EnvFamily::DisplayMath;
    }
    let base = cur.trim_end_matches('*');
    if THEOREM_FAMILY.contains(&base)
        || project_theorems
            .iter()
            .any(|t| t.trim_end_matches('*') == base)
    {
        EnvFamily::Theorem
    } else if DISPLAY_MATH_FAMILY
        .iter()
        .any(|d| d.trim_end_matches('*') == base)
        || DISPLAY_MATH_EXTRA_BASES.contains(&base)
    {
        EnvFamily::DisplayMath
    } else if MATRIX_FAMILY
        .iter()
        .any(|m| m.trim_end_matches('*') == base)
        || MATRIX_EXTRA_BASES.contains(&base)
    {
        EnvFamily::Matrix
    } else if LIST_FAMILY.contains(&base) {
        EnvFamily::List
    } else {
        EnvFamily::Other
    }
}

/// Orders environment suggestions with the active environment's family first and the current
/// environment placed after its siblings so `Down` + `Enter` switches immediately.
fn order_suggestions(
    current: Option<&str>,
    allow_brackets: bool,
    project_theorems: &[String],
    project_extras: &[String],
) -> Vec<String> {
    let family = classify_family(current, project_theorems);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let push = |out: &mut Vec<String>, seen: &mut HashSet<String>, name: &str| {
        if seen.insert(name.to_owned()) {
            out.push(name.to_owned());
        }
    };
    let is_current = |name: &str| current == Some(name);

    match family {
        EnvFamily::Theorem => {
            for &name in THEOREM_FAMILY {
                if !is_current(name) {
                    push(&mut out, &mut seen, name);
                }
            }
            for name in project_theorems {
                if !is_current(name) && name_problem(name).is_none() {
                    push(&mut out, &mut seen, name);
                }
            }
            if let Some(cur) = current {
                push(&mut out, &mut seen, cur);
            }
        }
        EnvFamily::DisplayMath => {
            for &name in DISPLAY_MATH_FAMILY {
                if !is_current(name) {
                    push(&mut out, &mut seen, name);
                }
            }
            if allow_brackets && !is_current(DISPLAY_BRACKETS) {
                push(&mut out, &mut seen, DISPLAY_BRACKETS);
            }
            if let Some(cur) = current {
                push(&mut out, &mut seen, cur);
            }
        }
        EnvFamily::Matrix => {
            for &name in MATRIX_FAMILY {
                if !is_current(name) {
                    push(&mut out, &mut seen, name);
                }
            }
            if let Some(cur) = current {
                push(&mut out, &mut seen, cur);
            }
        }
        EnvFamily::List => {
            for &name in LIST_FAMILY {
                if !is_current(name) {
                    push(&mut out, &mut seen, name);
                }
            }
            if let Some(cur) = current {
                push(&mut out, &mut seen, cur);
            }
        }
        EnvFamily::Other => {}
    }

    for &name in COMMON_ENVS {
        if family == EnvFamily::Other && is_current(name) {
            continue;
        }
        push(&mut out, &mut seen, name);
    }
    if allow_brackets && !is_current(DISPLAY_BRACKETS) {
        push(&mut out, &mut seen, DISPLAY_BRACKETS);
    }
    if family == EnvFamily::Other
        && let Some(cur) = current
    {
        push(&mut out, &mut seen, cur);
    }

    let mut added_extras = 0usize;
    for name in project_theorems.iter().chain(project_extras.iter()) {
        if added_extras >= 64 {
            break;
        }
        if name != "document" && name_problem(name).is_none() && !seen.contains(name.as_str()) {
            push(&mut out, &mut seen, name);
            added_extras += 1;
        }
    }
    out
}

/// Curated common environments + project theorem/env names, ordered for the active family.
fn env_suggestions(
    state: &WindowState,
    current: Option<&str>,
    allow_brackets: bool,
) -> Vec<String> {
    let index = state.workspace.index.borrow();
    let project_theorems = index.theorem_names();
    let mut extras = BTreeSet::new();
    for file in index.files.values() {
        for m in &file.macros {
            if (m.is_env || m.is_theorem) && m.name != "document" && name_problem(&m.name).is_none()
            {
                extras.insert(m.name.clone());
            }
        }
        for env in &file.envs {
            if env.name != "document" && name_problem(&env.name).is_none() {
                extras.insert(env.name.clone());
            }
        }
    }
    let project_extras: Vec<String> = extras.into_iter().collect();
    order_suggestions(current, allow_brackets, &project_theorems, &project_extras)
}

fn set_validation_state(
    entry: &gtk::Entry,
    hint: &gtk::Label,
    default_hint: &str,
    problem: Option<&str>,
) {
    match problem {
        Some(msg) => {
            entry.add_css_class("error");
            hint.set_label(msg);
            hint.remove_css_class("dim-label");
            hint.add_css_class("error");
        }
        None => {
            entry.remove_css_class("error");
            hint.set_label(default_hint);
            hint.remove_css_class("error");
            hint.add_css_class("dim-label");
        }
    }
}

struct PromptSpec<'a> {
    title: &'a str,
    initial: &'a str,
    current: Option<&'a str>,
    allow_brackets: bool,
    placeholder: Option<&'a str>,
    accessible_label: &'a str,
    hint: &'a str,
    anchor: Range<usize>,
    anchor_at: usize,
    apply: fn(&Editor, &str) -> Result<(), String>,
}

fn show_prompt(state: &Rc<WindowState>, editor: &Rc<Editor>, spec: PromptSpec<'_>) {
    let heading = gtk::Label::builder()
        .label(spec.title)
        .xalign(0.0)
        .css_classes(["heading"])
        .build();
    let mut entry_builder = gtk::Entry::builder().text(spec.initial).width_chars(24);
    if let Some(placeholder) = spec.placeholder {
        entry_builder = entry_builder.placeholder_text(placeholder);
    }
    let entry = entry_builder.build();
    entry.update_property(&[gtk::accessible::Property::Label(spec.accessible_label)]);
    let default_hint = Rc::new(spec.hint.to_owned());
    let hint = gtk::Label::builder()
        .label(spec.hint)
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(32)
        .css_classes(["caption", "dim-label"])
        .build();

    let allow_brackets = spec.allow_brackets;
    let suggestions = env_suggestions(state, spec.current, allow_brackets);
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .activate_on_single_click(true)
        .css_classes(["navigation-sidebar"])
        .build();
    let rows: Rc<Vec<(String, gtk::ListBoxRow)>> = Rc::new(
        suggestions
            .into_iter()
            .map(|name| {
                let label = gtk::Label::builder()
                    .label(&name)
                    .xalign(0.0)
                    .css_classes(["monospace"])
                    .build();
                let row = gtk::ListBoxRow::builder()
                    .child(&label)
                    .activatable(true)
                    .selectable(true)
                    .build();
                list.append(&row);
                (name, row)
            })
            .collect(),
    );
    let scroller = gtk::ScrolledWindow::builder()
        .child(&list)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .propagate_natural_height(true)
        .max_content_height(140)
        .build();
    list.set_adjustment(Some(&scroller.vadjustment()));

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.append(&heading);
    content.append(&entry);
    content.append(&scroller);
    content.append(&hint);
    let popover = gtk::Popover::builder()
        .child(&content)
        .position(gtk::PositionType::Bottom)
        .autohide(true)
        .build();
    popover.add_css_class("lemma-change-env");
    let view = editor.view();
    view.adopt_popover(&popover);
    if let Some(rect) = editor.range_rect(spec.anchor, spec.anchor_at) {
        let x = rect.x().clamp(0, (view.width() - 1).max(0));
        let y = rect.y().clamp(0, (view.height() - 1).max(0));
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
            x,
            y,
            rect.width().max(1),
            rect.height().max(1),
        )));
    }

    let navigating = Rc::new(Cell::new(false));
    {
        let hint = hint.clone();
        let default_hint = default_hint.clone();
        let rows = rows.clone();
        let list = list.clone();
        let scroller = scroller.clone();
        let navigating = navigating.clone();
        entry.connect_changed(move |entry| {
            let text = entry.text();
            let trimmed = text.trim();
            let problem = if allow_brackets {
                change_name_problem(trimmed)
            } else {
                name_problem(trimmed)
            };
            set_validation_state(entry, &hint, &default_hint, problem);
            if navigating.get() {
                return;
            }
            let query = trimmed.to_ascii_lowercase();
            let mut any_visible = false;
            for (name, row) in rows.iter() {
                let visible = query.is_empty()
                    || name.to_ascii_lowercase().contains(&query)
                    || (name == DISPLAY_BRACKETS && query.starts_with("\\["));
                row.set_visible(visible);
                any_visible |= visible;
            }
            scroller.set_visible(any_visible);
            list.unselect_all();
        });
    }

    {
        let key = gtk::EventControllerKey::new();
        let entry_weak = entry.downgrade();
        let list_weak = list.downgrade();
        let rows = rows.clone();
        let navigating = navigating.clone();
        key.connect_key_pressed(move |_, keyval, _, _| {
            let delta = match keyval {
                gdk::Key::Down => 1isize,
                gdk::Key::Up => -1isize,
                gdk::Key::Escape => {
                    close_prompt();
                    return glib::Propagation::Stop;
                }
                _ => return glib::Propagation::Proceed,
            };
            let (Some(entry), Some(list)) = (entry_weak.upgrade(), list_weak.upgrade()) else {
                return glib::Propagation::Proceed;
            };
            let visible: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter_map(|(i, (_, row))| row.is_visible().then_some(i))
                .collect();
            if visible.is_empty() {
                return glib::Propagation::Stop;
            }
            let current = list
                .selected_row()
                .and_then(|sel| visible.iter().position(|&i| rows[i].1 == sel));
            let next_pos = match current {
                Some(pos) => {
                    let len = visible.len() as isize;
                    ((pos as isize + delta).rem_euclid(len)) as usize
                }
                None => {
                    if delta > 0 {
                        0
                    } else {
                        visible.len() - 1
                    }
                }
            };
            let (name, row) = &rows[visible[next_pos]];
            list.select_row(Some(row));
            navigating.set(true);
            entry.set_text(name);
            entry.set_position(-1);
            navigating.set(false);
            glib::Propagation::Stop
        });
        entry.add_controller(key);
    }

    let apply_fn = spec.apply;
    let submit = {
        let weak_state = Rc::downgrade(state);
        let weak_editor = Rc::downgrade(editor);
        let hint = hint.clone();
        let default_hint = default_hint.clone();
        Rc::new(move |entry: &gtk::Entry| {
            let (Some(state), Some(editor)) = (weak_state.upgrade(), weak_editor.upgrade()) else {
                return;
            };
            let name = entry.text();
            let trimmed = name.trim();
            let problem = if allow_brackets {
                change_name_problem(trimmed)
            } else {
                name_problem(trimmed)
            };
            if let Some(problem) = problem {
                set_validation_state(entry, &hint, &default_hint, Some(problem));
                entry.error_bell();
                return;
            }
            match apply_fn(&editor, trimmed) {
                Ok(()) => {
                    close_prompt();
                    editor.view().grab_focus();
                }
                Err(message) => {
                    set_validation_state(entry, &hint, &default_hint, Some(&message));
                    entry.error_bell();
                    state.toast(&message);
                }
            }
        })
    };
    {
        let submit = submit.clone();
        entry.connect_activate(move |entry| submit(entry));
    }
    {
        let entry_weak = entry.downgrade();
        let rows = rows.clone();
        let navigating = navigating.clone();
        let submit = submit.clone();
        list.connect_row_activated(move |_, activated| {
            let Some(entry) = entry_weak.upgrade() else {
                return;
            };
            let Some((name, _)) = rows.iter().find(|(_, row)| row == activated) else {
                return;
            };
            navigating.set(true);
            entry.set_text(name);
            navigating.set(false);
            submit(&entry);
        });
    }

    let weak_view = view.downgrade();
    popover.connect_closed(move |popover| {
        let popover = popover.clone();
        let weak_view = weak_view.clone();
        // Unparented after the close finishes; refocus the editor.
        glib::idle_add_local_once(move || {
            PROMPT.with_borrow_mut(|p| {
                if p.as_ref().is_some_and(|p| p.popover == popover) {
                    *p = None;
                }
            });
            if popover.parent().is_some() {
                popover.unparent();
            }
            if let Some(view) = weak_view.upgrade() {
                view.grab_focus();
            }
        });
    });
    PROMPT.set(Some(Prompt {
        editor: Rc::downgrade(editor),
        popover: popover.clone(),
        entry: entry.clone(),
    }));
    popover.popup();
    entry.grab_focus();
    entry.select_region(0, -1);
}

fn open_prompt(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    close_prompt();
    let target = match current_target(editor) {
        Ok(target) => target,
        Err(message) => {
            state.toast(&message);
            return;
        }
    };
    let (initial, anchor, anchor_at) = match &target {
        Target::Env(span) => (span.name.as_str(), span.begin.clone(), span.begin.start),
        Target::MathBracket { begin, .. } => (DISPLAY_BRACKETS, begin.clone(), begin.start),
    };
    show_prompt(
        state,
        editor,
        PromptSpec {
            title: "Change Environment",
            initial,
            current: Some(initial),
            allow_brackets: true,
            placeholder: None,
            accessible_label: "New environment name",
            hint: "Enter renames \\begin and \\end · Esc cancels",
            anchor,
            anchor_at,
            apply: change_environment_in,
        },
    );
}

fn open_wrap_prompt(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    close_prompt();
    if !super::completion::is_latex(editor.document().path()) {
        state.toast("Wrap in Environment works in LaTeX documents");
        return;
    }
    let at = editor.cursor_offset();
    let initial = LAST_WRAP_ENV.with_borrow(|last| {
        if last.is_empty() {
            "equation".to_owned()
        } else {
            last.clone()
        }
    });
    let hint = if editor
        .buffer()
        .selection_bounds()
        .is_some_and(|(a, b)| a != b)
    {
        "Enter wraps selection in \\begin and \\end · Esc cancels"
    } else {
        let doc = editor.document();
        let line = doc.line_index().line_of(at);
        if doc.line_text(line).is_some_and(|l| l.trim().is_empty()) {
            "Enter inserts empty environment · Esc cancels"
        } else {
            "Enter wraps current line in \\begin and \\end · Esc cancels"
        }
    };
    show_prompt(
        state,
        editor,
        PromptSpec {
            title: "Wrap in Environment",
            initial: &initial,
            current: None,
            allow_brackets: false,
            placeholder: Some("equation, align, itemize…"),
            accessible_label: "Environment name",
            hint,
            anchor: at..at,
            anchor_at: at,
            apply: wrap_environment_in,
        },
    );
}

// ───────────── Live rename ─────────────

/// Two environment names that follow each other (see the module docs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// The name being edited (document bytes).
    pub name: Range<usize>,
    /// The partner's name (document bytes).
    pub partner: Range<usize>,
    /// The partner has not been renamed after the latest edit yet.
    pub dirty: bool,
}

/// One editor's live rename.
struct Live {
    editor: Weak<Editor>,
    link: RefCell<Option<Link>>,
    /// While this module renames the partner.
    syncing: Cell<bool>,
    /// Between the buffer's outermost `begin-user-action` and `end-user-action`.
    in_action: Cell<bool>,
    /// Inside a `Document::apply_edits` (until the main loop's next iteration).
    applying: Cell<bool>,
    idle: RefCell<Option<glib::SourceId>>,
    /// Marks around the ranges currently carrying [`LINK_TAG`].
    highlight_marks: RefCell<Vec<(gtk::TextMark, gtk::TextMark)>>,
    highlight_idle: RefCell<Option<glib::SourceId>>,
    observers: RefCell<Vec<ObserverId>>,
    signals: RefCell<Vec<glib::SignalHandlerId>>,
}

thread_local! {
    static LIVE: RefCell<Vec<Rc<Live>>> = const { RefCell::new(Vec::new()) };
}

fn live_of(editor: &Editor) -> Option<Rc<Live>> {
    LIVE.with_borrow(|all| {
        all.iter()
            .find(|l| {
                l.editor
                    .upgrade()
                    .is_some_and(|e| std::ptr::eq(&*e, editor))
            })
            .cloned()
    })
}

/// The current link of `editor` (tests).
pub fn linked(editor: &Editor) -> Option<Link> {
    live_of(editor).and_then(|l| l.link.borrow().clone())
}

fn is_dark(buffer: &sourceview5::Buffer) -> bool {
    let background = buffer
        .style_scheme()
        .and_then(|s| s.style("text"))
        .filter(|s| s.is_background_set())
        .and_then(|s| s.background())
        .and_then(|c| gdk::RGBA::parse(c.as_str()).ok());
    match background {
        Some(c) => 0.2126 * c.red() + 0.7152 * c.green() + 0.0722 * c.blue() < 0.5,
        None => adw::StyleManager::default().is_dark(),
    }
}

fn style_link_tag(buffer: &sourceview5::Buffer, tag: &gtk::TextTag) {
    let accent = adw::StyleManager::default().accent_color_rgba();
    let alpha = if is_dark(buffer) { 0.18 } else { 0.14 };
    let tint = gdk::RGBA::new(accent.red(), accent.green(), accent.blue(), alpha);
    let underline = gdk::RGBA::new(accent.red(), accent.green(), accent.blue(), 0.75);
    tag.set_background_rgba(Some(&tint));
    tag.set_underline(pango::Underline::Single);
    tag.set_underline_rgba(Some(&underline));
}

fn link_tag(buffer: &sourceview5::Buffer) -> gtk::TextTag {
    let table = buffer.tag_table();
    table.lookup(LINK_TAG).unwrap_or_else(|| {
        let tag = gtk::TextTag::new(Some(LINK_TAG));
        table.add(&tag);
        style_link_tag(buffer, &tag);
        tag
    })
}

fn clear_link_highlight(live: &Live) {
    let marks = live.highlight_marks.take();
    if marks.is_empty() {
        return;
    }
    let Some(editor) = live.editor.upgrade() else {
        return;
    };
    let buffer = editor.buffer();
    let tag = buffer.tag_table().lookup(LINK_TAG);
    for (start, end) in marks {
        if !start.is_deleted()
            && !end.is_deleted()
            && let Some(tag) = &tag
        {
            let a = buffer.iter_at_mark(&start);
            let b = buffer.iter_at_mark(&end);
            buffer.remove_tag(tag, &a, &b);
        }
        for mark in [start, end] {
            if !mark.is_deleted() {
                buffer.delete_mark(&mark);
            }
        }
    }
}

fn update_link_highlight(live: &Live) {
    if let Some(id) = live.highlight_idle.take() {
        id.remove();
    }
    clear_link_highlight(live);
    let Some(link) = live.link.borrow().clone() else {
        return;
    };
    let Some(editor) = live.editor.upgrade() else {
        return;
    };
    let doc = editor.document();
    let buffer = editor.buffer();
    let tag = link_tag(buffer);
    let mut marks = Vec::with_capacity(2);
    for range in [link.name, link.partner] {
        if range.is_empty() {
            continue;
        }
        if let (Some(a), Some(b)) = (doc.iter_at_byte(range.start), doc.iter_at_byte(range.end)) {
            buffer.apply_tag(&tag, &a, &b);
            marks.push((
                buffer.create_mark(None, &a, true),
                buffer.create_mark(None, &b, false),
            ));
        }
    }
    live.highlight_marks.replace(marks);
}

fn queue_highlight(live: &Rc<Live>) {
    if live.highlight_idle.borrow().is_some() {
        return;
    }
    let weak = Rc::downgrade(live);
    let id = glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
        if let Some(live) = weak.upgrade() {
            live.highlight_idle.take();
            update_link_highlight(&live);
        }
        glib::ControlFlow::Break
    });
    live.highlight_idle.replace(Some(id));
}

/// Starts live rename in `editor` (LaTeX documents only).
pub fn attach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let doc = editor.document();
    if !super::completion::is_latex(doc.path()) {
        return;
    }
    let live = Rc::new(Live {
        editor: Rc::downgrade(editor),
        link: RefCell::new(None),
        syncing: Cell::new(false),
        in_action: Cell::new(false),
        applying: Cell::new(false),
        idle: RefCell::new(None),
        highlight_marks: RefCell::new(Vec::new()),
        highlight_idle: RefCell::new(None),
        observers: RefCell::new(Vec::new()),
        signals: RefCell::new(Vec::new()),
    });
    let weak = Rc::downgrade(&live);
    let before = doc.connect_edit(move |doc, edit, origin| {
        if let Some(live) = weak.upgrade() {
            before_edit(&live, doc, edit, origin);
        }
    });
    let weak = Rc::downgrade(&live);
    let after = doc.connect_changed(move |_, _, _| {
        if let Some(live) = weak.upgrade()
            && live.link.borrow().as_ref().is_some_and(|l| l.dirty)
            && !live.syncing.get()
        {
            queue_sync(&live);
        }
    });
    // Edits made through `apply_edits` (agent, review, snippets, other commands) are not typing.
    let weak = Rc::downgrade(&live);
    let apply = doc.connect_before_apply(move |_, _, _| {
        let Some(live) = weak.upgrade() else {
            return;
        };
        live.applying.set(true);
        let weak = Rc::downgrade(&live);
        glib::idle_add_local_full(glib::Priority::HIGH, move || {
            if let Some(live) = weak.upgrade() {
                live.applying.set(false);
            }
            glib::ControlFlow::Break
        });
    });
    live.observers.replace(vec![before, after, apply]);
    let buffer = editor.buffer();
    let weak = Rc::downgrade(&live);
    let begin = buffer.connect_begin_user_action(move |_| {
        if let Some(live) = weak.upgrade() {
            live.in_action.set(true);
        }
    });
    let weak = Rc::downgrade(&live);
    let end = buffer.connect_end_user_action(move |_| {
        if let Some(live) = weak.upgrade() {
            live.in_action.set(false);
            sync(&live);
            if live.highlight_idle.borrow().is_some() {
                update_link_highlight(&live);
            }
        }
    });
    let scheme = buffer.connect_style_scheme_notify(|buffer| {
        if let Some(tag) = buffer.tag_table().lookup(LINK_TAG) {
            style_link_tag(buffer, &tag);
        }
    });
    live.signals.replace(vec![begin, end, scheme]);
    LIVE.with_borrow_mut(|all| all.push(live));
}

/// Stops live rename in `editor` and closes its Change Environment popover.
pub fn detach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    if PROMPT.with_borrow(|p| {
        p.as_ref()
            .is_some_and(|p| p.editor.upgrade().is_none_or(|e| Rc::ptr_eq(&e, editor)))
    }) {
        close_prompt();
    }
    let Some(live) = live_of(editor) else {
        return;
    };
    LIVE.with_borrow_mut(|all| all.retain(|l| !Rc::ptr_eq(l, &live)));
    for id in live.observers.take() {
        editor.document().disconnect(id);
    }
    for id in live.signals.take() {
        editor.buffer().disconnect(id);
    }
    if let Some(id) = live.idle.take() {
        id.remove();
    }
    if let Some(id) = live.highlight_idle.take() {
        id.remove();
    }
    live.link.replace(None);
    clear_link_highlight(&live);
}

/// `inner` lies within `outer` (ends included).
fn within(inner: &Range<usize>, outer: &Range<usize>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

/// `r` after an edit of `edit.range` (before or after it, not overlapping it) to `len` bytes.
fn shift(r: &Range<usize>, edit: &Range<usize>, len: usize) -> Range<usize> {
    if r.start >= edit.end {
        r.start - edit.len() + len..r.end - edit.len() + len
    } else {
        r.clone()
    }
}

/// The document text of `range` when it lies on one line (no copy of the whole text).
fn line_slice(doc: &Document, range: &Range<usize>) -> Option<String> {
    let line = doc.line_index().line_of(range.start);
    let start = doc.line_index().line_start(line);
    let text = doc.line_text(line)?;
    text.get(range.start - start..range.end - start)
        .map(str::to_owned)
}

/// Before each change (pre-edit offsets): keeps the link in step, ends it, or starts one.
fn before_edit(live: &Rc<Live>, doc: &Document, edit: &TextEdit, origin: Origin) {
    let len = edit.text.len();
    if live.syncing.get() {
        if let Some(link) = live.link.borrow_mut().as_mut() {
            link.name = shift(&link.name, &edit.range, len);
            link.partner = edit.range.start..edit.range.start + len;
        }
        return;
    }
    // Typing: the user's edits inside a user action (GtkTextView wraps each one in one, Vim's
    // insert mode keeps one open), not made through `apply_edits`.
    let user = origin == Origin::User
        && SUSPENDED.with(Cell::get) == 0
        && live.in_action.get()
        && !live.applying.get();
    let safe = !edit
        .text
        .chars()
        .any(|c| matches!(c, '{' | '}' | '\\' | '%' | '#' | '$') || c.is_whitespace());
    let mut cleared = false;
    {
        let mut link = live.link.borrow_mut();
        if let Some(l) = link.as_mut() {
            if user && safe && within(&edit.range, &l.name) {
                l.name.end = l.name.end - edit.range.len() + len;
                l.partner = shift(&l.partner, &edit.range, len);
                l.dirty = true;
                drop(link);
                queue_highlight(live);
                return;
            }
            *link = None;
            cleared = true;
        }
    }
    if cleared {
        queue_highlight(live);
    }
    if !user || !safe {
        return;
    }
    let Some(editor) = live.editor.upgrade() else {
        return;
    };
    let Some(pair) = pairs::pair_at(&editor, edit.range.start, Side::On) else {
        return;
    };
    let Partner::Found(partner) = pair.partner else {
        return;
    };
    if pair.kind != PairKind::Env {
        return;
    }
    let (Some(token), Some(other)) = (line_slice(doc, &pair.token), line_slice(doc, &partner))
    else {
        return;
    };
    let (Some(name), Some(other_name)) = (name_range(&token), name_range(&other)) else {
        return;
    };
    let name = pair.token.start + name.start..pair.token.start + name.end;
    let other_name = partner.start + other_name.start..partner.start + other_name.end;
    if !within(&edit.range, &name) {
        return;
    }
    live.link.replace(Some(Link {
        name: name.start..name.end - edit.range.len() + len,
        partner: shift(&other_name, &edit.range, len),
        dirty: true,
    }));
    queue_highlight(live);
}

/// Renames the partner from an idle when the user action stays open (Vim's insert mode).
fn queue_sync(live: &Rc<Live>) {
    if live.idle.borrow().is_some() {
        return;
    }
    let weak = Rc::downgrade(live);
    let id = glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
        if let Some(live) = weak.upgrade() {
            live.idle.take();
            sync(&live);
        }
        glib::ControlFlow::Break
    });
    live.idle.replace(Some(id));
}

/// Gives the partner the edited name, if the link is dirty and the name is valid.
fn sync(live: &Rc<Live>) {
    if live.syncing.get() {
        return;
    }
    let Some(link) = live.link.borrow().clone().filter(|l| l.dirty) else {
        return;
    };
    let Some(editor) = live.editor.upgrade() else {
        return;
    };
    let doc = editor.document();
    let (Some(name), Some(partner)) = (line_slice(doc, &link.name), line_slice(doc, &link.partner))
    else {
        live.link.replace(None);
        update_link_highlight(live);
        return;
    };
    if let Some(l) = live.link.borrow_mut().as_mut() {
        l.dirty = false;
    }
    // An empty name is copied too (the user is typing a new one).
    if name == partner || (!name.is_empty() && name_problem(&name).is_some()) {
        update_link_highlight(live);
        return;
    }
    // The partner must still be a delimiter's name: `{` before it and `}` after it.
    let around = link
        .partner
        .start
        .checked_sub(1)
        .map(|s| s..link.partner.end + 1);
    let still = around
        .and_then(|r| line_slice(doc, &r))
        .is_some_and(|s| s.starts_with('{') && s.ends_with('}'));
    if !still {
        live.link.replace(None);
        update_link_highlight(live);
        return;
    }
    live.syncing.set(true);
    let result = doc.apply_edits(
        &[TextEdit {
            range: link.partner.clone(),
            text: name,
        }],
        Origin::User,
    );
    live.syncing.set(false);
    if result.is_err() {
        live.link.replace(None);
    }
    update_link_highlight(live);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, name: &str, nth: usize) -> EnvSpan {
        let begin_tok = format!("\\begin{{{name}}}");
        let end_tok = format!("\\end{{{name}}}");
        let b = text.match_indices(&begin_tok).nth(nth).unwrap().0;
        let e = text[b..].find(&end_tok).unwrap() + b;
        EnvSpan {
            name: name.to_owned(),
            begin: b..b + begin_tok.len(),
            end: e..e + end_tok.len(),
        }
    }

    fn apply_all(text: &str, edits: &[TextEdit]) -> String {
        assert!(
            edits.windows(2).all(|w| w[1].range.end <= w[0].range.start),
            "descending: {edits:?}"
        );
        let mut s = text.to_owned();
        for e in edits {
            s.replace_range(e.range.clone(), &e.text);
        }
        s
    }

    #[test]
    fn names() {
        assert_eq!(name_range("\\begin{align*}"), Some(7..13));
        assert_eq!(name_range("\\end{x}"), Some(5..6));
        assert_eq!(name_range("\\begin{}"), Some(7..7));
        assert_eq!(name_range("\\begin"), None);
        assert_eq!(toggle_star("align"), "align*");
        assert_eq!(toggle_star("align*"), "align");
        assert_eq!(toggle_star("equation"), "equation*");
        for (name, ok) in [
            ("align", true),
            ("my-env:2*", true),
            ("", false),
            ("a b", false),
            ("a}", false),
            ("a\\b", false),
            ("a%", false),
        ] {
            assert_eq!(name_problem(name).is_none(), ok, "{name:?}");
        }
    }

    #[test]
    fn rename_and_toggle_star_tables() {
        let cases: &[(&str, &str, &str, &str)] = &[
            (
                "\\begin{align}\n  a &= b\n\\end{align}\n",
                "align",
                "gather",
                "\\begin{gather}\n  a &= b\n\\end{gather}\n",
            ),
            (
                "x \\begin{equation} y \\end{equation} z",
                "equation",
                "equation*",
                "x \\begin{equation*} y \\end{equation*} z",
            ),
            (
                "\\begin{theorem}[Main]\\label{t}\nText.\n\\end{theorem}",
                "theorem",
                "lemma",
                "\\begin{lemma}[Main]\\label{t}\nText.\n\\end{lemma}",
            ),
        ];
        for &(text, name, new, want) in cases {
            let edits = rename_edits(text, &span(text, name, 0), new).unwrap();
            assert_eq!(apply_all(text, &edits), want);
        }
        let text = "\\begin{align*}\nx\n\\end{align*}";
        let s = span(text, "align*", 0);
        let edits = rename_edits(text, &s, &toggle_star(&s.name)).unwrap();
        assert_eq!(apply_all(text, &edits), "\\begin{align}\nx\n\\end{align}");
    }

    #[test]
    fn delete_tables() {
        let cases: &[(&str, &str, &str)] = &[
            // Alone on their lines: lines go, the body is dedented by its extra indentation.
            (
                "a\n\\begin{center}\n  Text\n    more\n\n  end\n\\end{center}\nb\n",
                "center",
                "a\nText\n  more\n\nend\nb\n",
            ),
            // Nested and indented: the base indentation stays.
            (
                "\\begin{document}\n  \\begin{proof}\n    Easy.\n  \\end{proof}\n\\end{document}\n",
                "proof",
                "\\begin{document}\n  Easy.\n\\end{document}\n",
            ),
            // Arguments alone on the `\begin` line go too.
            (
                "\\begin{minipage}[t]{0.5\\textwidth}\n  Body\n\\end{minipage}\n",
                "minipage",
                "Body\n",
            ),
            // Inline: only the delimiters (and `[…]` arguments) go.
            (
                "x \\begin{bfseries}[y] bold \\end{bfseries} z",
                "bfseries",
                "x  bold  z",
            ),
            // Text after `\begin` on its line stays; no dedent of a body that is not indented.
            (
                "\\begin{itemize} \\item a\n\\item b\n\\end{itemize}\n",
                "itemize",
                "\\item a\n\\item b\n",
            ),
            // `\end` after text: the white space before it goes.
            (
                "\\begin{equation}\n  x = 1 \\end{equation}\n",
                "equation",
                "  x = 1\n",
            ),
            // The last line of the text.
            ("\\begin{x}\nA\n\\end{x}", "x", "A"),
            // Tabs.
            ("\\begin{x}\n\tA\n\t\tB\n\\end{x}\n", "x", "A\n\tB\n"),
        ];
        for &(text, name, want) in cases {
            let edits = delete_edits(text, &span(text, name, 0));
            assert_eq!(apply_all(text, &edits), want, "{text:?}");
        }
    }

    /// CRLF texts keep a `\r\n` on every line: none becomes `\n`, and no `\r` is left over.
    #[test]
    fn delete_keeps_crlf_line_breaks() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "a\r\n\\begin{center}\r\n  Text\r\n\\end{center}\r\nb\r\n",
                "center",
                "a\r\nText\r\nb\r\n",
            ),
            // `\end` after text: its line keeps its `\r\n`.
            (
                "\\begin{equation}\r\n  x = 1 \\end{equation}\r\nb\r\n",
                "equation",
                "  x = 1\r\nb\r\n",
            ),
            // The last line: the `\r\n` before it goes, not just its `\n`.
            ("\\begin{x}\r\nA\r\n\\end{x}", "x", "A"),
        ];
        for &(text, name, want) in cases {
            let edits = delete_edits(text, &span(text, name, 0));
            assert_eq!(apply_all(text, &edits), want, "{text:?}");
        }
    }

    #[test]
    fn argument_lengths() {
        assert_eq!(arguments_len("[t]{0.5\\textwidth} x", false), 18);
        assert_eq!(arguments_len("[t]{0.5\\textwidth} x", true), 3);
        assert_eq!(arguments_len(" {a{b}c}", false), 8);
        assert_eq!(arguments_len("{unclosed", false), 0);
        assert_eq!(arguments_len("x", false), 0);
    }

    #[test]
    fn wrap_environment_tables() {
        // Blank indented line: inserts empty environment with cursor inside.
        let text = "  \n";
        let (edits, cursor) = wrap_edits(text, 2, 2, "equation");
        let out = apply_all(text, &edits);
        assert_eq!(out, "  \\begin{equation}\n    \n  \\end{equation}\n");
        assert_eq!(&out[cursor..cursor + 1], "\n");

        // Multi-line selection: indents body lines and preserves base indent.
        let text = "  a = 1\n  b = 2\n";
        let (edits, _) = wrap_edits(text, 0, text.len(), "align");
        assert_eq!(
            apply_all(text, &edits),
            "  \\begin{align}\n    a = 1\n    b = 2\n  \\end{align}\n"
        );

        // Single non-blank line with cursor (no selection).
        let text = "x + y\n";
        let (edits, _) = wrap_edits(text, 2, 2, "equation*");
        assert_eq!(
            apply_all(text, &edits),
            "\\begin{equation*}\n  x + y\n\\end{equation*}\n"
        );
    }

    #[test]
    fn bracket_conversion_edits() {
        let text = "\\[\n  a^2 + b^2 = c^2\n\\]\n";
        let open = 0..2;
        let close = text.find("\\]").unwrap()..text.find("\\]").unwrap() + 2;
        let promoted = apply_all(text, &bracket_to_env_edits(&open, &close, "equation"));
        assert_eq!(
            promoted,
            "\\begin{equation}\n  a^2 + b^2 = c^2\n\\end{equation}\n"
        );
        let back = apply_all(
            &promoted,
            &env_to_bracket_edits(&span(&promoted, "equation", 0)),
        );
        assert_eq!(back, text);
        assert!(change_name_problem("\\[").is_none());
        assert!(change_name_problem(DISPLAY_BRACKETS).is_none());
        assert!(change_name_problem("bad name").is_some());
    }

    #[test]
    fn family_aware_suggestions() {
        let proj_thms = vec!["mythm".to_owned(), "fact".to_owned()];
        // Theorem family: siblings + project `\newtheorem`s first, current env after siblings.
        let thm = order_suggestions(Some("theorem"), true, &proj_thms, &[]);
        assert_eq!(thm[0], "lemma");
        let mythm_pos = thm.iter().position(|s| s == "mythm").unwrap();
        let thm_pos = thm.iter().position(|s| s == "theorem").unwrap();
        let eq_pos = thm.iter().position(|s| s == "equation").unwrap();
        assert!(mythm_pos < thm_pos && thm_pos < eq_pos, "{thm:?}");

        // Display math: display math siblings + `\[…\]` first, current env after siblings.
        let math = order_suggestions(Some("equation"), true, &proj_thms, &[]);
        assert_eq!(math[0], "equation*");
        let brk_pos = math.iter().position(|s| s == DISPLAY_BRACKETS).unwrap();
        let cur_pos = math.iter().position(|s| s == "equation").unwrap();
        let item_pos = math.iter().position(|s| s == "itemize").unwrap();
        assert!(brk_pos < cur_pos && cur_pos < item_pos, "{math:?}");

        // Inside `\[…\]`: promotes immediately to `equation` on Down + Enter.
        let from_brk = order_suggestions(Some(DISPLAY_BRACKETS), true, &proj_thms, &[]);
        assert_eq!(from_brk[0], "equation");
        assert!(from_brk.iter().position(|s| s == DISPLAY_BRACKETS).unwrap() > 0);

        // Matrix family: matrix siblings first, current after.
        let mat = order_suggestions(Some("pmatrix"), true, &proj_thms, &[]);
        assert_eq!(mat[0], "bmatrix");
        assert!(
            mat.iter().position(|s| s == "tikzcd").unwrap()
                < mat.iter().position(|s| s == "pmatrix").unwrap()
        );

        // List family: list siblings first, current after.
        let list = order_suggestions(Some("itemize"), true, &proj_thms, &[]);
        assert_eq!(&list[..3], ["enumerate", "description", "itemize"]);
    }
}
