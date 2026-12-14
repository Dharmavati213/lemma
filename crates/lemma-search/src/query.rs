//! Search [`Query`] and compiled line-by-line [`Matcher`] (`rg --crlf` semantics).
use memchr::memmem::Finder;
use regex::{Regex, RegexBuilder};
use std::{
    fmt,
    ops::{ControlFlow, Range},
};

crate::defs! {
    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Query { pub pattern: String, pub regex: bool, pub case_sensitive: bool, pub whole_word: bool }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct LineHits { pub line: u32, pub span: Range<usize>, pub ranges: Vec<Range<usize>> }
    #[derive(Clone, Debug)]
    pub struct Matcher { query: Query, engine: Engine, sees_crlf: bool }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum QueryError { Empty, Invalid(String) }
    #[derive(Clone, Debug)]
    enum Engine { Never, Literal(Box<Finder<'static>>), PlainRegex(Regex), Regex { line: Regex, text: Option<Regex> } }
}

impl Query {
    pub fn plain(p: impl Into<String>) -> Self {
        Self {
            pattern: p.into(),
            ..Self::default()
        }
    }
    pub fn regex(p: impl Into<String>) -> Self {
        Self {
            pattern: p.into(),
            regex: true,
            case_sensitive: true,
            whole_word: false,
        }
    }
    pub fn matcher(&self) -> Result<Matcher, QueryError> {
        if self.pattern.is_empty() {
            return Err(QueryError::Empty);
        }
        let sees_crlf = if self.regex {
            names_line_break(&self.pattern)
        } else {
            self.pattern.contains(['\r', '\n'])
        };
        let wrap = |b: &str| {
            if self.whole_word {
                format!(r"\b{{start-half}}(?:{b})\b{{end-half}}")
            } else {
                b.into()
            }
        };
        let build = |pat: &str, ml, crlf| {
            RegexBuilder::new(pat)
                .case_insensitive(!self.case_sensitive)
                .multi_line(ml)
                .crlf(crlf)
                .build()
                .map_err(|e| QueryError::Invalid(error_message(&e)))
        };
        let engine = if !self.regex {
            if self.pattern.contains('\n') {
                Engine::Never
            } else if self.case_sensitive && !self.whole_word {
                Engine::Literal(Box::new(Finder::new(self.pattern.as_bytes()).into_owned()))
            } else {
                Engine::PlainRegex(build(&wrap(&regex::escape(&self.pattern)), false, false)?)
            }
        } else {
            let pat = wrap(&self.pattern);
            let line = build(&pat, false, false)?;
            let text = (!anchors_haystack(&self.pattern))
                .then(|| build(&pat, true, !sees_crlf))
                .transpose()?;
            Engine::Regex { line, text }
        };
        Ok(Matcher {
            query: self.clone(),
            engine,
            sees_crlf,
        })
    }
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the search text is empty",
            Self::Invalid(m) => m,
        })
    }
}
impl std::error::Error for QueryError {}

fn error_message(e: &regex::Error) -> String {
    let t = e.to_string();
    let last = t
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("invalid regular expression")
        .trim();
    let mut cs = last.strip_prefix("error: ").unwrap_or(last).chars();
    cs.next().map_or_else(
        || "Invalid regular expression".into(),
        |c| c.to_uppercase().chain(cs).collect(),
    )
}

fn anchors_haystack(mut r: &str) -> bool {
    if r.contains(r"\A") || r.contains(r"\z") {
        return true;
    }
    while let Some(i) = r.find("(?") {
        let f = &r[i + 2..];
        let seg = &f[..f.find([':', ')']).unwrap_or(f.len())];
        let (set, unset) = seg.split_once('-').unwrap_or((seg, ""));
        if unset.contains('m') || set.contains('R') {
            return true;
        }
        r = f;
    }
    false
}

