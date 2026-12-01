//! Editing commands: Toggle Comment, Bold, Italic and Emphasize.
//!
//! - **Toggle Comment** (`win.toggle-comment`, Ctrl+/, palette): comments out the lines of the
//!   selection, or the cursor's line, with `% ` after the indentation they share; when every
//!   one of them that is not blank is a comment already, it takes one `%` (and one space after
//!   it) from each instead. Blank lines are left alone, and `\%` (a percent sign) is not a
//!   comment. A selection that ends at the start of a line does not take that line. LaTeX
//!   documents, and `.bib` files when biber reads them ([`biber_reads_bibliographies`]): only
//!   biber skips a `%` line in a `.bib` file. BibTeX has no comments there: it still reads an
//!   entry whose lines start with `%` (it looks for the next `@` anywhere outside an entry),
//!   and a `%` line inside an entry is a syntax error that loses the fields after it. So in a
//!   project that BibTeX reads, or one whose bibliography program is unknown, Toggle Comment
//!   leaves a `.bib` file alone and says why.
//! - **Bold**, **Italic** and **Emphasize** (`win.bold` Ctrl+B, `win.italic` Ctrl+I,
//!   `win.emphasize` from the palette): wrap the selection in `\textbf{…}`, `\textit{…}` or
//!   `\emph{…}` (in math, Bold in `\mathbf{…}` and the other two in `\mathit{…}`), and the
//!   wrapped text stays selected; without a selection they insert the command with the cursor
//!   between its braces. When the selection is such a command already, or is the whole
//!   argument of one (an empty one around the cursor too), they remove the command instead, so
//!   a second press undoes the first. A selection with unmatched braces is refused, and so is
//!   one that ends in a comment or starts in one and leaves it (the `}` would be commented out,
//!   or the command would be), and one that starts right after a backslash or ends with one
//!   (the command or its `}` would be escaped). LaTeX documents only.
//!
//! Ctrl+B and Ctrl+I are Vim keys (page up, jump forward), so Bold and Italic are disabled while
//! Vim is on (they follow `win.toggle-vim`) and the keys reach Vim, as Ctrl+F does outside the
//! PDF (ARCHITECTURE §11); the palette shows them greyed out then. Ctrl+/ is no Vim key; it
//! takes GtkTextView's second Select All key (Ctrl+A stays) in the editor. In another text
//! field (the agent's prompt, a search or inline-edit entry) the keys stay the field's, so
//! Ctrl+/ selects its text there and no key edits the document out of sight.
//!
//! Every command works on the active editor and is one undo step (`Document::apply_edits`,
//! origin `User`). The text transformations are pure functions ([`comment_edits`],
//! [`style_edits`]) with table tests; `tests/gtk_envtools.rs` runs the actions in a window,
//! `tests/gtk_shell_m3.rs` presses their keys on real key events with Vim on and off, and in
//! the agent's prompt.
//!
//! Hooks: [`install`] once per window. Test API: [`toggle_comment_in`], [`style_in`].

use super::envtools::{indent_of, line_bounds};
use super::typing::Mode;
use super::{Editor, TexView, completion};
use crate::app::{self, ShortcutGroup};
use crate::document::Document;
use crate::window::WindowState;
use adw::prelude::*;
use lemma_core::{Origin, TextEdit};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The actions (without `win.`), their labels and default accelerators.
const ACTIONS: &[(&str, &str, &[&str])] = &[
    ("toggle-comment", "Toggle Comment", &["<Control>slash"]),
    ("bold", "Bold", &["<Control>b"]),
    ("italic", "Italic", &["<Control>i"]),
    ("emphasize", "Emphasize", &[]),
    ("monospace", "Monospace / Code", &["<Control><Alt>t"]),
    ("underline", "Underline", &["<Control><Alt>u"]),
    ("inline-math", "Inline Math", &["<Control><Shift>m"]),
    ("display-math", "Display Math", &["<Control><Alt>m"]),
    ("insert-fraction", "Insert Fraction", &["<Control><Alt>slash"]),
    ("smart-quotes", "LaTeX Quotes", &["<Control><Alt>apostrophe"]),
    (
        "duplicate-line",
        "Duplicate Line or Selection",
        &["<Control><Shift>d"],
    ),
    ("move-line-up", "Move Line Up", &["<Alt>Up"]),
    ("move-line-down", "Move Line Down", &["<Alt>Down"]),
];

/// The actions whose default keys are Vim keys: disabled while Vim is on.
const VIM_KEY_ACTIONS: &[&str] = &["bold", "italic"];

/// Why they are disabled then, for the palette.
const VIM_ON: &str = "Turn off Vim mode first";

/// Why Toggle Comment leaves a `.bib` file alone (see the module docs).
const BIB_WITHOUT_BIBER: &str = "BibTeX reads lines starting with % in a .bib file: \
    Toggle Comment works there when biber reads it (biblatex)";

const UNMATCHED: &str = "The selection has unmatched braces";
const ENDS_IN_COMMENT: &str = "The selection ends in a comment";
const STARTS_IN_COMMENT: &str = "The selection starts in a comment";
const SPLITS_COMMAND: &str = "The selection starts or ends inside a command";

// ───────────── Pure text functions ─────────────

/// The edits (descending) that toggle the comments of `lines`: each line's document offset and
/// its text without the line break, in document order (see the module docs). Empty when every
/// line is blank.
pub fn comment_edits(lines: &[(usize, &str)]) -> Vec<TextEdit> {
    let filled: Vec<(usize, &str)> = lines
        .iter()
        .copied()
        .filter(|(_, line)| !line.trim().is_empty())
        .collect();
    let Some(&(_, first)) = filled.first() else {
        return Vec::new();
    };
    let commented = filled
        .iter()
        .all(|(_, line)| line[indent_of(line).len()..].starts_with('%'));
    let mut edits: Vec<TextEdit> = if commented {
        filled
            .iter()
            .map(|&(start, line)| {
                let at = start + indent_of(line).len();
                let space = line[at - start + 1..].starts_with(' ');
                TextEdit::delete(at..at + 1 + usize::from(space))
            })
            .collect()
    } else {
        // The indentation all of them start with (spaces and tabs: any prefix is a boundary).
        let shared = filled.iter().fold(indent_of(first), |shared, (_, line)| {
            let common = shared
                .bytes()
                .zip(indent_of(line).bytes())
                .take_while(|(a, b)| a == b)
                .count();
            &shared[..common]
        });
        filled
            .iter()
            .map(|&(start, _)| TextEdit::insert(start + shared.len(), "% "))
            .collect()
    };
    edits.reverse();
    edits
}

