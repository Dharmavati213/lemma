//! Compiled snippet sets and LuaSnip-style trigger matching.
use crate::body::{self, Chunk};
use crate::def::{Cond, SnippetDef};
use lemma_syntax::Context;
use serde::Deserialize;
use std::{cmp::Reverse, fmt};

const DEFAULTS_TOML: &str = include_str!("../../../data/snippets.default.toml");

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnippetError {
    Toml(String),
    Body { trigger: String, msg: String },
    DefaultHasDollar { trigger: String },
}
impl fmt::Display for SnippetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toml(m) => write!(f, "invalid snippets file: {m}"),
            Self::Body { trigger, msg } => write!(f, "snippet `{trigger}`: {msg}"),
            Self::DefaultHasDollar { trigger: t } => {
                write!(f, "snippet `{t}`: a tab-stop default may not contain `$`")
            }
        }
    }
}
impl std::error::Error for SnippetError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnippetFile {
    #[serde(default)]
    snippet: Vec<SnippetDef>,
}
#[derive(Clone, Debug)]
pub struct Compiled {
    pub def: SnippetDef,
    pub chunks: Vec<Chunk>,
    pub alt: Option<Vec<Chunk>>,
}
#[derive(Debug)]
pub struct SnippetMatch<'a> {
    pub def: &'a SnippetDef,
    pub chunks: &'a [Chunk],
    pub trigger_len: usize,
    pub alt_chunks: Option<&'a [Chunk]>,
}
impl Compiled {
    fn new(mut def: SnippetDef) -> Result<Self, SnippetError> {
        for s in [&mut def.body].into_iter().chain(&mut def.if_undefined) {
            *s = s.replace("\r\n", "\n");
        }
        let berr = |msg: String| SnippetError::Body {
            trigger: def.trigger.clone(),
            msg,
        };
        let parse = |s: &str, k: &str| {
            body::parse(s).map_err(|e| match e {
                Ok(_) => SnippetError::DefaultHasDollar {
                    trigger: def.trigger.clone(),
                },
                Err(m) => berr(format!("{k}: {m}")),
            })
        };
        if def.trigger.is_empty() {
            return Err(berr("empty trigger".into()));
        }
        let chunks = parse(&def.body, "body")?;
        let req = "`if_undefined` needs a body that is a single control word such as `\\N`";
        let alt = match &def.if_undefined {
            None => None,
            Some(_) if def.required_macro().is_none() => return Err(berr(req.into())),
            Some(a) => Some(parse(a, "if_undefined")?),
        };
        Ok(Self { def, chunks, alt })
    }
    fn fits(&self, before: &str, ctx: Option<&Context>) -> bool {
        let prev = before.chars().next_back();
        let word =
            self.def.word_trig && prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let lb = !self.def.line_begin || before.chars().all(char::is_whitespace);
        prev != Some('\\')
            && !word
            && lb
            && ctx.is_none_or(|c| match self.def.context {
                Cond::Any => !matches!(c, Context::Comment | Context::Verbatim),
                Cond::Math => c.is_math(),
                Cond::Text => matches!(c, Context::Text | Context::TextInMath),
            })
    }
    fn to_match(&self, trigger_len: usize) -> SnippetMatch<'_> {
        let (def, chunks, alt_chunks) = (&self.def, &self.chunks[..], self.alt.as_deref());
        SnippetMatch {
            def,
            chunks,
            trigger_len,
            alt_chunks,
        }
    }
}

