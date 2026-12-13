//! Small shared text utilities for TeX lines.

/// The byte offset of the `%` that starts a TeX comment in `line`, if any (`\%` is a literal
/// percent sign; `\\%` is a line break followed by a comment).
pub fn comment_start(line: &str) -> Option<usize> {
    let mut backslashes = 0usize;
    for (i, b) in line.bytes().enumerate() {
        match b {
            b'\\' => backslashes += 1,
            b'%' if backslashes.is_multiple_of(2) => return Some(i),
            _ => backslashes = 0,
        }
    }
    None
}

/// Returns `line` up to its first unescaped `%` comment delimiter, or the whole line if none.
pub fn strip_comment(line: &str) -> &str {
    comment_start(line).map_or(line, |at| &line[..at])
}

/// Whether `s` ends with an unescaped backslash (`\` is true, `\\` is false, `\\\` is true).
pub fn ends_with_unescaped_backslash(s: &str) -> bool {
    !s.bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count()
        .is_multiple_of(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_start_handles_escapes_and_line_breaks() {
        assert_eq!(comment_start("hello world"), None);
        assert_eq!(comment_start("% full line"), Some(0));
        assert_eq!(comment_start("x + y % note"), Some(6));
        assert_eq!(comment_start(r"50\% of x"), None);
        assert_eq!(comment_start(r"50\% of x % note"), Some(10));
        assert_eq!(comment_start(r"a\\% comment"), Some(3));
        assert_eq!(comment_start(r"a\\\% still text % real"), Some(17));
        assert_eq!(comment_start("Ünï % utf8"), Some(6));
    }

    #[test]
    fn strip_comment_slices_at_comment_start() {
        assert_eq!(strip_comment("no comment"), "no comment");
        assert_eq!(strip_comment("% all comment"), "");
        assert_eq!(strip_comment("code % trailing"), "code ");
        assert_eq!(strip_comment(r"50\% % real"), r"50\% ");
        assert_eq!(strip_comment(r"a\\% comment"), r"a\\");
    }

    #[test]
    fn ends_with_unescaped_backslash_counts_parity() {
        assert!(!ends_with_unescaped_backslash(""));
        assert!(!ends_with_unescaped_backslash("abc"));
        assert!(ends_with_unescaped_backslash(r"\"));
        assert!(!ends_with_unescaped_backslash(r"\\"));
        assert!(ends_with_unescaped_backslash(r"\\\"));
        assert!(!ends_with_unescaped_backslash(r"\\\\"));
        assert!(ends_with_unescaped_backslash(r"foo\"));
        assert!(!ends_with_unescaped_backslash(r"foo\\"));
        assert!(!ends_with_unescaped_backslash(r"\a"));
    }
}