/// What Bold, Italic, Emphasize, Monospace and Underline apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Bold,
    Italic,
    Emphasis,
    Monospace,
    Underline,
}

impl Style {
    /// The command that applies the style in text (`math` false) or in math.
    pub fn command(self, math: bool) -> &'static str {
        match (self, math) {
            (Self::Bold, false) => "\\textbf",
            (Self::Bold, true) => "\\mathbf",
            (Self::Italic, false) => "\\textit",
            (Self::Emphasis, false) => "\\emph",
            (Self::Italic | Self::Emphasis, true) => "\\mathit",
            (Self::Monospace, false) => "\\texttt",
            (Self::Monospace, true) => "\\mathtt",
            (Self::Underline, _) => "\\underline",
        }
    }
}

/// Whether `s` ends with a backslash that is not itself escaped.
fn ends_with_unescaped_backslash(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Whether the braces of `s` match: escaped ones (`\{`) and those in comments do not count.
fn balanced(s: &str) -> bool {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b'%' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    depth == 0
}

/// Whether `line` has a comment (an unescaped `%`).
fn has_comment(line: &str) -> bool {
    line.match_indices('%')
        .any(|(at, _)| !ends_with_unescaped_backslash(&line[..at]))
}

/// What Bold, Italic or Emphasize (`style`) does with the selection `selected`, which starts at
/// document offset `start`, after `before` (its first line up to it), and is followed by
/// `after` (the rest of its last line); `mode` is the mode at its start (math commands in
/// math). Returns the edits (descending) and the selection afterwards (the cursor when it is
/// empty), or why the selection cannot be wrapped (see the module docs).
pub fn style_edits(
    style: Style,
    mode: Mode,
    before: &str,
    selected: &str,
    after: &str,
    start: usize,
) -> Result<(Vec<TextEdit>, Range<usize>), &'static str> {
    let end = start + selected.len();
    if !balanced(selected) {
        return Err(UNMATCHED);
    }
    let math = mode == Mode::Math;
    // Either form unwraps, so a press in math undoes one in text and back.
    for command in [style.command(math), style.command(!math)] {
        let open = command.len() + 1;
        // The selection is the whole command: `\textbf{word}` → `word`.
        if let Some(inner) = selected
            .strip_prefix(command)
            .and_then(|s| s.strip_prefix('{'))
            .and_then(|s| s.strip_suffix('}'))
            && balanced(inner)
            && !ends_with_unescaped_backslash(before)
        {
            let edits = vec![
                TextEdit::delete(end - 1..end),
                TextEdit::delete(start..start + open),
            ];
            return Ok((edits, start..start + inner.len()));
        }
        // The selection is its whole argument: `\textbf{` before it and `}` after it.
        if let Some(head) = before
            .strip_suffix('{')
            .and_then(|b| b.strip_suffix(command))
            && !ends_with_unescaped_backslash(head)
            && after.starts_with('}')
        {
            let edits = vec![
                TextEdit::delete(end..end + 1),
                TextEdit::delete(start - open..start),
            ];
            return Ok((edits, start - open..end - open));
        }
    }
    // A backslash right before the selection (`\|textbf|`) would make the command's backslash
    // a line break `\\`, and one ending it (`|50\|%`) would escape the `}`.
    if ends_with_unescaped_backslash(before) || ends_with_unescaped_backslash(selected) {
        return Err(SPLITS_COMMAND);
    }
    // The command goes on the selection's first line and the `}` on its last: either both are
    // in a comment or neither is.
    let last_line = match selected.rfind('\n') {
        Some(at) => selected[at + 1..].to_owned(),
        None => format!("{before}{selected}"),
    };
    match (has_comment(before), has_comment(&last_line)) {
        (false, true) => return Err(ENDS_IN_COMMENT),
        (true, false) => return Err(STARTS_IN_COMMENT),
        _ => {}
    }
    let command = style.command(math);
    let open = command.len() + 1;
    if selected.is_empty() {
        let edits = vec![TextEdit::insert(start, format!("{command}{{}}"))];
        return Ok((edits, start + open..start + open));
    }
    let edits = vec![
        TextEdit::insert(end, "}"),
        TextEdit::insert(start, format!("{command}{{")),
    ];
    Ok((edits, start + open..end + open))
}

/// Checks the shared wrap guardrails: no unescaped backslash split and no comment mismatch.
fn check_wrap_boundaries(before: &str, selected: &str) -> Result<(), &'static str> {
    if ends_with_unescaped_backslash(before) || ends_with_unescaped_backslash(selected) {
        return Err(SPLITS_COMMAND);
    }
    let last_line = match selected.rfind('\n') {
        Some(at) => selected[at + 1..].to_owned(),
        None => format!("{before}{selected}"),
    };
    match (has_comment(before), has_comment(&last_line)) {
        (false, true) => Err(ENDS_IN_COMMENT),
        (true, false) => Err(STARTS_IN_COMMENT),
        _ => Ok(()),
    }
}

/// Toggles inline math (`$…$`) around `selected`, or unwraps `\(…\)`; without a selection,
/// inserts `$$` with the cursor between.
pub fn inline_math_edits(
    before: &str,
    selected: &str,
    after: &str,
    start: usize,
) -> Result<(Vec<TextEdit>, Range<usize>), &'static str> {
    let end = start + selected.len();
    // Unwrap `$inner$` when selected (not `$$...$$` and not escaped).
    if let Some(inner) = selected
        .strip_prefix('$')
        .and_then(|s| s.strip_suffix('$'))
        && !selected.starts_with("$$")
        && !ends_with_unescaped_backslash(before)
        && !ends_with_unescaped_backslash(inner)
    {
        let edits = vec![
            TextEdit::delete(end - 1..end),
            TextEdit::delete(start..start + 1),
        ];
        return Ok((edits, start..start + inner.len()));
    }
    // Unwrap `\(inner\)` when selected.
    if let Some(inner) = selected
        .strip_prefix("\\(")
        .and_then(|s| s.strip_suffix("\\)"))
        && !ends_with_unescaped_backslash(before)
        && !ends_with_unescaped_backslash(inner)
    {
        let edits = vec![
            TextEdit::delete(end - 2..end),
            TextEdit::delete(start..start + 2),
        ];
        return Ok((edits, start..start + inner.len()));
    }
    // Unwrap surrounding `$…$` (not `$$…$$` and not `\$`).
    if let Some(head) = before.strip_suffix('$')
        && !head.ends_with('$')
        && !ends_with_unescaped_backslash(head)
        && after.starts_with('$')
        && !after.starts_with("$$")
    {
        let edits = vec![
            TextEdit::delete(end..end + 1),
            TextEdit::delete(start - 1..start),
        ];
        return Ok((edits, start - 1..end - 1));
    }
    // Unwrap surrounding `\(…\)`.
    if let Some(head) = before.strip_suffix("\\(")
        && !ends_with_unescaped_backslash(head)
        && after.starts_with("\\)")
    {
        let edits = vec![
            TextEdit::delete(end..end + 2),
            TextEdit::delete(start - 2..start),
        ];
        return Ok((edits, start - 2..end - 2));
    }
    check_wrap_boundaries(before, selected)?;
    if selected.is_empty() {
        return Ok((vec![TextEdit::insert(start, "$$")], start + 1..start + 1));
    }
    let edits = vec![TextEdit::insert(end, "$"), TextEdit::insert(start, "$")];
    Ok((edits, start + 1..end + 1))
}

