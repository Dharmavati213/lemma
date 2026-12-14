//! Formula discovery around a document point using `lemma_syntax::LineStates`.

use lemma_syntax::{Context, LineStates, Lines, Token, TokenKind};
use std::{borrow::Cow, ops::Range};

pub const MAX_LINES: u32 = 300;
pub const MAX_BYTES: usize = 32 * 1024;

crate::pub_types! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub struct Point { pub line: u32, pub col: u32 }
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub enum FormulaKind { Inline, Display, Environment(String) }
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub struct Formula { pub kind: FormulaKind, pub start: Point, pub end: Point, pub text: String, pub env: Option<String> }
}
impl Point {
    pub fn new(line: u32, col: u32) -> Self {
        Self { line, col }
    }
}
impl FormulaKind {
    pub fn is_block(&self) -> bool {
        !matches!(self, FormulaKind::Inline)
    }
}
impl Formula {
    pub fn contains(&self, p: Point) -> bool {
        self.start <= p && p < self.end
    }
}

pub fn find_formula(s: &LineStates, l: &impl Lines, at: Point, envs: &[String]) -> Option<Formula> {
    (at.line < l.line_count()).then_some(())?;
    let mut f = Finder(s, l, Vec::new());
    let (start, end, kind, env) = match (f.math(at), f.environment(at, envs)) {
        (Some(m), Some(e)) if e.0 <= m.0 && m.1 <= e.1 => e,
        (Some(m), _) => m,
        (None, Some(e)) => e,
        (None, None) => return None,
    };
    Some(Formula {
        kind,
        start,
        end,
        text: f.text(start, end)?,
        env,
    })
}

type Event = (Range<u32>, bool, bool, Context);
type Found = (Point, Point, FormulaKind, Option<String>);
struct Finder<'a, L: Lines>(&'a LineStates, &'a L, Vec<Token>);

fn mode(st: &LineStates, l: u32, text: &str, mut col: u32) -> Context {
    for _ in 0..8 {
        match st.context_at(l, text, col) {
            Context::CommandName { start } if start < col => col = start,
            Context::Arg { start, .. } if start > 0 && start - 1 < col => col = start - 1,
            c => return c,
        }
    }
    Context::Text
}

fn env_cmd(text: &str, start: u32) -> Option<(Range<u32>, &str)> {
    let r = text[start as usize + 1..].trim_start_matches(|c: char| c.is_ascii_alphabetic());
    let (n, after) = r
        .trim_start_matches([' ', '\t'])
        .strip_prefix('{')?
        .split_once('}')?;
    let n = n.trim();
    (!n.is_empty()).then_some((start..(text.len() - after.len()) as u32, n))
}

fn inside(st: &LineStates, l: u32, t: &str) -> bool {
    matches!(
        st.context_at(l, t, 0),
        Context::Math { .. } | Context::TextInMath | Context::Arg { .. }
    )
}

fn step(inc: bool, d: &mut u32) -> bool {
    if inc {
        *d += 1;
        false
    } else if *d > 0 {
        *d -= 1;
        false
    } else {
        true
    }
}

