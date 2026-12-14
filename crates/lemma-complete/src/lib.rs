//! Completion data and ranking for LaTeX (ARCHITECTURE §5).
//!
//! ```
//! use lemma_complete::{CompletionDb, CompletionRequest, Completer, Insert, WordList};
//! use lemma_snippets::SnippetSet;
//! use lemma_syntax::{Context, ProjectIndex};
//! let (db, sn, idx, w) = (CompletionDb::builtin(), SnippetSet::defaults(), ProjectIndex::default(), WordList::default());
//! let (mut cmp, mut out, ctx, line) = (Completer::new(), Vec::new(), Context::Math { display: false, env: None }, r"$x = \fr");
//! let req = CompletionRequest::new(&ctx, line);
//! cmp.complete(&db, &sn, &idx, &w, &req, &mut out);
//! assert_eq!((out[0].label.as_str(), &line[req.replace_start()..]), (r"\frac", r"\fr"));
//! assert!(matches!(out[0].insert, Insert::Snippet(_)));
//! cmp.record_accepted(&out[0].label);
//! ```

mod complete;
mod db;
#[rustfmt::skip]
mod generated;
mod request;
mod tables;
mod text;
mod words;

pub use complete::{Completer, MAX_ITEMS};
pub use db::{CompletionDb, document_class};
pub use request::CompletionRequest;
pub use tables::glyph_for;
pub use words::WordList;

use lemma_snippets::Chunk;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Any,
    MathOnly,
    TextOnly,
}

#[derive(Clone, Copy, Debug)]
pub struct CmdEntry {
    pub name: &'static str,
    pub snippet: &'static str,
    pub mode: Mode,
    pub package: &'static str,
    pub glyph: Option<char>,
}

#[derive(Clone, Copy, Debug)]
pub struct EnvEntry {
    pub name: &'static str,
    pub body: &'static str,
    pub math: bool,
    pub package: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Command,
    Environment,
    Snippet,
    Label,
    Citation,
    File,
    Package,
    UserMacro,
    Word,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Insert {
    Text(String),
    Snippet(Vec<Chunk>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub label: String,
    pub insert: Insert,
    pub kind: ItemKind,
    pub detail: Option<String>,
    pub glyph: Option<char>,
    pub score: i32,
}