fn names_line_break(mut r: &str) -> bool {
    let mut cls = Vec::new();
    while let Some(c) = r.chars().next() {
        r = &r[c.len_utf8()..];
        let hit = match c {
            '\r' | '\n' => true,
            '[' => {
                let neg = r.starts_with('^');
                r = r.strip_prefix('^').unwrap_or(r);
                r = r.strip_prefix(']').unwrap_or(r);
                cls.push(neg);
                continue;
            }
            ']' => {
                cls.pop();
                continue;
            }
            '\\' => {
                let Some(e) = r.chars().next() else { break };
                r = &r[e.len_utf8()..];
                matches!(e, 'r' | 'n')
                    || (matches!(e, 'x' | 'u' | 'U') && {
                        let n = match e {
                            'x' => 2,
                            'u' => 4,
                            _ => 8,
                        };
                        let d = r.strip_prefix('{').map_or_else(
                            || r.get(..n).unwrap_or(""),
                            |b| b.split('}').next().unwrap_or(""),
                        );
                        matches!(u32::from_str_radix(d.trim(), 16), Ok(0x0a | 0x0d))
                    })
            }
            _ => false,
        };
        if hit && cls.iter().filter(|&&neg| neg).count().is_multiple_of(2) {
            return true;
        }
    }
    false
}

fn trim_crlf(b: &[u8], s: usize, e: usize, crlf: bool) -> usize {
    e - usize::from(!crlf && e > s && b[e - 1] == b'\r' && b.get(e) == Some(&b'\n'))
}

fn emit_single_pass(
    b: &[u8],
    crlf: bool,
    ms: impl Iterator<Item = Range<usize>>,
    mut f: impl FnMut(LineHits) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let (mut at, mut ln, mut cur) = (0usize, 0u32, None::<LineHits>);
    for m in ms {
        if let Some(h) = &mut cur
            && m.start < h.span.end
        {
            h.ranges.push(m.start - h.span.start..m.end - h.span.start);
            continue;
        }
        if let Some(h) = cur.take() {
            f(h)?;
        }
        let s = memchr::memrchr(b'\n', &b[at..m.start]).map_or(at, |i| at + i + 1);
        let re = memchr::memchr(b'\n', &b[m.end..]).map_or(b.len(), |i| m.end + i);
        ln += memchr::memchr_iter(b'\n', &b[at..s]).count() as u32;
        at = s;
        let r = m.start - s..m.end - s;
        cur = Some(LineHits {
            line: ln,
            span: s..trim_crlf(b, s, re, crlf),
            ranges: vec![r],
        });
    }
    if let Some(h) = cur {
        f(h)?;
    }
    ControlFlow::Continue(())
}

