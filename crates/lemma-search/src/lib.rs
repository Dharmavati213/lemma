//! Project search and replace (GUI-free, `rg`-compatible line matching).

macro_rules! defs {
    () => {};
    ($(#[$m:meta])* $v:vis enum $n:ident { $($b:tt)* } $($r:tt)*) => { $(#[$m])* $v enum $n { $($b)* } defs!($($r)*); };
    ($(#[$m:meta])* $v:vis struct $n:ident $(<$lt:lifetime>)? { $($fv:vis $f:ident: $t:ty),* $(,)? } $($r:tt)*) => {
        $(#[$m])* $v struct $n $(<$lt>)? { $($fv $f: $t),* } defs!($($r)*);
    };
}
pub(crate) use defs;

mod query;
mod replace;
mod search;

pub use query::{LineHits, Matcher, Query, QueryError};
pub use replace::{Hit, Replacement, Template, apply, plan_replace, preview};
pub use search::{Event, FileMatches, Limits, LineMatch, Scope, Search, Searcher, Summary};
