//! Small shared text utilities for TeX lines.
pub fn comment_start(line: &str) -> Option<usize> {
    let mut bs = 0usize;
    for (i, b) in line.bytes().enumerate() {
        match b {
            b'\\' => bs += 1,
            b'%' if bs.is_multiple_of(2) => return Some(i),
            _ => bs = 0,
        }
    }
    None
}
pub fn strip_comment(line: &str) -> &str {
    comment_start(line).map_or(line, |at| &line[..at])
}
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
    fn text_helpers() {
        macro_rules! chk { ($($l:literal => $s:expr, $r:literal;)*) => { $(assert_eq!((comment_start($l), strip_comment($l)), ($s, $r));)* }; }
        chk! {
            "hello world" => None, "hello world"; "% full" => Some(0), ""; "x + y % n" => Some(6), "x + y ";
            r"50\% of x" => None, r"50\% of x"; r"50\% % n" => Some(5), r"50\% "; r"a\\% c" => Some(3), r"a\\";
            r"a\\\% t % r" => Some(8), r"a\\\% t "; "Ünï % u" => Some(6), "Ünï ";
        }
        assert!(
            [r"\", r"\\\", r"foo\"]
                .into_iter()
                .all(ends_with_unescaped_backslash)
        );
        assert!(
            ![r"", "abc", r"\\", r"\\\\", r"foo\\", r"\a"]
                .into_iter()
                .any(ends_with_unescaped_backslash)
        );
    }
}