/// Toggles display math (`\[ … \]`) around `start..end` in `text` (also unwraps `$$ … $$`).
pub fn display_math_edits(
    text: &str,
    start: usize,
    end: usize,
) -> Result<(Vec<TextEdit>, Range<usize>), &'static str> {
    let first_line = line_bounds(text, start);
    let last_line = line_bounds(text, end);
    let before = &text[first_line.start..start];
    let selected = &text[start..end];
    let after = &text[end..last_line.end];

    // Unwrap selected `\[...\]` or `$$...$$`.
    for (open, close) in [("\\[", "\\]"), ("$$", "$$")] {
        if let Some(inner) = selected
            .strip_prefix(open)
            .and_then(|s| s.strip_suffix(close))
            && !ends_with_unescaped_backslash(before)
            && !ends_with_unescaped_backslash(inner)
        {
            let lead = if inner.starts_with("\r\n") {
                2
            } else if inner.starts_with('\n') {
                1
            } else {
                0
            };
            let after_lead = &inner[lead..];
            let trail = if let Some(nl) = after_lead.rfind('\n')
                && after_lead[nl + 1..].trim().is_empty()
            {
                let cr = usize::from(after_lead[..nl].ends_with('\r'));
                after_lead.len() - nl + cr
            } else {
                0
            };
            let close_del = end - close.len() - trail..end;
            let open_del = start..start + open.len() + lead;
            let new_len = selected.len() - open_del.len() - close_del.len();
            let edits = vec![TextEdit::delete(close_del), TextEdit::delete(open_del)];
            return Ok((edits, start..start + new_len));
        }
        // Unwrap surrounding `\[…\]` or `$$…$$` on the same line.
        if let Some(head) = before.strip_suffix(open)
            && !ends_with_unescaped_backslash(head)
            && after.starts_with(close)
        {
            let edits = vec![
                TextEdit::delete(end..end + close.len()),
                TextEdit::delete(start - open.len()..start),
            ];
            return Ok((edits, start - open.len()..end - open.len()));
        }
    }
    // Unwrap multiline surrounding `\[` on the previous line and `\]` on the next line.
    if first_line.start > 0 && last_line.end < text.len() {
        let prev_end = first_line.start - 1;
        let prev_line = line_bounds(text, prev_end);
        let next_start = last_line.end + 1;
        let next_line = line_bounds(text, next_start);
        let prev_trim = text[prev_line.clone()].trim();
        let next_trim = text[next_line.clone()].trim();
        if (prev_trim == "\\[" && next_trim == "\\]") || (prev_trim == "$$" && next_trim == "$$") {
            let next_del = last_line.end..next_line.end;
            let prev_del = prev_line.start..first_line.start;
            let shift = prev_del.len();
            let edits = vec![TextEdit::delete(next_del), TextEdit::delete(prev_del)];
            return Ok((edits, start - shift..end - shift));
        }
    }

    check_wrap_boundaries(before, selected)?;
    let eol = if text[..first_line.end].ends_with('\r') {
        "\r\n"
    } else {
        "\n"
    };
    let own_line = before.trim().is_empty() && after.trim().is_empty();
    let indent = if own_line { indent_of(before) } else { "" };
    if selected.is_empty() {
        if own_line {
            let inserted = format!("\\[{eol}{indent}  {eol}{indent}\\]");
            let cursor = start + 2 + eol.len() + indent.len() + 2;
            return Ok((vec![TextEdit::insert(start, inserted)], cursor..cursor));
        }
        return Ok((
            vec![TextEdit::insert(start, "\\[\\]")],
            start + 2..start + 2,
        ));
    }
    if own_line || selected.contains('\n') {
        let open_str = format!("\\[{eol}{indent}");
        let close_str = format!("{eol}{indent}\\]");
        let open_len = open_str.len();
        let edits = vec![
            TextEdit::insert(end, close_str),
            TextEdit::insert(start, open_str),
        ];
        return Ok((edits, start + open_len..end + open_len));
    }
    let edits = vec![TextEdit::insert(end, "\\]"), TextEdit::insert(start, "\\[")];
    Ok((edits, start + 2..end + 2))
}

/// Inserts `\frac{}{}` (cursor in numerator) or wraps `selected` as `\frac{selected}{}` (cursor
/// in denominator).
pub fn fraction_edits(
    before: &str,
    selected: &str,
    start: usize,
) -> Result<(Vec<TextEdit>, Range<usize>), &'static str> {
    if !balanced(selected) {
        return Err(UNMATCHED);
    }
    check_wrap_boundaries(before, selected)?;
    let end = start + selected.len();
    if selected.is_empty() {
        let cursor = start + "\\frac{".len();
        return Ok((
            vec![TextEdit::insert(start, "\\frac{}{}")],
            cursor..cursor,
        ));
    }
    let edits = vec![
        TextEdit::insert(end, "}{}"),
        TextEdit::insert(start, "\\frac{"),
    ];
    let denom = start + "\\frac{".len() + selected.len() + "}{".len();
    Ok((edits, denom..denom))
}

