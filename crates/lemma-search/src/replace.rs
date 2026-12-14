//! Replacement [`Template`] parsing/expansion and per-line [`plan_replace`].
use crate::query::Matcher;
use std::ops::{ControlFlow, Range};

crate::defs! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Template { chunks: Vec<Chunk> }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Replacement { pub range: Range<usize>, pub text: String, pub line: u32, pub matches: usize }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Hit<'a> { pub line: u32, pub column: usize, pub text: &'a str }
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Chunk { Text(String), Group(usize) }
}

impl Template {
    pub fn new(m: &Matcher, tpl: &str) -> Self {
        let Some(re) = m.query().regex.then(|| m.regex()).flatten() else {
            return Self::literal(tpl);
        };
        Self::for_groups(tpl, re.captures_len(), |n| {
            re.capture_names().position(|x| x == Some(n))
        })
    }
    pub fn for_groups(tpl: &str, groups: usize, named: impl Fn(&str) -> Option<usize>) -> Self {
        let res = |s: &str| {
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                s.parse::<usize>().ok().filter(|&i| i < groups)
            } else {
                named(s).filter(|&i| !s.is_empty() && i < groups)
            }
        };
        let (mut chunks, mut text, mut rest) = (Vec::new(), String::new(), tpl);
        while let Some(d) = rest.find('$') {
            text.push_str(&rest[..d]);
            let aft = &rest[d + 1..];
            let parsed = if aft.starts_with('$') {
                text.push('$');
                Some((None, 1))
            } else if let Some(inn) = aft.strip_prefix('{') {
                inn.find('}')
                    .and_then(|c| res(&inn[..c]).map(|i| (Some(i), c + 2)))
            } else if aft.starts_with(|c: char| c.is_ascii_digit()) {
                let n = aft.bytes().take_while(u8::is_ascii_digit).count().min(2);
                res(&aft[..n])
                    .map(|i| (Some(i), n))
                    .or_else(|| res(&aft[..1]).map(|i| (Some(i), 1)))
            } else if aft.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                let n = aft
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                res(&aft[..n]).map(|i| (Some(i), n))
            } else {
                None
            };
            let (grp, used) = parsed.unwrap_or_else(|| {
                text.push('$');
                (None, 0)
            });
            if let Some(g) = grp {
                if !text.is_empty() {
                    chunks.push(Chunk::Text(std::mem::take(&mut text)));
                }
                chunks.push(Chunk::Group(g));
            }
            rest = &aft[used..];
        }
        text.push_str(rest);
        if !text.is_empty() {
            chunks.push(Chunk::Text(text));
        }
        Self { chunks }
    }
    pub fn literal(text: &str) -> Self {
        Self {
            chunks: (!text.is_empty())
                .then(|| Chunk::Text(text.into()))
                .into_iter()
                .collect(),
        }
    }
    pub fn is_literal(&self) -> bool {
        self.chunks.iter().all(|c| matches!(c, Chunk::Text(_)))
    }
    pub fn to_glib(&self) -> String {
        self.chunks
            .iter()
            .map(|c| match c {
                Chunk::Text(t) => t.replace('\\', "\\\\"),
                Chunk::Group(i) => format!("\\g<{i}>"),
            })
            .collect()
    }
    fn render(&self, grp: impl Fn(usize) -> String) -> String {
        self.chunks
            .iter()
            .map(|c| match c {
                Chunk::Text(t) => t.clone(),
                Chunk::Group(i) => grp(*i),
            })
            .collect()
    }
    fn lit(&self) -> Option<String> {
        self.is_literal().then(|| self.render(|_| String::new()))
    }
    fn caps(&self, c: &regex::Captures<'_>) -> String {
        self.render(|i| c.get(i).map_or_else(String::new, |m| m.as_str().into()))
    }
    pub fn expand(&self, m: &Matcher, line: &str, r: Range<usize>) -> String {
        if let Some(t) = self.lit() {
            return t;
        }
        m.regex()
            .and_then(|re| re.captures_at(line, r.start))
            .filter(|c| c.get(0).is_some_and(|x| x.range() == r))
            .map_or_else(String::new, |c| self.caps(&c))
    }
}

