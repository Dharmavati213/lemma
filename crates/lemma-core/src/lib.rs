//! Shared GUI-free types for Lemma.
//!
//! Conventions used throughout the workspace:
//! - text positions are **UTF-8 byte offsets** into the document text;
//! - lines are 0-based here and 1-based only in the UI, diagnostics and MCP;
//! - a line ends at `'\n'`, so a text has `'\n'`-count + 1 lines (the same as `GtkTextBuffer`,
//!   except that GTK also ends a line at a lone `'\r'` and at U+2029).

mod diagnostic;
mod edit;
mod hash;
pub mod heap;
mod line_index;
pub mod path;
#[cfg(windows)]
mod poppler_exports;
pub mod process;
mod project_root;
pub mod text;

pub use diagnostic::{DiagSource, Diagnostic, Severity};
pub use edit::{Origin, TextEdit, apply_all};
pub use hash::fnv1a64;
pub use line_index::LineIndex;
pub use project_root::{PathError, ProjectRoot, agent_path, agent_text, canonicalize};
pub use text::{comment_start, ends_with_unescaped_backslash, strip_comment};

/// Reads up to `max_bytes` from the start of the regular file at `path` as lossy UTF-8.
/// Opens non-blocking on Unix so named pipes (FIFOs) never block, and rejects non-regular files
/// such as devices (`/dev/zero`).
pub fn read_regular_prefix(path: &std::path::Path, max_bytes: u64) -> Option<String> {
    use std::io::Read as _;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Extracts a human-readable message from a panic payload (from [`std::panic::catch_unwind`] or
/// [`std::thread::JoinHandle::join`]).
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string payload")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_message_extracts_str_string_and_fallback() {
        let s: Box<dyn std::any::Any + Send> = Box::new("static boom");
        assert_eq!(panic_message(s.as_ref()), "static boom");
        let owned: Box<dyn std::any::Any + Send> = Box::new(String::from("owned boom"));
        assert_eq!(panic_message(owned.as_ref()), "owned boom");
        let other: Box<dyn std::any::Any + Send> = Box::new(42u32);
        assert_eq!(panic_message(other.as_ref()), "non-string payload");
    }
}