/// Toggles LaTeX double quotes (`` ``…'' ``) around `selected`; without a selection, inserts
/// `` ``'' `` with the cursor inside.
pub fn smart_quotes_edits(
    before: &str,
    selected: &str,
    after: &str,
    start: usize,
) -> Result<(Vec<TextEdit>, Range<usize>), &'static str> {
    let end = start + selected.len();
    if let Some(inner) = selected
        .strip_prefix("``")
        .and_then(|s| s.strip_suffix("''"))
    {
        let edits = vec![
            TextEdit::delete(end - 2..end),
            TextEdit::delete(start..start + 2),
        ];
        return Ok((edits, start..start + inner.len()));
    }
    if before.ends_with("``") && after.starts_with("''") {
        let edits = vec![
            TextEdit::delete(end..end + 2),
            TextEdit::delete(start - 2..start),
        ];
        return Ok((edits, start - 2..end - 2));
    }
    check_wrap_boundaries(before, selected)?;
    if selected.is_empty() {
        return Ok((vec![TextEdit::insert(start, "``''")], start + 2..start + 2));
    }
    let edits = vec![TextEdit::insert(end, "''"), TextEdit::insert(start, "``")];
    Ok((edits, start + 2..end + 2))
}

/// Duplicates the selection (selecting the copy) or the current line below (cursor at the same
/// column on the duplicated line).
pub fn duplicate_edits(text: &str, start: usize, end: usize) -> (Vec<TextEdit>, Range<usize>) {
    if start < end {
        let copied = text[start..end].to_owned();
        let len = copied.len();
        return (vec![TextEdit::insert(end, copied)], end..end + len);
    }
    let line = line_bounds(text, start);
    let crlf = text[..line.end].ends_with('\r');
    let content_end = line.end - usize::from(crlf);
    let eol = if crlf { "\r\n" } else { "\n" };
    let content = &text[line.start..content_end];
    let col = start.min(content_end) - line.start;
    let new_cursor = content_end + eol.len() + col;
    (
        vec![TextEdit::insert(content_end, format!("{eol}{content}"))],
        new_cursor..new_cursor,
    )
}

/// Moves the line (or lines) spanning `start..end` up (`up = true`) or down (`up = false`) by one
/// line. Returns `None` when the block is already at the top or bottom of `text`.
pub fn move_lines_edits(
    text: &str,
    start: usize,
    end: usize,
    up: bool,
) -> Option<(Vec<TextEdit>, Range<usize>)> {
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    loop {
        let raw_end = text[at..].find('\n').map_or(text.len(), |i| at + i);
        let content_end = raw_end - usize::from(text[at..raw_end].ends_with('\r'));
        lines.push((at, content_end));
        if raw_end == text.len() {
            break;
        }
        at = raw_end + 1;
    }
    let first = lines
        .iter()
        .rposition(|&(ls, _)| ls <= start)
        .unwrap_or(0);
    let mut last = lines.iter().rposition(|&(ls, _)| ls <= end).unwrap_or(first);
    if last > first && end == lines[last].0 {
        last -= 1;
    }
    let block_start = lines[first].0;
    let block_content_end = lines[last].1;
    if up {
        if first == 0 {
            return None;
        }
        let (prev_start, prev_content_end) = lines[first - 1];
        let sep = &text[prev_content_end..block_start];
        let replacement = format!(
            "{}{sep}{}",
            &text[block_start..block_content_end],
            &text[prev_start..prev_content_end]
        );
        let shift = block_start - prev_start;
        let new_start = start.saturating_sub(shift);
        let new_end = end.saturating_sub(shift);
        return Some((
            vec![TextEdit {
                range: prev_start..block_content_end,
                text: replacement,
            }],
            new_start..new_end,
        ));
    }
    if last + 1 >= lines.len() {
        return None;
    }
    let (next_start, next_content_end) = lines[last + 1];
    let sep = &text[block_content_end..next_start];
    let replacement = format!(
        "{}{sep}{}",
        &text[next_start..next_content_end],
        &text[block_start..block_content_end]
    );
    let shift = next_content_end - block_content_end;
    let new_len = text.len();
    let new_start = (start + shift).min(new_len);
    let new_end = (end + shift).min(new_len);
    Some((
        vec![TextEdit {
            range: block_start..next_content_end,
            text: replacement,
        }],
        new_start..new_end,
    ))
}

// ───────────── Commands ─────────────

/// Adds the actions, their default accelerators and their palette descriptions, keeps Bold
/// and Italic disabled while Vim is on, and leaves the keys to other text fields.
pub fn install(state: &Rc<WindowState>) {
    for &(name, label, _) in ACTIONS {
        let action = gio::SimpleAction::new(name, None);
        let weak = Rc::downgrade(state);
        action.connect_activate(move |_, _| {
            if let Some(state) = weak.upgrade() {
                run(&state, name);
            }
        });
        state.window.add_action(&action);
        let unavailable = VIM_KEY_ACTIONS.contains(&name).then_some(VIM_ON);
        app::describe_action(
            &format!("win.{name}"),
            label,
            ShortcutGroup::Editing,
            unavailable,
        );
    }
    let accels: Vec<(String, &[&str])> = ACTIONS
        .iter()
        .filter(|(_, _, keys)| !keys.is_empty())
        .map(|&(name, _, keys)| (format!("win.{name}"), keys))
        .collect();
    let accels: Vec<(&str, &[&str])> = accels.iter().map(|(n, k)| (n.as_str(), *k)).collect();
    app::set_default_accels(state, &accels);
    follow_vim(state);
    if let Some(action) = state.window.lookup_action("toggle-vim") {
        let weak = Rc::downgrade(state);
        action.connect_notify_local(Some("state"), move |_, _| {
            if let Some(state) = weak.upgrade() {
                follow_vim(&state);
            }
        });
    }
    install_text_field_keys(state);
}

/// The capture-phase controller on the window that gives the commands' keys to the focused
/// text field when it is not an editor (the agent's prompt, an entry), as the field would get
/// them without these accelerators: the commands act on the active editor, which would change
/// out of sight. Added after the window was given to the application, so it runs before the
/// accelerators' controller (as `keys::install_vim_accelerator_keys`).
fn install_text_field_keys(state: &Rc<WindowState>) {
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    controller.set_name(Some("lemma-editing-text-field-keys"));
    let weak = Rc::downgrade(state);
    controller.connect_key_pressed(move |controller, keyval, _, modifiers| {
        let Some(state) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let Some(field) = other_text_field(&state) else {
            return glib::Propagation::Proceed;
        };
        // A disabled action lets its key through by itself.
        let ours = ACTIONS.iter().any(|&(name, _, _)| {
            state
                .window
                .lookup_action(name)
                .is_some_and(|a| a.is_enabled())
                && crate::palette::accel_matches(&state, &format!("win.{name}"), keyval, modifiers)
        });
        if !ours {
            return glib::Propagation::Proceed;
        }
        controller.forward(&field);
        glib::Propagation::Stop
    });
    state.window.add_controller(controller);
}