pub fn plan_replace(
    m: &Matcher,
    tpl: &Template,
    text: &str,
    mut keep: impl FnMut(&Hit<'_>) -> bool,
) -> Vec<Replacement> {
    let mut out = Vec::new();
    let mut run = |ln: u32, sp: Range<usize>, items: Vec<(Range<usize>, String)>| {
        let line = &text[sp.clone()];
        let ps: Vec<_> = items
            .into_iter()
            .filter(|(r, _)| {
                keep(&Hit {
                    line: ln,
                    column: r.start,
                    text: &line[r.clone()],
                })
            })
            .collect();
        let (Some(first), Some(last)) = (ps.first(), ps.last()) else {
            return;
        };
        let (s, e, mut new, mut at) = (first.0.start, last.0.end, String::new(), first.0.start);
        for (r, rep) in &ps {
            new.push_str(&line[at..r.start]);
            new.push_str(rep);
            at = r.end;
        }
        if new != line[s..e] {
            out.push(Replacement {
                range: sp.start + s..sp.start + e,
                text: new,
                line: ln,
                matches: ps.len(),
            });
        }
    };
    if let Some(lit) = tpl.lit() {
        let _ = m.for_each_line(text, |h| {
            run(
                h.line,
                h.span,
                h.ranges.into_iter().map(|r| (r, lit.clone())).collect(),
            );
            ControlFlow::Continue(())
        });
    } else if let Some(re) = m.regex() {
        let _ = m.for_each_regex_candidate(text, |l, sp| {
            let items = re
                .captures_iter(&text[sp.clone()])
                .filter_map(|c| Some((c.get(0)?.range(), tpl.caps(&c))))
                .collect();
            run(l, sp, items);
            ControlFlow::Continue(())
        });
    }
    out.reverse();
    out
}

pub fn preview(m: &Matcher, t: &Template, line: &str, rs: &[Range<usize>]) -> Vec<String> {
    rs.iter().map(|r| t.expand(m, line, r.clone())).collect()
}
pub fn apply(text: &str, edits: &[Replacement]) -> String {
    let mut out = text.to_owned();
    edits
        .iter()
        .for_each(|e| out.replace_range(e.range.clone(), &e.text));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::Query;
    fn rep(q: &Query, tpl: &str, text: &str) -> String {
        let m = q.matcher().unwrap();
        apply(
            text,
            &plan_replace(&m, &Template::new(&m, tpl), text, |_| true),
        )
    }
    #[test]
    fn replace_templates_glib_and_crlf() {
        let named = Query::regex(r"(?P<a>\w+)=(?P<b>\w+)");
        macro_rules! chk { ($($q:expr, $t:literal, $i:literal => $e:literal;)*) => { $(assert_eq!(rep(&$q, $t, $i), $e);)* }; }
        chk! {
            Query::plain("foo"), "$1\\textbf{x}", "a foo b FOO\nfoo" => "a $1\\textbf{x} b $1\\textbf{x}\n$1\\textbf{x}";
            Query::regex(r"\\emph\{([^}]*)\}"), r"\textit{$1}", r"a \emph{x}." => r"a \textit{x}.";
            named, "$b=$a", "x=y, p=q" => "y=x, q=p"; named, "${b}_${a}!", "x=y" => "y_x!";
            named, "$0;", "x=y" => "x=y;"; named, "$$", "x=y" => "$"; Query::regex(r"(a)(b)"), "$12", "ab" => "a2";
            Query::regex("$"), ";", "a\nb\n" => "a;\nb;\n"; Query::regex("^"), "% ", "a\n\nb\n" => "% a\n% \n% b\n";
            Query::plain("x"), "yy", "x\r\nax\r\n" => "yy\r\nayy\r\n"; Query::regex(r"\s+$"), "", "a  \r\nb\r\nlast " => "a\r\nb\r\nlast";
            Query::regex(r"%[^\n]*"), "", "a % 1\r\n" => "a \r\n"; Query::regex(r"\r$"), "", "a\r\nb\r\n" => "a\nb\n";
        }
        for tpl in ["$x$", "${x}", "$1", "$", "${", "$ "] {
            assert_eq!(
                rep(&Query::regex(r"\bvar\b"), tpl, "a var b"),
                format!("a {tpl} b")
            );
        }
        let g = Template::for_groups(r"\textbf{$1}-$b-$0-$$-$12-$x$", 3, |n| {
            (n == "b").then_some(2)
        })
        .to_glib();
        assert_eq!(
            g,
            r"\\textbf{\g<1>}-\g<2>-\g<0>- $-\g<1>2-$x$".replace("- $", "-$")
        );
        assert_eq!(Template::for_groups("$z", 1, |_| Some(4)).to_glib(), "$z");
        assert_eq!(
            Template::new(&named.matcher().unwrap(), "$b=$a$c").to_glib(),
            r"\g<2>=\g<1>$c"
        );
        let (m, mk) = (
            Query::plain("a").matcher().unwrap(),
            |range, text: &str, line, matches| Replacement {
                range,
                text: text.into(),
                line,
                matches,
            },
        );
        let t = Template::new(&m, "b");
        assert_eq!(
            plan_replace(&m, &t, "a a\nx\naxa\n", |_| true),
            [mk(6..9, "bxb", 2, 2), mk(0..3, "b b", 0, 2)]
        );
        let flt = plan_replace(&m, &t, "a a\nx\naxa\n", |h| !(h.line == 2 && h.column == 0));
        assert_eq!(apply("a a\nx\naxa\n", &flt), "b b\nx\naxb\n");
        assert!(plan_replace(&m, &Template::new(&m, "a"), "a a\n", |_| true).is_empty());
        let m2 = Query::regex(r"(\w)(\d)").matcher().unwrap();
        let (t2, rs) = (
            Template::new(&m2, "$2$1"),
            m2.find_in_line("a1 b2").collect::<Vec<_>>(),
        );
        assert!(
            preview(&m2, &t2, "a1 b2", &rs) == ["1a", "2b"]
                && !t2.is_literal()
                && Template::new(&m2, "x$9").is_literal()
        );
    }
}
