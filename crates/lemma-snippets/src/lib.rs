//! Snippet model with LuaSnip semantics (chunk-parsed bodies + trigger matching).

mod body;
mod def;
mod set;

pub use body::{Chunk, parse_body, with_indent};
pub use def::{Cond, SnippetDef};
pub use set::{Compiled, SnippetError, SnippetMatch, SnippetSet};