type Buckets = Box<[Vec<usize>; 129]>;
#[derive(Clone, Debug)]
pub struct SnippetSet(Vec<Compiled>, [Buckets; 2]);
impl SnippetSet {
    pub fn defaults() -> Self {
        Self::from_toml(DEFAULTS_TOML).expect("data/snippets.default.toml is valid")
    }
    fn from_items(items: Vec<Compiled>) -> Self {
        let mut bs: [Buckets; 2] =
            std::array::from_fn(|_| Box::new(std::array::from_fn(|_| Vec::new())));
        for (i, c) in items.iter().enumerate() {
            let s = usize::from(*c.def.trigger.as_bytes().last().unwrap()).min(128);
            bs[usize::from(c.def.auto)][s].push(i);
        }
        for v in bs.iter_mut().flat_map(|b| b.iter_mut()) {
            v.sort_unstable_by_key(|&i| {
                let d = &items[i].def;
                (Reverse(d.trigger.len()), Reverse(d.priority), i)
            });
        }
        Self(items, bs)
    }
    pub fn from_toml(src: &str) -> Result<Self, SnippetError> {
        let f: SnippetFile = toml::from_str(src).map_err(|e| SnippetError::Toml(e.to_string()))?;
        let items: Result<Vec<_>, _> = f.snippet.into_iter().map(Compiled::new).collect();
        Ok(Self::from_items(items?))
    }
    pub fn merged(defaults: Self, user: Self) -> Self {
        let (n, mut items) = (user.0.len(), user.0);
        for c in defaults.0 {
            let k = (&c.def.trigger, c.def.context, c.def.auto);
            if items[..n]
                .iter()
                .all(|u| (&u.def.trigger, u.def.context, u.def.auto) != k)
            {
                items.push(c);
            }
        }
        Self::from_items(items)
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn iter(&self) -> std::slice::Iter<'_, Compiled> {
        self.0.iter()
    }
    /// O(1) check whether any autosnippet trigger ends with `c`.
    pub fn has_auto_ending_with(&self, c: char) -> bool {
        let b = &self.1[1][if c.is_ascii() { c as usize } else { 128 }];
        !b.is_empty() && (c.is_ascii() || b.iter().any(|&i| self.0[i].def.trigger.ends_with(c)))
    }
    fn find_in(&self, auto: bool, line: &str, ctx: &Context) -> Option<SnippetMatch<'_>> {
        let b = &self.1[usize::from(auto)][usize::from(*line.as_bytes().last()?).min(128)];
        b.iter().find_map(|&i| {
            let c = &self.0[i];
            c.fits(line.strip_suffix(c.def.trigger.as_str())?, Some(ctx))
                .then(|| c.to_match(c.def.trigger.len()))
        })
    }
    pub fn auto_match(&self, line_before: &str, ctx: &Context) -> Option<SnippetMatch<'_>> {
        self.find_in(true, line_before, ctx)
    }
    pub fn exact_manual_match(&self, line_before: &str, ctx: &Context) -> Option<SnippetMatch<'_>> {
        self.find_in(false, line_before, ctx)
    }
    pub fn manual(&self, prefix: &str, line_before: &str, ctx: &Context) -> Vec<SnippetMatch<'_>> {
        let b = line_before.strip_suffix(prefix).unwrap_or(line_before);
        let mut out = Vec::new();
        for c in &self.0 {
            if !c.def.auto && c.def.trigger.starts_with(prefix) && c.fits(b, Some(ctx)) {
                out.push(c.to_match(prefix.len()));
            }
        }
        out.sort_by_key(|m| Reverse(m.def.priority));
        out
    }
    pub fn is_exact_line_begin_trigger(&self, prefix: &str, line_before: &str) -> bool {
        let b = line_before.strip_suffix(prefix).unwrap_or(line_before);
        let ok = |c: &Compiled| {
            !c.def.auto && c.def.line_begin && c.def.trigger == prefix && c.fits(b, None)
        };
        self.0.iter().any(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_and_buckets() {
        let def = SnippetSet::defaults();
        assert!(
            def.len() == 101 && def.has_auto_ending_with('f') && !def.has_auto_ending_with(' ')
        );
        let e = SnippetSet::from_toml("[[snippet]]\ntrigger='x'\nbody='${1:$}'").unwrap_err();
        assert_eq!(
            e.to_string(),
            "snippet `x`: a tab-stop default may not contain `$`"
        );
        let src = "\
[[snippet]]\ntrigger='sec'\nbody='low'\npriority=10
[[snippet]]\ntrigger='sec'\nbody='high'\npriority=50
[[snippet]]\ntrigger='ssec'\nbody='long'\npriority=1
[[snippet]]\ntrigger='lb'\nbody='lb'\nline_begin=true
[[snippet]]\ntrigger='mm'\nbody='m'\ncontext='math'
[[snippet]]\ntrigger='é'\nbody='su'\nword_trig=false
[[snippet]]\ntrigger='aé'\nbody='lu'\nword_trig=false
[[snippet]]\ntrigger='é'\nbody='sa'\nauto=true\nword_trig=false
[[snippet]]\ntrigger='aé'\nbody='la'\nauto=true\nword_trig=false\n";
        let set = SnippetSet::from_toml(src).unwrap();
        let (t, m) = (
            Context::Text,
            Context::Math {
                display: false,
                env: None,
            },
        );
        assert!(set.has_auto_ending_with('é') && !set.has_auto_ending_with('ö'));
        assert_eq!(set.auto_match("xaé", &t).unwrap().def.trigger, "aé");
        let chk = |l, ctx| set.exact_manual_match(l, ctx).map(|x| x.def.body.as_str());
        for (l, ctx, w) in [
            ("see sec", &t, Some("high")),
            ("ssec", &t, Some("long")),
            ("  lb", &t, Some("lb")),
            ("mm", &m, Some("m")),
            ("xaé", &t, Some("lu")),
            ("insec", &t, None),
            ("\\sec", &t, None),
            ("x lb", &t, None),
            ("mm", &t, None),
            ("sec", &Context::Comment, None),
        ] {
            assert_eq!(chk(l, ctx), w);
        }
        for ctx in [t, Context::TextInMath, m] {
            for c in def.iter() {
                let s = format!("  {}", c.def.trigger);
                let fast = def.exact_manual_match(&s, &ctx).map(|x| &x.def.trigger);
                let best = def
                    .iter()
                    .filter(|x| !x.def.auto && s.ends_with(&x.def.trigger))
                    .filter(|x| {
                        def.manual(&x.def.trigger, &s, &ctx)
                            .iter()
                            .any(|y| std::ptr::eq(y.def, &x.def))
                    })
                    .max_by_key(|x| (x.def.trigger.len(), x.def.priority))
                    .map(|x| &x.def.trigger);
                assert_eq!(fast, best);
            }
        }
    }
}
