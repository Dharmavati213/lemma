//! Agent-edit review model: hunks = diff(baseline, current). Pure; GUI mirrors buffer edits into it.

macro_rules! ret_if {
    ($c:expr) => {
        if $c {
            return;
        }
    };
    ($c:expr => $r:expr) => {
        if $c {
            return $r;
        }
    };
}
macro_rules! some_or {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return,
        }
    };
    ($e:expr => $r:expr) => {
        match $e {
            Some(v) => v,
            None => return $r,
        }
    };
}

mod diff;
mod edits;
mod review;
mod review_diff;
mod text;

use lemma_core::TextEdit;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::Range;
use std::path::PathBuf;

pub use edits::{EditError, minimal_edits, str_replace, unified_diff};
pub use review::FileReview;
pub use review_diff::{DiffLimit, LeftOut, review_diff};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct HunkId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Old,
    New,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WordSpan {
    pub side: Side,
    pub line: u32,
    pub bytes: Range<u32>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub id: HunkId,
    pub base_lines: Range<u32>,
    pub cur_lines: Range<u32>,
    pub cur_bytes: Range<usize>,
    pub base_bytes: Range<usize>,
    pub old_text: String,
    pub words: Vec<WordSpan>,
    pub user_touched: bool,
    pub turns: Vec<u32>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditClass {
    Outside,
    Inside(HunkId),
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewEvent {
    Accepted {
        lines: Range<u32>,
    },
    Rejected {
        lines: Range<u32>,
        proposed: String,
        kept: String,
    },
    UserEditedInHunk {
        lines: Range<u32>,
    },
    UndoneByUser {
        lines: Range<u32>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewError {
    NoSuchHunk(HunkId),
    Stale,
}
impl fmt::Display for ReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSuchHunk(id) => write!(f, "no hunk with id {:016x}", id.0),
            Self::Stale => f.write_str("review is out of sync with the buffer"),
        }
    }
}
impl std::error::Error for ReviewError {}
#[derive(Debug, PartialEq, Eq)]
pub enum UndoAction {
    Unaccepted,
    Edits(Vec<TextEdit>),
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HunkDelta {
    pub added: Vec<HunkId>,
    pub removed: Vec<HunkId>,
    pub changed: Vec<HunkId>,
}
impl HunkDelta {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedReview {
    #[serde(with = "path_serde")]
    pub path: PathBuf,
    pub baseline: String,
    pub current_hash: u64,
    pub created_unix: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attribution: Vec<TurnRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hunks: Vec<PersistedHunk>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turn_edits: Vec<TurnEdit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_turn_edits: Vec<TurnRange>,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnEdit {
    pub turn: u32,
    pub bytes: Range<usize>,
    pub before: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnRange {
    pub turn: u32,
    pub bytes: Range<usize>,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PersistedHunk {
    pub cur_bytes: Range<usize>,
    pub occurrence: u64,
    pub user_touched: bool,
}

mod path_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::path::{Path, PathBuf};
    pub fn serialize<S: Serializer>(path: &Path, s: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(t) => s.serialize_str(t),
            #[cfg(unix)]
            None => s.collect_seq(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str())),
            #[cfg(not(unix))]
            None => s.serialize_str(&path.to_string_lossy()),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Text(String),
            Bytes(Vec<u8>),
        }
        Ok(match Repr::deserialize(d)? {
            Repr::Text(t) => PathBuf::from(t),
            #[cfg(unix)]
            Repr::Bytes(b) => {
                PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(b))
            }
            #[cfg(not(unix))]
            Repr::Bytes(b) => PathBuf::from(String::from_utf8_lossy(&b).into_owned()),
        })
    }
}
