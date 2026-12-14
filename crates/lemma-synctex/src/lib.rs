//! SyncTeX for Lemma: safe wrapper over libsynctex 2.0 (bp, top-left origin, 1-based pages).
#![warn(missing_docs)]

mod ffi;
mod inputs;
mod scanner;

pub use scanner::Scanner;
use std::path::PathBuf;

/// A rectangle in the PDF produced by a source line: `(h, v_top, width, height)` in bp.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SyncBox {
    /// 1-based page number.
    pub page: u32,
    /// Left edge in bp.
    pub h: f32,
    /// Top edge in bp from the top of the page.
    pub v_top: f32,
    /// Width in bp (non-negative).
    pub width: f32,
    /// Height in bp (ascent + descent).
    pub height: f32,
}

/// A source location found by inverse search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncTarget {
    /// Source file path.
    pub file: PathBuf,
    /// 1-based line number.
    pub line: u32,
}