/// The widget with the keyboard focus when it is a text field other than an editor.
fn other_text_field(state: &WindowState) -> Option<gtk::Widget> {
    let focus = gtk::prelude::GtkWindowExt::focus(&state.window)?;
    let field = (focus.is::<gtk::Text>() || focus.is::<gtk::TextView>()) && !focus.is::<TexView>();
    field.then_some(focus)
}

/// Enables the actions with Vim keys while Vim is off, and disables them while it is on, so
/// that their keys reach Vim.
fn follow_vim(state: &WindowState) {
    for name in VIM_KEY_ACTIONS {
        if let Some(action) = state
            .window
            .lookup_action(name)
            .and_then(|a| a.downcast::<gio::SimpleAction>().ok())
        {
            action.set_enabled(!state.vim_enabled());
        }
    }
}

fn run(state: &Rc<WindowState>, action: &str) {
    let Some(editor) = state.active_editor() else {
        return;
    };
    let result = match action {
        "toggle-comment" => toggle_comment_in(state, &editor),
        "bold" => style_in(&editor, Style::Bold),
        "italic" => style_in(&editor, Style::Italic),
        "emphasize" => style_in(&editor, Style::Emphasis),
        "monospace" => style_in(&editor, Style::Monospace),
        "underline" => style_in(&editor, Style::Underline),
        "inline-math" => inline_math_in(&editor),
        "display-math" => display_math_in(&editor),
        "insert-fraction" => fraction_in(&editor),
        "smart-quotes" => smart_quotes_in(&editor),
        "duplicate-line" => duplicate_in(&editor),
        "move-line-up" => move_lines_in(&editor, true),
        "move-line-down" => move_lines_in(&editor, false),
        _ => Ok(()),
    };
    if let Err(message) = result {
        state.toast(&message);
    }
}

/// Whether `path` is a document whose comments start with `%` (LaTeX and BibTeX).
fn has_percent_comments(path: &Path) -> bool {
    crate::document::language_for(path).is_some_and(|l| l.id() == "latex" || l.id() == "bibtex")
}

/// How much of a file that loads biblatex and is not open [`biber_reads_bibliographies`] reads
/// for its `backend` option: the preamble is at its start.
const PREAMBLE_BYTES: u64 = 256 << 10;

/// Whether biber reads the bibliographies of `state`'s project: biblatex is loaded (by an open
/// document or a file of the project index) and no document that loads it chooses one of its
/// BibTeX backends (`backend=bibtex`, `bibtex8`, `bibtexu`). A file of the index that is not
/// open is read from disk for that (the start of it, once per Toggle Comment): the index knows
/// that it loads biblatex, not with which options. A project with `\bibliography` and no
/// biblatex is read by BibTeX.
pub fn biber_reads_bibliographies(state: &WindowState) -> bool {
    let loaders: Vec<PathBuf> = state
        .workspace
        .index
        .borrow()
        .files
        .iter()
        .filter(|(_, file)| file.packages.iter().any(|p| p == "biblatex"))
        .map(|(path, _)| path.clone())
        .collect();
    let mut biblatex = !loaders.is_empty();
    for doc in state.workspace.documents() {
        if !completion::is_latex(doc.path()) {
            continue;
        }
        let (uses, bibtex) = doc.with_text(|t| (crate::paste::uses_biblatex(t), bibtex_backend(t)));
        if bibtex {
            return false;
        }
        biblatex |= uses;
    }
    let on_disk = loaders
        .iter()
        .filter(|path| state.workspace.get(path).is_none());
    for path in on_disk {
        if read_start(path, PREAMBLE_BYTES).is_some_and(|text| bibtex_backend(&text)) {
            return false;
        }
    }
    biblatex
}

