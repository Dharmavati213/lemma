//! Shared GUI-free types for Lemma (UTF-8 byte offsets, 0-based lines).

macro_rules! pub_types {
    () => {};
    ($(#[$m:meta])* pub enum $n:ident { $($b:tt)* } $($r:tt)*) => { $(#[$m])* pub enum $n { $($b)* } pub_types!($($r)*); };
    ($(#[$m:meta])* pub struct $n:ident { $($fv:vis $f:ident : $t:ty),* $(,)? } $($r:tt)*) => { $(#[$m])* pub struct $n { $($fv $f: $t),* } pub_types!($($r)*); };
}
macro_rules! getters {
    ($($f:ident $(<$($lt:lifetime),*>)? (&$s:ident $(, $a:ident: $at:ty)*) -> $r:ty => $e:expr;)*) => {
        $(pub fn $f $(<$($lt),*>)? (&$s $(, $a: $at)*) -> $r { $e })*
    };
}
pub(crate) use {getters, pub_types};

pub mod heap;
mod line_index;
pub mod path;
#[cfg(windows)]
mod poppler_exports;
pub mod process;
mod project_root;
pub mod text;

pub use line_index::LineIndex;
pub use project_root::{PathError, ProjectRoot, agent_path, agent_text, canonicalize};
pub use text::{comment_start, ends_with_unescaped_backslash, strip_comment};

use serde::{Deserialize, Serialize};
use std::{ops::Range, path::PathBuf};

pub_types! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    pub enum Severity { Error, Warning, BadBox, Info }
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum DiagSource { Tex, Biber, Bibtex, Lint, Labels }
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Diagnostic { pub path: PathBuf, pub line: Option<u32>, pub severity: Severity, pub message: String, pub context: Option<String>, pub source: DiagSource }
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct TextEdit { pub range: Range<usize>, pub text: String }
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Origin { #[default] User, History, Agent { call: u64 }, Review, Reload }
}

impl TextEdit {
    pub fn insert(at: usize, text: impl Into<String>) -> Self {
        Self {
            range: at..at,
            text: text.into(),
        }
    }
    pub fn delete(range: Range<usize>) -> Self {
        Self {
            range,
            text: String::new(),
        }
    }
    pub fn apply(&self, s: &mut String) {
        s.replace_range(self.range.clone(), &self.text);
    }
    pub fn delta(&self) -> isize {
        self.text.len() as isize - self.range.len() as isize
    }
}
pub fn apply_all(s: &mut String, edits: &[TextEdit]) {
    debug_assert!(
        edits.windows(2).all(|w| w[1].range.end <= w[0].range.start),
        "edits must be descending: {edits:?}"
    );
    edits.iter().for_each(|e| e.apply(s));
}
pub fn fnv1a64(parts: &[&[u8]]) -> u64 {
    let step = |h: u64, b: u8| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    parts
        .iter()
        .enumerate()
        .fold(0xcbf2_9ce4_8422_2325, |h, (i, p)| {
            p.iter()
                .fold(if i > 0 { step(h, 0xff) } else { h }, |h, &b| step(h, b))
        })
}
pub fn read_regular_prefix(path: &std::path::Path, max_bytes: u64) -> Option<String> {
    use std::io::Read as _;
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NONBLOCK);
    let f = o
        .open(path)
        .ok()
        .filter(|f| f.metadata().is_ok_and(|m| m.is_file()))?;
    let mut b = Vec::new();
    f.take(max_bytes).read_to_end(&mut b).ok()?;
    Some(String::from_utf8_lossy(&b).into_owned())
}
pub fn panic_message(p: &(dyn std::any::Any + Send)) -> &str {
    p.downcast_ref::<&str>()
        .copied()
        .or_else(|| p.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string payload")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn core_types_edits_hash_and_panic_message() {
        let (own, rep) = (String::from("owned"), |range, t: &str| TextEdit {
            range,
            text: t.into(),
        });
        let mut sv = vec![
            Severity::Info,
            Severity::BadBox,
            Severity::Error,
            Severity::Warning,
        ];
        sv.sort();
        macro_rules! eq { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        eq! {
            (panic_message(&"static boom"), panic_message(&own), panic_message(&42u32)) => ("static boom", "owned", "non-string payload");
            sv => [Severity::Error, Severity::Warning, Severity::BadBox, Severity::Info];
            fnv1a64(&[b""]) => 0xcbf29ce484222325; fnv1a64(&[]) => 0xcbf29ce484222325;
            fnv1a64(&[b"a"]) => 0xaf63dc4c8601ec8c; fnv1a64(&[b"foobar"]) => 0x85944171f73967e8;
            fnv1a64(&[b"ab", b"c"]) => 0xfdf3a083ef9bc024; fnv1a64(&[b"a", b"bc"]) => 0xd2b3f5819298d9d6;
            TextEdit::insert(3, "xy") => rep(3..3, "xy"); TextEdit::delete(1..4) => rep(1..4, "");
            TextEdit::insert(0, "abc").delta() => 3; TextEdit::delete(2..7).delta() => -5;
            rep(0..2, "∑").delta() => 1; Origin::default() => Origin::User;
        }
        assert!(
            fnv1a64(&[b"abc"]) != fnv1a64(&[b"ab", b"c"])
                && fnv1a64(&[b"x", b""]) != fnv1a64(&[b"", b"x"])
        );
        let (mut s, mut mb, mut a, mut adj) = (
            String::from("hello world"),
            String::from("aé∑b"),
            String::from("0123456789"),
            String::from("abc"),
        );
        [
            TextEdit::insert(5, ","),
            TextEdit::delete(0..7),
            rep(0..1, "W"),
        ]
        .iter()
        .for_each(|e| e.apply(&mut s));
        rep(1..6, "–").apply(&mut mb);
        apply_all(
            &mut a,
            &[
                TextEdit::insert(10, "!"),
                rep(6..8, "six-seven"),
                TextEdit::delete(2..4),
                TextEdit::insert(0, ">"),
            ],
        );
        apply_all(
            &mut adj,
            &[TextEdit::insert(2, "X"), TextEdit::delete(1..2)],
        );
        assert_eq!(
            (&*s, &*mb, &*a, &*adj),
            ("World", "a–b", ">0145six-seven89!", "aXc")
        );
    }
    #[test]
    #[should_panic]
    fn apply_inside_char_panics() {
        TextEdit::insert(1, "x").apply(&mut String::from("é"));
    }
    #[test]
    #[should_panic(expected = "descending")]
    #[cfg(debug_assertions)]
    fn apply_all_rejects_ascending() {
        apply_all(
            &mut String::from("abcdef"),
            &[TextEdit::delete(0..1), TextEdit::delete(3..4)],
        );
    }
}
