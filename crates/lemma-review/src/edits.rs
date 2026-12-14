//! Edit helpers: `str_replace`, `minimal_edits`, and zero-split `unified_diff`.

use crate::diff::{LineDiff, LineHunk};
use crate::text::{common_prefix, common_suffix, line_start_of, trimmed_edit};
use lemma_core::TextEdit;
use std::fmt::{self, Write as _};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    NotFound,
    NotUnique(usize),
    Empty,
}
impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("old_string not found"),
            Self::NotUnique(n) => write!(f, "old_string matches {n} times"),
            Self::Empty => f.write_str("old_string is empty"),
        }
    }
}
impl std::error::Error for EditError {}

pub fn str_replace(cur: &str, old: &str, new: &str, all: bool) -> Result<Vec<TextEdit>, EditError> {
    ret_if!(old.is_empty() => Err(EditError::Empty));
    let starts: Vec<usize> = cur.match_indices(old).map(|(at, _)| at).collect();
    ret_if!(starts.is_empty() => Err(EditError::NotFound));
    ret_if!(starts.len() > 1 && !all => Err(EditError::NotUnique(starts.len())));
    ret_if!(old == new => Ok(vec![]));
    let p = common_prefix(old, new);
    let q = common_suffix(&old[p..], &new[p..]);
    let text = &new[p..new.len() - q];
    Ok(starts
        .iter()
        .rev()
        .map(|&at| TextEdit {
            range: at + p..at + old.len() - q,
            text: text.into(),
        })
        .collect())
}

pub fn minimal_edits(cur: &str, new: &str) -> Vec<TextEdit> {
    ret_if!(cur == new => vec![]);
    let hunks = LineDiff::new(cur, new).hunks(false);
    hunks
        .iter()
        .rev()
        .filter_map(|h| {
            trimmed_edit(
                h.old_bytes.start,
                &cur[h.old_bytes.clone()],
                &new[h.new_bytes.clone()],
            )
        })
        .collect()
}

pub(crate) const CONTEXT: u32 = 3;

pub(crate) fn group_len(rest: &[LineHunk]) -> usize {
    1 + rest
        .windows(2)
        .take_while(|w| w[1].old_lines.start - w[0].old_lines.end <= 2 * CONTEXT)
        .count()
}

pub fn unified_diff(path: &str, old: &str, new: &str) -> String {
    ret_if!(old == new => String::new());
    let hunks = LineDiff::new(old, new).hunks(false);
    let (mut out, mut rest) = (format!("--- a/{path}\n+++ b/{path}\n"), &hunks[..]);
    while !rest.is_empty() {
        let n = group_len(rest);
        write_group(&mut out, &rest[..n], old, new, old.len());
        rest = &rest[n..];
    }
    out
}

pub(crate) fn write_group(out: &mut String, group: &[LineHunk], old: &str, new: &str, lim: usize) {
    let (first, last) = (&group[0], &group[group.len() - 1]);
    let max_pre = CONTEXT
        .min(first.old_lines.start)
        .min(first.new_lines.start);
    let (mut pre, mut pre_n, ob) = (first.old_bytes.start, 0, old.as_bytes());
    while pre > 0 && pre_n < max_pre {
        pre = line_start_of(ob, pre - 1);
        pre_n += 1;
    }
    let (mut post, mut post_n) = (last.old_bytes.end, 0);
    for l in old[post..lim].split_inclusive('\n').take(CONTEXT as usize) {
        post += l.len();
        post_n += 1;
    }
    let (o_lo, n_lo) = (first.old_lines.start - pre_n, first.new_lines.start - pre_n);
    let rng = |out: &mut String, s: u32, c: u32| {
        let _ = match c {
            0 => write!(out, "{s},0"),
            1 => write!(out, "{}", s + 1),
            _ => write!(out, "{},{c}", s + 1),
        };
    };
    out.push_str("@@ -");
    rng(out, o_lo, last.old_lines.end + post_n - o_lo);
    out.push_str(" +");
    rng(out, n_lo, last.new_lines.end + post_n - n_lo);
    out.push_str(" @@\n");
    let mut pos = pre;
    for h in group {
        push_lines(out, ' ', &old[pos..h.old_bytes.start]);
        push_lines(out, '-', &old[h.old_bytes.clone()]);
        push_lines(out, '+', &new[h.new_bytes.clone()]);
        pos = h.old_bytes.end;
    }
    push_lines(out, ' ', &old[pos..post]);
}

fn push_lines(out: &mut String, marker: char, slice: &str) {
    for line in slice.split_inclusive('\n') {
        out.push(marker);
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str("\n\\ No newline at end of file\n");
        }
    }
}