/// The first `cap` bytes of the regular file at `path` as text (invalid UTF-8 replaced).
fn read_start(path: &Path, cap: u64) -> Option<String> {
    use std::io::Read as _;
    // Not blocking: opening a named pipe for reading would wait for a writer.
    let file = crate::fsutil::open_nonblocking(path).ok()?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether `text` sets biblatex's `backend` option to one of BibTeX's programs (outside
/// comments).
fn bibtex_backend(text: &str) -> bool {
    text.lines().any(|line| {
        let line = crate::paste::strip_comment(line);
        line.match_indices("backend").any(|(at, _)| {
            line[at + "backend".len()..]
                .trim_start()
                .strip_prefix('=')
                .is_some_and(|value| value.trim_start().starts_with("bibtex"))
        })
    })
}

/// The selection of `editor` (the cursor twice without one), and whether the cursor is at its
/// start.
fn selection(editor: &Editor) -> (gtk::TextIter, gtk::TextIter, bool) {
    let buffer = editor.buffer();
    let cursor = buffer.iter_at_mark(&buffer.get_insert());
    match buffer.selection_bounds() {
        Some((start, end)) => (start, end, cursor == start),
        None => (cursor, cursor, false),
    }
}

/// The typing helpers' mode at `offset` of `doc`.
fn mode_at(doc: &Document, offset: usize) -> Mode {
    let start = {
        let index = doc.line_index();
        index.line_start(index.line_of(offset))
    };
    Mode::of(&doc.context_at_byte(offset), |at| {
        doc.context_at_byte(start + at as usize)
    })
}

fn apply(editor: &Editor, edits: &[TextEdit]) -> Result<(), String> {
    editor
        .document()
        .apply_edits(edits, Origin::User)
        .map_err(|e| format!("Could not change the text: {e}"))
}

/// `win.toggle-comment` in `editor`, one of `state`'s.
pub fn toggle_comment_in(state: &WindowState, editor: &Editor) -> Result<(), String> {
    let doc = editor.document();
    if !has_percent_comments(doc.path()) {
        return Err("Toggle Comment works in LaTeX and BibTeX documents".into());
    }
    if !completion::is_latex(doc.path()) && !biber_reads_bibliographies(state) {
        return Err(BIB_WITHOUT_BIBER.into());
    }
    let (a, b, _) = selection(editor);
    let (start, end) = (doc.byte_offset(&a), doc.byte_offset(&b));
    let starts: Vec<(u32, usize)> = {
        let index = doc.line_index();
        let first = index.line_of(start);
        let mut last = index.line_of(end);
        if last > first && end == index.line_start(last) {
            last -= 1;
        }
        (first..=last).map(|l| (l, index.line_start(l))).collect()
    };
    let lines: Vec<(usize, String)> = starts
        .into_iter()
        .filter_map(|(line, start)| Some((start, doc.line_text(line)?)))
        .collect();
    let lines: Vec<(usize, &str)> = lines.iter().map(|(s, l)| (*s, l.as_str())).collect();
    let edits = comment_edits(&lines);
    if edits.is_empty() {
        return Ok(());
    }
    apply(editor, &edits)?;
    editor
        .view()
        .scroll_mark_onscreen(&editor.buffer().get_insert());
    Ok(())
}

fn apply_and_select(
    editor: &Editor,
    edits: &[TextEdit],
    range: Range<usize>,
    cursor_at_start: bool,
) -> Result<(), String> {
    let doc = editor.document();
    let buffer = editor.buffer();
    apply(editor, edits)?;
    if let (Some(from), Some(to)) = (doc.iter_at_byte(range.start), doc.iter_at_byte(range.end)) {
        if cursor_at_start {
            buffer.select_range(&from, &to);
        } else {
            buffer.select_range(&to, &from);
        }
    }
    editor.view().scroll_mark_onscreen(&buffer.get_insert());
    Ok(())
}

/// Extracts `(before, selected, after, start, cursor_at_start)` around the current selection.
fn selection_slices(editor: &Editor) -> (String, String, String, usize, bool) {
    let doc = editor.document();
    let buffer = editor.buffer();
    let (a, b, cursor_at_start) = selection(editor);
    let start = doc.byte_offset(&a);
    let mut line_start = a;
    line_start.set_line_offset(0);
    let mut line_end = b;
    if !line_end.ends_line() {
        line_end.forward_to_line_end();
    }
    let before = buffer.slice(&line_start, &a, true).to_string();
    let selected = buffer.slice(&a, &b, true).to_string();
    let after = buffer.slice(&b, &line_end, true).to_string();
    (before, selected, after, start, cursor_at_start)
}

/// `win.bold`, `win.italic`, `win.emphasize`, `win.monospace` or `win.underline` (`style`).
pub fn style_in(editor: &Editor, style: Style) -> Result<(), String> {
    let doc = editor.document();
    if !completion::is_latex(doc.path()) {
        return Err("Text formatting commands work in LaTeX documents".into());
    }
    let (before, selected, after, start, cursor_at_start) = selection_slices(editor);
    let (edits, range) = style_edits(
        style,
        mode_at(doc, start),
        &before,
        &selected,
        &after,
        start,
    )?;
    apply_and_select(editor, &edits, range, cursor_at_start)
}

/// `win.inline-math` in `editor`.
pub fn inline_math_in(editor: &Editor) -> Result<(), String> {
    if !completion::is_latex(editor.document().path()) {
        return Err("Inline Math works in LaTeX documents".into());
    }
    let (before, selected, after, start, cursor_at_start) = selection_slices(editor);
    let (edits, range) = inline_math_edits(&before, &selected, &after, start)?;
    apply_and_select(editor, &edits, range, cursor_at_start)
}

/// `win.display-math` in `editor`.
pub fn display_math_in(editor: &Editor) -> Result<(), String> {
    let doc = editor.document();
    if !completion::is_latex(doc.path()) {
        return Err("Display Math works in LaTeX documents".into());
    }
    let (a, b, cursor_at_start) = selection(editor);
    let (start, end) = (doc.byte_offset(&a), doc.byte_offset(&b));
    let (edits, range) = doc.with_text(|t| display_math_edits(t, start, end))?;
    apply_and_select(editor, &edits, range, cursor_at_start)
}

/// `win.insert-fraction` in `editor`.
pub fn fraction_in(editor: &Editor) -> Result<(), String> {
    if !completion::is_latex(editor.document().path()) {
        return Err("Insert Fraction works in LaTeX documents".into());
    }
    let (before, selected, _, start, _) = selection_slices(editor);
    let (edits, range) = fraction_edits(&before, &selected, start)?;
    apply_and_select(editor, &edits, range, false)
}

/// `win.smart-quotes` in `editor`.
pub fn smart_quotes_in(editor: &Editor) -> Result<(), String> {
    if !completion::is_latex(editor.document().path()) {
        return Err("LaTeX Quotes works in LaTeX documents".into());
    }
    let (before, selected, after, start, cursor_at_start) = selection_slices(editor);
    let (edits, range) = smart_quotes_edits(&before, &selected, &after, start)?;
    apply_and_select(editor, &edits, range, cursor_at_start)
}

/// `win.duplicate-line` in `editor`.
pub fn duplicate_in(editor: &Editor) -> Result<(), String> {
    let doc = editor.document();
    let (a, b, cursor_at_start) = selection(editor);
    let (start, end) = (doc.byte_offset(&a), doc.byte_offset(&b));
    let (edits, range) = doc.with_text(|t| duplicate_edits(t, start, end));
    apply_and_select(editor, &edits, range, cursor_at_start)
}

/// `win.move-line-up` / `win.move-line-down` in `editor`.
pub fn move_lines_in(editor: &Editor, up: bool) -> Result<(), String> {
    let doc = editor.document();
    let (a, b, cursor_at_start) = selection(editor);
    let (start, end) = (doc.byte_offset(&a), doc.byte_offset(&b));
    let Some((edits, range)) = doc.with_text(|t| move_lines_edits(t, start, end, up)) else {
        return Ok(());
    };
    apply_and_select(editor, &edits, range, cursor_at_start)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text`'s lines with their offsets.
    fn lines(text: &str) -> Vec<(usize, &str)> {
        let mut at = 0;
        text.split('\n')
            .map(|line| {
                let start = at;
                at += line.len() + 1;
                (start, line)
            })
            .collect()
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

    fn toggled(text: &str) -> String {
        apply_all(text, &comment_edits(&lines(text)))
    }

    #[test]
    fn comments_go_after_the_shared_indentation() {
        let cases: &[(&str, &str)] = &[
            ("a", "% a"),
            ("a\n  b\n\n  c", "% a\n%   b\n\n%   c"),
            ("  a\n    b", "  % a\n  %   b"),
            ("\tx\n\t\ty", "\t% x\n\t% \ty"),
            // Different blanks share nothing.
            ("  a\n\tb", "%   a\n% \tb"),
            // Some lines are comments, some are not: all become comments.
            ("% a\nb", "% % a\n% b"),
            // `\%` is a percent sign, not a comment.
            ("\\% of all", "% \\% of all"),
            // A comment after text does not make a commented line.
            ("x % note", "% x % note"),
            // CRLF lines keep their `\r`.
            ("a\r\n\r\nb\r", "% a\r\n\r\n% b\r"),
        ];
        for &(text, want) in cases {
            assert_eq!(toggled(text), want, "{text:?}");
        }
    }

    #[test]
    fn uncommenting_takes_one_percent_and_one_space() {
        let cases: &[(&str, &str)] = &[
            ("% a", "a"),
            ("%a", "a"),
            ("%  a", " a"),
            ("%% a", "% a"),
            ("  % a\n  %   b\n\n%c", "  a\n    b\n\nc"),
            ("% a\r\n%\r", "a\r\n\r"),
        ];
        for &(text, want) in cases {
            assert_eq!(toggled(text), want, "{text:?}");
        }
    }

    #[test]
    fn toggling_twice_gives_the_text_back() {
        for text in [
            "a",
            "\\begin{figure}\n  \\centering\n\n  \\includegraphics{x}\n\\end{figure}",
            "  \\usepackage{x} % for y\n\\% sign",
            "% a\nb\n  %c",
            "\tx\n  y",
        ] {
            assert_eq!(toggled(&toggled(text)), text, "{text:?}");
        }
    }

    #[test]
    fn blank_lines_alone_change_nothing() {
        assert!(comment_edits(&lines("")).is_empty());
        assert!(comment_edits(&lines("  \n\t\n")).is_empty());
    }

    /// Bold, Italic or Emphasize on `text`, whose selection is between the two `|` (or at the
    /// one `|`): the text after it with the new selection marked the same way.
    fn styled(style: Style, text: &str) -> Result<String, &'static str> {
        let marks: Vec<usize> = text.match_indices('|').map(|(i, _)| i).collect();
        let (start, end) = match marks[..] {
            [at] => (at, at),
            [a, b] => (a, b - 1),
            _ => panic!("one or two | in {text:?}"),
        };
        let plain = text.replace('|', "");
        let line_start = plain[..start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = plain[end..].find('\n').map_or(plain.len(), |i| end + i);
        let mode = if plain[..start].matches('$').count() % 2 == 1 {
            Mode::Math
        } else if plain[line_start..start].contains('%') {
            Mode::Off
        } else {
            Mode::Text
        };
        let (edits, range) = style_edits(
            style,
            mode,
            &plain[line_start..start],
            &plain[start..end],
            &plain[end..line_end],
            start,
        )?;
        let mut out = apply_all(&plain, &edits);
        if range.is_empty() {
            out.insert(range.start, '|');
        } else {
            out.insert(range.end, '|');
            out.insert(range.start, '|');
        }
        Ok(out)
    }

    #[test]
    fn styles_wrap_and_unwrap() {
        use Style::*;
        let cases: &[(Style, &str, &str)] = &[
            // Wrapping keeps the text selected.
            (Bold, "a |word| b", "a \\textbf{|word|} b"),
            (Italic, "a |word| b", "a \\textit{|word|} b"),
            (Emphasis, "a |word| b", "a \\emph{|word|} b"),
            (Bold, "|two\nlines|", "\\textbf{|two\nlines|}"),
            // Without a selection: the command, the cursor inside.
            (Bold, "a |b", "a \\textbf{|}b"),
            (Emphasis, "|", "\\emph{|}"),
            // The selection is the command, or its argument: the command goes.
            (Bold, "a |\\textbf{word}| b", "a |word| b"),
            (Bold, "a \\textbf{|word|} b", "a |word| b"),
            (Emphasis, "\\emph{|}", "|"),
            (Italic, "x \\textit{|a {b} c|}", "x |a {b} c|"),
            (Bold, "|\\textbf{a\\}}|", "|a\\}|"),
            // In math: `\mathbf`, `\mathit`; either form unwraps anywhere.
            (Bold, "$|x|$", "$\\mathbf{|x|}$"),
            (Italic, "$|x|$", "$\\mathit{|x|}$"),
            (Emphasis, "$|x|$", "$\\mathit{|x|}$"),
            (Bold, "$|\\textbf{x}|$", "$|x|$"),
            (Bold, "|\\mathbf{x}|", "|x|"),
            // Not exactly one command: wrapped again.
            (
                Bold,
                "|\\textbf{a} and \\textbf{b}|",
                "\\textbf{|\\textbf{a} and \\textbf{b}|}",
            ),
            (Bold, "\\textbf{a|b|}", "\\textbf{a\\textbf{|b|}}"),
            (Bold, "\\textbf{|a|b}", "\\textbf{\\textbf{|a|}b}"),
            // `\\textbf{…}` is a line break and text, not the command.
            (Bold, "\\\\textbf{|x|}", "\\\\textbf{\\textbf{|x|}}"),
            // Escaped braces and braces in a comment on an earlier line do not count.
            (Bold, "|a \\{ b|", "\\textbf{|a \\{ b|}"),
            (Bold, "|a % {\nb|", "\\textbf{|a % {\nb|}"),
        ];
        for &(style, text, want) in cases {
            assert_eq!(
                styled(style, text).as_deref(),
                Ok(want),
                "{style:?} {text:?}"
            );
        }
    }

    #[test]
    fn styles_refuse_what_would_break_the_braces() {
        assert_eq!(styled(Style::Bold, "|a}| b"), Err(UNMATCHED));
        assert_eq!(styled(Style::Bold, "|{a| b}"), Err(UNMATCHED));
        assert_eq!(styled(Style::Bold, "|a % b|"), Err(ENDS_IN_COMMENT));
        assert_eq!(styled(Style::Bold, "|a\nb % c|"), Err(ENDS_IN_COMMENT));
        // The command in a comment, its `}` on a line that is not.
        assert_eq!(styled(Style::Bold, "% |a\nb|"), Err(STARTS_IN_COMMENT));
        // Inside a comment the command is comment text too, and so is the `}`.
        assert_eq!(
            styled(Style::Bold, "% |a % b|").as_deref(),
            Ok("% \\textbf{|a % b|}")
        );
        assert_eq!(
            styled(Style::Bold, "% |a\nb % c|").as_deref(),
            Ok("% \\textbf{|a\nb % c|}")
        );
        // `\%` is a percent sign.
        assert_eq!(
            styled(Style::Bold, "|50\\%|").as_deref(),
            Ok("\\textbf{|50\\%|}")
        );
        // Cutting a command: `\textbf{50\}%` would escape the `}`, `\\textbf{textbf}` would
        // be a line break.
        assert_eq!(styled(Style::Bold, "|50\\|%"), Err(SPLITS_COMMAND));
        assert_eq!(styled(Style::Bold, "\\|textbf|"), Err(SPLITS_COMMAND));
        assert_eq!(styled(Style::Italic, "x \\|"), Err(SPLITS_COMMAND));
        // A line break `\\` is no cut.
        assert_eq!(
            styled(Style::Bold, "|a\\\\|").as_deref(),
            Ok("\\textbf{|a\\\\|}")
        );
        assert_eq!(
            styled(Style::Bold, "a\\\\|b|").as_deref(),
            Ok("a\\\\\\textbf{|b|}")
        );
    }

    #[test]
    fn bibtex_backends() {
        assert!(bibtex_backend("\\usepackage[backend=bibtex]{biblatex}\n"));
        assert!(bibtex_backend(
            "\\usepackage[style=alphabetic, backend = bibtex8]{biblatex}"
        ));
        assert!(bibtex_backend(
            "\\ExecuteBibliographyOptions{backend=bibtexu}"
        ));
        assert!(!bibtex_backend("\\usepackage[backend=biber]{biblatex}"));
        assert!(!bibtex_backend("\\usepackage{biblatex}"));
        assert!(!bibtex_backend("% \\usepackage[backend=bibtex]{biblatex}"));
    }

    /// Runs a pure `(text, start, end) -> (edits, range)` function on `|`-marked text.
    fn with_marks(
        text: &str,
        f: impl FnOnce(&str, usize, usize) -> Result<(Vec<TextEdit>, Range<usize>), &'static str>,
    ) -> Result<String, &'static str> {
        let marks: Vec<usize> = text.match_indices('|').map(|(i, _)| i).collect();
        let (start, end) = match marks[..] {
            [at] => (at, at),
            [a, b] => (a, b - 1),
            _ => panic!("one or two | in {text:?}"),
        };
        let plain = text.replace('|', "");
        let (edits, range) = f(&plain, start, end)?;
        let mut out = apply_all(&plain, &edits);
        if range.is_empty() {
            out.insert(range.start, '|');
        } else {
            out.insert(range.end, '|');
            out.insert(range.start, '|');
        }
        Ok(out)
    }

    #[test]
    fn monospace_and_underline_styles() {
        assert_eq!(styled(Style::Monospace, "a |code| b").as_deref(), Ok("a \\texttt{|code|} b"));
        assert_eq!(styled(Style::Monospace, "$|x|$").as_deref(), Ok("$\\mathtt{|x|}$"));
        assert_eq!(styled(Style::Monospace, "a \\texttt{|code|} b").as_deref(), Ok("a |code| b"));
        assert_eq!(styled(Style::Underline, "a |word| b").as_deref(), Ok("a \\underline{|word|} b"));
        assert_eq!(styled(Style::Underline, "|\\underline{word}|").as_deref(), Ok("|word|"));
    }

    #[test]
    fn inline_and_display_math_toggle() {
        let run_inline = |s: &str| {
            with_marks(s, |plain, start, end| {
                let ls = plain[..start].rfind('\n').map_or(0, |i| i + 1);
                let le = plain[end..].find('\n').map_or(plain.len(), |i| end + i);
                inline_math_edits(&plain[ls..start], &plain[start..end], &plain[end..le], start)
            })
        };
        assert_eq!(run_inline("let |x + 1| be").as_deref(), Ok("let $|x + 1|$ be"));
        assert_eq!(run_inline("let $|x + 1|$ be").as_deref(), Ok("let |x + 1| be"));
        assert_eq!(run_inline("let |$x + 1$| be").as_deref(), Ok("let |x + 1| be"));
        assert_eq!(run_inline("let \\(|x|\\) be").as_deref(), Ok("let |x| be"));
        assert_eq!(run_inline("a |b").as_deref(), Ok("a $|$b"));
        assert_eq!(run_inline("a $|$b").as_deref(), Ok("a |b"));

        let run_display = |s: &str| with_marks(s, display_math_edits);
        assert_eq!(
            run_display("  |x = 1|").as_deref(),
            Ok("  \\[\n  |x = 1|\n  \\]")
        );
        assert_eq!(
            run_display("  \\[\n  |x = 1|\n  \\]").as_deref(),
            Ok("  |x = 1|")
        );
        assert_eq!(
            run_display("a |x| b").as_deref(),
            Ok("a \\[|x|\\] b")
        );
        assert_eq!(
            run_display("a \\[|x|\\] b").as_deref(),
            Ok("a |x| b")
        );
        assert_eq!(
            run_display("  |").as_deref(),
            Ok("  \\[\n    |\n  \\]")
        );
    }

    #[test]
    fn fraction_and_smart_quotes() {
        let run_frac = |s: &str| {
            with_marks(s, |plain, start, end| {
                let ls = plain[..start].rfind('\n').map_or(0, |i| i + 1);
                fraction_edits(&plain[ls..start], &plain[start..end], start)
            })
        };
        assert_eq!(run_frac("$|$").as_deref(), Ok("$\\frac{|}{}$"));
        assert_eq!(run_frac("$|a+b|$").as_deref(), Ok("$\\frac{a+b}{|}$"));

        let run_quotes = |s: &str| {
            with_marks(s, |plain, start, end| {
                let ls = plain[..start].rfind('\n').map_or(0, |i| i + 1);
                let le = plain[end..].find('\n').map_or(plain.len(), |i| end + i);
                smart_quotes_edits(&plain[ls..start], &plain[start..end], &plain[end..le], start)
            })
        };
        assert_eq!(run_quotes("say |hello| now").as_deref(), Ok("say ``|hello|'' now"));
        assert_eq!(run_quotes("say ``|hello|'' now").as_deref(), Ok("say |hello| now"));
        assert_eq!(run_quotes("a |b").as_deref(), Ok("a ``|''b"));
    }

    #[test]
    fn duplicate_and_move_lines() {
        let run_dup = |s: &str| {
            with_marks(s, |plain, start, end| Ok(duplicate_edits(plain, start, end)))
        };
        assert_eq!(run_dup("one\ntw|o\nthree").as_deref(), Ok("one\ntwo\ntw|o\nthree"));
        assert_eq!(run_dup("a |word| b").as_deref(), Ok("a word|word| b"));

        let run_move = |s: &str, up: bool| {
            with_marks(s, |plain, start, end| {
                move_lines_edits(plain, start, end, up).ok_or("edge")
            })
        };
        assert_eq!(run_move("one\ntw|o\nthree", true).as_deref(), Ok("tw|o\none\nthree"));
        assert_eq!(run_move("one\ntw|o\nthree", false).as_deref(), Ok("one\nthree\ntw|o"));
        assert_eq!(run_move("on|e\ntwo", true), Err("edge"));
        assert_eq!(run_move("one\ntw|o", false), Err("edge"));
        assert_eq!(
            run_move("a\n|b\nc|\nd", true).as_deref(),
            Ok("|b\nc|\na\nd")
        );
    }
}