impl<L: Lines> Finder<'_, L> {
    fn evs<'a>(&mut self, l: u32, t: &str, at: u32, ev: &'a [Event]) -> Cow<'a, [Event]> {
        if l == at {
            Cow::Borrowed(ev)
        } else {
            Cow::Owned(self.math_events(l, t))
        }
    }

    fn math_events(&mut self, l: u32, text: &str) -> Vec<Event> {
        let b = text.as_bytes();
        if !b.iter().any(|&c| c == b'$' || c == b'\\') {
            return Vec::new();
        }
        self.2.clear();
        self.0.tokens(l, text, &mut self.2);
        let spec = |s: &[u8]| s.iter().any(|c| b"\\$%{}[]()".contains(c));
        let (st, mut out, mut prev) = (self.0, Vec::new(), None::<(u32, Context)>);
        let mut push = |r: Range<u32>| {
            let before = match &prev {
                Some((pe, c)) if *pe <= r.start && !spec(&b[*pe as usize..r.start as usize]) => {
                    c.clone()
                }
                _ => mode(
                    st,
                    l,
                    text,
                    if spec(&b[..r.start as usize]) {
                        r.start
                    } else {
                        0
                    },
                ),
            };
            let after = mode(st, l, text, r.end);
            prev = Some((r.end, after.clone()));
            let (open, oc, ic) = match (before.is_math(), after.is_math()) {
                (false, true) => (true, before, after),
                (true, false) => (false, after, before),
                _ => return,
            };
            out.push((r, open, oc == Context::TextInMath, ic));
        };
        for t in &self.2 {
            if t.kind == TokenKind::MathDelim {
                let (mut i, end) = (t.start as usize, (t.end as usize).min(b.len()));
                while i < end {
                    let two = b[i] == b'\\' || (b[i] == b'$' && i + 1 < end && b[i + 1] == b'$');
                    let stop = (i + 1 + usize::from(two)).min(end);
                    push(i as u32..stop as u32);
                    i = stop;
                }
            } else if matches!(t.kind, TokenKind::Begin | TokenKind::End)
                && let Some((r, _)) = env_cmd(text, t.start)
            {
                push(r);
            }
        }
        out
    }

    fn math(&mut self, at: Point) -> Option<Found> {
        let text = self.1.line(at.line);
        let raw = at.col.min(text.len() as u32);
        let events = self.math_events(at.line, &text);
        let col = if let Some(e) = events.iter().find(|e| e.0.start <= raw && raw < e.0.end) {
            if e.1 { e.0.end } else { e.0.start }
        } else {
            let h = mode(self.0, at.line, &text, raw);
            (h.is_math() || h == Context::TextInMath).then_some(raw)?
        };
        let (mut d, mut op) = (0u32, None);
        for l in (at.line.saturating_sub(MAX_LINES)..=at.line).rev() {
            let t = self.1.line(l);
            for e in self.evs(l, &t, at.line, &events).iter().rev() {
                if (l != at.line || e.0.end <= col) && step(!e.1, &mut d) {
                    op = Some((l, e.clone()));
                    if !e.2 {
                        break;
                    }
                }
            }
            if op.as_ref().is_some_and(|(_, e)| !e.2) || !inside(self.0, l, &t) {
                break;
            }
        }
        let (ol, oe) = op?;
        let (mut d, mut cl) = (0u32, None);
        'fwd: for l in ol..=ol.saturating_add(MAX_LINES).min(self.1.line_count() - 1) {
            let t = self.1.line(l);
            if l > ol && !inside(self.0, l, &t) {
                return None;
            }
            for e in self.evs(l, &t, at.line, &events).iter() {
                if (l != ol || e.0.start >= oe.0.end) && step(e.1, &mut d) {
                    cl = Some((l, e.0.end));
                    break 'fwd;
                }
            }
        }
        let (cl, ce) = cl?;
        let (start, end) = (Point::new(ol, oe.0.start), Point::new(cl, ce));
        (end > Point::new(at.line, col.min(at.col))).then_some(())?;
        let (kind, env) = match &oe.3 {
            Context::Math { display: true, env } => (FormulaKind::Display, env.clone()),
            Context::Math { env, .. } => (FormulaKind::Inline, env.clone()),
            _ => (FormulaKind::Inline, None),
        };
        Some((start, end, kind, env.map(|e| e.to_string())))
    }

    fn line_envs(&mut self, l: u32) -> Vec<(Range<u32>, bool, String)> {
        let t = self.1.line(l);
        if !t.contains("\\begin") && !t.contains("\\end") {
            return Vec::new();
        }
        self.2.clear();
        self.0.tokens(l, &t, &mut self.2);
        self.2
            .iter()
            .filter(|tk| matches!(tk.kind, TokenKind::Begin | TokenKind::End))
            .filter_map(|tk| {
                env_cmd(&t, tk.start).map(|(r, n)| (r, tk.kind == TokenKind::Begin, n.into()))
            })
            .collect()
    }

    fn environment(&mut self, at: Point, envs: &[String]) -> Option<Found> {
        (!envs.is_empty()).then_some(())?;
        let (mut dep, mut open) = (vec![0u32; envs.len()], None);
        'up: for l in (at.line.saturating_sub(MAX_LINES)..=at.line).rev() {
            for (r, beg, n) in self.line_envs(l).into_iter().rev() {
                if l == at.line && (if beg { r.start } else { r.end }) > at.col {
                    continue;
                }
                if let Some(k) = envs.iter().position(|e| e == &n)
                    && step(!beg, &mut dep[k])
                {
                    open = Some((l, r, n));
                    break 'up;
                }
            }
        }
        let (ol, or, name) = open?;
        let mut d = 0u32;
        for l in ol..=ol.saturating_add(MAX_LINES).min(self.1.line_count() - 1) {
            for (r, beg, n) in self.line_envs(l) {
                if n == name && (l != ol || r.start >= or.end) && step(beg, &mut d) {
                    let (s, e) = (Point::new(ol, or.start), Point::new(l, r.end));
                    return (e > at).then_some((s, e, FormulaKind::Environment(name), None));
                }
            }
        }
        None
    }

    fn text(&self, s: Point, e: Point) -> Option<String> {
        (e.line - s.line <= MAX_LINES).then_some(())?;
        let mut out = String::new();
        for l in s.line..=e.line {
            let line = self.1.line(l);
            let a = if l == s.line { s.col as usize } else { 0 };
            let b = if l == e.line {
                e.col as usize
            } else {
                line.len()
            };
            let p = line.get(a.min(b)..b.min(line.len()))?;
            out.push_str(p.strip_suffix('\r').filter(|_| l != e.line).unwrap_or(p));
            if l != e.line {
                out.push('\n');
            }
            (out.len() <= MAX_BYTES).then_some(())?;
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_core::LineIndex;
    use lemma_syntax::{ScanConfig, StrLines};
    use std::sync::Arc;

    struct Doc(String, LineIndex, LineStates);
    impl Doc {
        fn new(t: &str) -> Self {
            let (idx, mut st) = (
                LineIndex::new(t),
                LineStates::new(Arc::new(ScanConfig::default())),
            );
            st.rebuild(&StrLines {
                text: t,
                index: &idx,
            });
            Self(t.into(), idx, st)
        }
        fn at(&self, n: &str, d: usize) -> Option<Formula> {
            self.off(self.0.find(n).unwrap() + d)
        }
        fn txt(&self, n: &str, d: usize) -> Option<String> {
            self.at(n, d).map(|f| f.text)
        }
        fn off(&self, o: usize) -> Option<Formula> {
            let (l, c) = self.1.position(o);
            let sl = StrLines {
                text: &self.0,
                index: &self.1,
            };
            find_formula(&self.2, &sl, Point::new(l, c), &["tikzcd".into()])
        }
    }

    #[test]
    fn formula_detection_cases() {
        macro_rules! txts { ($d:expr; $($n:literal, $o:expr => $w:expr;)*) => { $(assert_eq!($d.txt($n, $o).as_deref(), $w);)* }; }
        macro_rules! eq { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        let d = Doc::new("Let $X$ and \\(\\cO_X\\) and \\[ z \\].\n");
        let f = d.at("X$", 0).unwrap();
        assert!(
            f.text == "$X$"
                && f.kind == FormulaKind::Inline
                && (f.start, f.end) == (Point::new(0, 4), Point::new(0, 7))
        );
        txts! { d; "$X", 0 => Some("$X$"); "$ and", 0 => Some("$X$"); "cO_X", 2 => Some("\\(\\cO_X\\)"); "\\[", 1 => Some("\\[ z \\]"); "\\]", 1 => Some("\\[ z \\]"); "and ", 0 => None; }
        let d = Doc::new(
            "x\n\\begin{align*}\n a &= b \\label{eq:1}\\\\\n c &\\le \\frac{1}{2}\n\\end{align*}\ny\n",
        );
        let f = d.at("le", 1).unwrap();
        assert!(f.kind == FormulaKind::Display && f.env.as_deref() == Some("align*"));
        for (n, o) in [
            ("begin{align", 3),
            ("end{align", 2),
            ("eq:1", 1),
            ("frac", 0),
        ] {
            assert_eq!(d.at(n, o), Some(f.clone()));
        }
        let nest =
            "\\[ f(x) = \\begin{cases} 1 & \\text{if $x>0$, and $y$} \\\\ 0 \\end{cases} \\]\n";
        let dn = Doc::new(nest);
        assert!(
            ["x>0", "y$", "if", "0 \\end", "f(x)"]
                .iter()
                .all(|n| dn.txt(n, 0).as_deref() == Some(nest.trim_end()))
        );
        let dv = Doc::new("% $a$\n\\verb|$b$| $c$\n\\begin{verbatim}\n$d$\n\\end{verbatim}\n");
        assert!(
            dv.at("a$", 0).is_none()
                && dv.at("b$", 0).is_none()
                && dv.at("d$", 0).is_none()
                && dv.txt("c$", 0).as_deref() == Some("$c$")
        );
        let da = Doc::new("\\(a\\)\\(b\\) $$c$$\n");
        eq! {
            Doc::new("\\begin{math}a+b\\end{math}\n").at("a+b", 1).unwrap().kind => FormulaKind::Inline;
            Doc::new("\\[ a % \\]\n b \\]\n").txt("b", 0).as_deref() => Some("\\[ a % \\]\n b \\]");
            Doc::new("\\[\r\na+b\r\n\\]\r\n").txt("a+b", 0).as_deref() => Some("\\[\na+b\n\\]");
            (env_cmd("\\begin{align*} x", 0), env_cmd("a \\end {tikzcd}", 2), env_cmd("\\begin x", 0)) => (Some((0..14, "align*")), Some((2..15, "tikzcd")), None);
        }
        assert!(
            Doc::new("open $x + y\n\n$z$\n").at("x +", 0).is_none()
                && Doc::new("\\begin{align}\na=b\n").at("a=", 0).is_none()
        );
        assert!(
            da.txt("a", 0).as_deref() == Some("\\(a\\)")
                && da.txt("b", 0).as_deref() == Some("\\(b\\)")
                && da.at("c$", 0).unwrap().kind == FormulaKind::Display
        );
        let tz = "\\[\n\\begin{tikzcd}\nA \\arrow[r] & B\n\\end{tikzcd}\n\\]\n\\begin{tikzcd}\nC \\arrow[r, \"$g$\"] & D\n\\end{tikzcd}\n";
        let d = Doc::new(tz);
        let (f, eb, ee) = (
            d.at("C \\arrow", 0).unwrap(),
            tz.rfind("\\begin{tikzcd}").unwrap(),
            tz.rfind("\\end{tikzcd}").unwrap(),
        );
        assert!(
            d.at("A \\arrow", 0).unwrap().kind == FormulaKind::Display
                && f.kind == FormulaKind::Environment("tikzcd".into())
        );
        assert!(
            d.at("g$", 0) == Some(f.clone())
                && d.off(eb) == Some(f.clone())
                && d.off(ee + 3) == Some(f)
                && d.off(ee + 12).is_none()
        );
        let (l, c) = d.1.position(tz.find("C \\arrow").unwrap());
        assert!(
            find_formula(
                &d.2,
                &StrLines {
                    text: &d.0,
                    index: &d.1
                },
                Point::new(l, c),
                &[]
            )
            .is_none()
        );
        let big = format!(
            "\\begin{{align}}\n{}\\end{{align}}\n",
            "a\\\\\n".repeat(MAX_LINES as usize + 5)
        );
        assert!(
            Doc::new(&big).at("a\\\\", 0).is_none()
                && Doc::new(&format!("${}$\n", "x".repeat(MAX_BYTES + 1)))
                    .at("x", 0)
                    .is_none()
        );
        let d = Doc::new(
            &std::fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/fixtures/proj/main.tex"
            ))
            .unwrap(),
        );
        eq! { (d.at("\\int_{U\\in\\cC}", 2).unwrap().env.as_deref(), d.at("p_{13}^*", 0).unwrap().env.as_deref(), d.txt("\\cO_X", 1).as_deref()) => (Some("align"), Some("equation"), Some("$\\cO_X$")); }
        assert!(
            d.at("shift left", 0).unwrap().kind == FormulaKind::Display
                && d.at("Lorem", 0).is_none()
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]
        #[test]
        fn found_formulas_are_consistent(parts in proptest::collection::vec(0usize..8, 1..16)) {
            let ps = ["text ", "$a+b$ ", "\\(c\\) ", "\\[\nd\n\\] ", "\\begin{align*}\ne&=f\n\\end{align*}\n", "\\[ x \\text{t $g$} \\] ", "% $h$\n", "\n"];
            let src: String = parts.iter().map(|&p| ps[p]).collect();
            let d = Doc::new(&src);
            for off in (0..src.len()).filter(|&o| src.is_char_boundary(o)) {
                let Some(f) = d.off(off) else { continue };
                let (l, c) = d.1.position(off);
                let (s, e) = (d.1.offset(f.start.line, f.start.col), d.1.offset(f.end.line, f.end.col));
                proptest::prop_assert!(f.contains(Point::new(l, c)) && src[s..e] == f.text);
                for i in (s..e).filter(|&i| src.is_char_boundary(i)) { proptest::prop_assert_eq!(d.off(i), Some(f.clone())); }
            }
        }
    }
}