fn walk_regex_lines(
    text: &str,
    tre: Option<&Regex>,
    crlf: bool,
    mut f: impl FnMut(u32, Range<usize>, Option<Range<usize>>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let (b, mut cnt, mut ln, mut at) = (text.as_bytes(), 0usize, 0u32, 0usize);
    match tre {
        Some(re) => {
            while at <= text.len() {
                let Some(m) = re.find_at(text, at) else { break };
                let s = memchr::memrchr(b'\n', &b[..m.start()]).map_or(0, |i| i + 1);
                if s == text.len() && s > 0 {
                    break;
                }
                let e =
                    memchr::memchr(b'\n', &b[m.start()..]).map_or(text.len(), |i| m.start() + i);
                ln += memchr::memchr_iter(b'\n', &b[cnt..s]).count() as u32;
                cnt = s;
                f(ln, s..trim_crlf(b, s, e, crlf), Some(m.range()))?;
                at = e + 1;
            }
        }
        None => loop {
            let e = memchr::memchr(b'\n', &b[at..]).map_or(text.len(), |i| at + i);
            f(ln, at..trim_crlf(b, at, e, crlf), None)?;
            if e + 1 >= text.len() {
                break;
            }
            (at, ln) = (e + 1, ln + 1);
        },
    }
    ControlFlow::Continue(())
}

impl Matcher {
    pub fn query(&self) -> &Query {
        &self.query
    }
    pub(crate) fn regex(&self) -> Option<&Regex> {
        match &self.engine {
            Engine::PlainRegex(r) | Engine::Regex { line: r, .. } => Some(r),
            _ => None,
        }
    }
    pub(crate) fn ascii_literal_finder(&self) -> Option<&Finder<'static>> {
        match &self.engine {
            Engine::Literal(f) if f.needle().is_ascii() => Some(f),
            _ => None,
        }
    }
    pub fn find_in_line<'a>(&'a self, line: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
        let mut lit = match &self.engine {
            Engine::Literal(f) => Some((&**f, line.as_bytes(), 0usize)),
            _ => None,
        };
        let mut re = self.regex().map(|r| r.find_iter(line));
        std::iter::from_fn(move || {
            if let Some((f, b, p)) = &mut lit {
                let s = *p + f.find(&b[*p..])?;
                *p = s + f.needle().len();
                return Some(s..*p);
            }
            re.as_mut()?.next().map(|m| m.range())
        })
    }
    pub(crate) fn for_each_regex_candidate(
        &self,
        t: &str,
        mut f: impl FnMut(u32, Range<usize>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        if let Engine::Regex { text: re, .. } = &self.engine {
            walk_regex_lines(t, re.as_ref(), self.sees_crlf, |l, s, _| f(l, s))?;
        }
        ControlFlow::Continue(())
    }
    pub fn for_each_line(
        &self,
        t: &str,
        mut f: impl FnMut(LineHits) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let b = t.as_bytes();
        match &self.engine {
            Engine::Never => ControlFlow::Continue(()),
            Engine::Literal(fd) => emit_single_pass(
                b,
                self.sees_crlf,
                fd.find_iter(b).map(|i| i..i + fd.needle().len()),
                f,
            ),
            Engine::PlainRegex(re) => {
                emit_single_pass(b, self.sees_crlf, re.find_iter(t).map(|m| m.range()), f)
            }
            Engine::Regex { line: lr, text: tr } => {
                walk_regex_lines(t, tr.as_ref(), self.sees_crlf, |line, span, first| {
                    let ranges = match first {
                        Some(m)
                            if !m.is_empty()
                                && m.end == span.end
                                && memchr::memchr(b'\r', &b[span.clone()]).is_none() =>
                        {
                            let r = m.start - span.start..m.end - span.start;
                            vec![r]
                        }
                        _ => lr.find_iter(&t[span.clone()]).map(|m| m.range()).collect(),
                    };
                    if ranges.is_empty() {
                        ControlFlow::Continue(())
                    } else {
                        f(LineHits { line, span, ranges })
                    }
                })
            }
        }
    }
    pub fn find_lines(&self, t: &str) -> Vec<LineHits> {
        let mut out = Vec::new();
        let _ = self.for_each_line(t, |h| {
            out.push(h);
            ControlFlow::Continue(())
        });
        out
    }
    pub fn count(&self, t: &str) -> usize {
        match &self.engine {
            Engine::Never => 0,
            Engine::Literal(f) => f.find_iter(t.as_bytes()).count(),
            Engine::PlainRegex(r) => r.find_iter(t).count(),
            Engine::Regex { line, text: tr } => {
                let mut n = 0;
                let _ = walk_regex_lines(t, tr.as_ref(), self.sees_crlf, |_, s, _| {
                    n += line.find_iter(&t[s]).count();
                    ControlFlow::Continue(())
                });
                n
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hits(q: &Query, t: &str) -> Vec<(u32, Vec<String>)> {
        q.matcher()
            .unwrap()
            .find_lines(t)
            .into_iter()
            .map(|h| {
                let l = &t[h.span.clone()];
                (
                    h.line,
                    h.ranges.iter().map(|r| l[r.clone()].into()).collect(),
                )
            })
            .collect()
    }
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|&x| x.into()).collect()
    }
    #[test]
    fn query_matching_anchors_crlf_and_counts() {
        let (t, crlf) = ("a.b A.B\nxab\n\n(a.b)\n", "a  \r\nb\t\r\n\r\nc\r");
        let wt =
            "a \\alpha b\nx\\alpha y\n\\alphax\nfoo_bar foo\n(foo) -foo- foo1\nαfoo βfoo foo\n";
        let cs = |p| Query {
            case_sensitive: true,
            ..Query::plain(p)
        };
        let ww = |p| Query {
            whole_word: true,
            ..Query::plain(p)
        };
        macro_rules! chk { ($($q:expr, $t:expr => [$(($l:expr, [$($v:literal),*])),*];)*) => {
            $(assert_eq!(hits(&$q, $t), vec![$(($l, s(&[$($v),*]))),*]);)*
        }; }
        chk! {
            Query::plain("a.b"), t => [(0, ["a.b", "A.B"]), (3, ["a.b"])]; cs("a.b"), t => [(0, ["a.b"]), (3, ["a.b"])];
            cs("a\nb"), "a\nb" => []; ww("\\alpha"), wt => [(0, ["\\alpha"])];
            ww("foo"), wt => [(3, ["foo"]), (4, ["foo", "foo"]), (5, ["foo"])]; ww("(foo)"), wt => [(4, ["(foo)"])];
            Query::regex(r"b\s*c"), "ab\ncd\r\nef" => []; Query::plain("b\t\r"), crlf => [(1, ["b\t\r"])];
            Query::regex("^c"), "ab\ncd\r\nef" => [(1, ["c"])]; Query::regex("d$"), "ab\ncd\r\nef" => [(1, ["d"])];
            Query::regex(r"d\r$"), "ab\ncd\r\nef" => [(1, ["d\r"])]; Query::regex(r"\Aa"), "ab\nab\n" => [(0, ["a"]), (1, ["a"])];
            Query::regex(r"b\z"), "ab\nab\n" => [(0, ["b"]), (1, ["b"])]; Query::regex(r"(?-m)^a"), "ab\nab\n" => [(0, ["a"]), (1, ["a"])];
            Query::regex(r"(?R)\r$"), "a\r\nb\r\nc" => [(0, ["\r"]), (1, ["\r"])]; Query::regex(r"(?sR:.)$"), "a\r\nb" => [(0, ["a"]), (1, ["b"])];
            Query::regex("^"), "x\n\ny" => [(0, [""]), (1, [""]), (2, [""])]; Query::regex("a*"), "baaa" => [(0, ["", "aaa"])];
            Query::regex("^$"), "" => [(0, [""])]; Query::regex("^"), "x\n" => [(0, [""])]; Query::regex("^$"), "x\n\n" => [(1, [""])];
            Query::regex(r"\s*$"), "x\r\n" => [(0, [""])]; Query::regex(r"(?-m)$"), "x\n" => [(0, [""])];
            Query::regex(r"\s+$"), crlf => [(0, ["  "]), (1, ["\t"]), (3, ["\r"])]; Query::regex(r".$"), crlf => [(0, [" "]), (1, ["\t"]), (3, ["\r"])];
            Query::regex(r"\s+\r$"), crlf => [(0, ["  \r"]), (1, ["\t\r"])]; Query::regex(r"[^\n]+$"), crlf => [(0, ["a  "]), (1, ["b\t"]), (3, ["c\r"])];
            Query::regex(r"[^\r\n]+$"), crlf => [(0, ["a  "]), (1, ["b\t"])]; Query::regex(r"\x0D"), crlf => [(0, ["\r"]), (1, ["\r"]), (2, ["\r"]), (3, ["\r"])];
        }
        assert!(
            anchors_haystack(r"(?s-m:x)")
                && anchors_haystack(r"(?R)x")
                && !anchors_haystack(r"(?i-R)x")
        );
        let yes = r"\r|a\n|[\r]|\x0d|\x{D}|\u000D|\U0000000a|[^\n]\r|[]\n]|[^[^\n]]";
        let no = r"\s+$|.|\\r|\x0b|\x{dd}|[^a]|[^\n]|%[^\r\n]*$|[^]\n]|[a[^\n]]";
        assert!(
            names_line_break("\r")
                && yes.split('|').all(names_line_break)
                && !no.split('|').any(names_line_break)
        );
        assert_eq!(Query::plain("").matcher().unwrap_err(), QueryError::Empty);
        assert_eq!(
            Query::regex("(foo").matcher().unwrap_err(),
            QueryError::Invalid("Unclosed group".into())
        );
        assert_eq!(
            Query::plain("straße")
                .matcher()
                .unwrap()
                .count("STRASSE Straße STRAẞE"),
            2
        );
        assert_eq!(cs("aa").matcher().unwrap().count("aaa\naa"), 2);
    }
}
