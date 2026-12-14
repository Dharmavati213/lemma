//! Preamble splitting, preview TeX generation, body macro extraction, and edit invariance.

use crate::formula::FormulaKind;
use std::ops::Range;

pub const MAX_DEFINITIONS: usize = 64 * 1024;
const MAX_DEFINITION: usize = 8 * 1024;
pub const DEFAULT_PREAMBLE: &str = "\\documentclass{article}\n\\usepackage{amsmath,amssymb}\n\
\\IfFileExists{mathtools.sty}{\\usepackage{mathtools}}{}\n\
\\IfFileExists{tikz-cd.sty}{\\usepackage{tikz-cd}}{}\n";
const SETUP: &str = "\\begin{document}%\n\\makeatletter\n\\let\\@eqnnum\\@empty\n\
\\def\\tagform@#1{}%\n\\def\\lemmapreview@label{\\@ifnextchar[\\lemmapreview@labelopt\\@gobble}%\n\
\\def\\lemmapreview@labelopt[#1]#2{}%\n\\let\\label\\lemmapreview@label\n\
\\let\\label@in@display\\lemmapreview@label\n\\def\\lemmapreviewship{%\n\
  \\hoffset=-1in \\voffset=-1in\n  \\dimen0=\\dimexpr\\wd0+2in\\relax\n\
  \\dimen2=\\dimexpr\\ht0+\\dp0+1in\\relax\n\
  \\ifdefined\\pdfpagewidth \\pdfpagewidth=\\dimen0 \\pdfpageheight=\\dimen2\n\
  \\else \\pagewidth=\\dimen0 \\pageheight=\\dimen2 \\fi\n\
  \\shipout\\vbox{\\kern.5in\\hbox{\\kern1in\\box0}}}%\n\\makeatother\n";

crate::pub_types! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Route { Format, Full }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Body { pub text: String, pub formula_line: u32 }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct DocParts<'a> { pub preamble: Option<&'a str>, pub definitions: String }
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct EditWatch { body_start: usize, spans: Vec<Range<usize>> }
}

pub fn split_preamble(text: &str) -> Option<(&str, &str)> {
    let mut off = 0;
    for l in text.split_inclusive('\n') {
        let code = lemma_core::comment_start(l).map_or(l, |at| &l[..at]);
        if let Some(k) = code.find("\\begin{document}") {
            return Some((&text[..off + k], &text[off + k + 16..]));
        }
        off += l.len();
    }
    None
}
fn nl(s: &str) -> &'static str {
    ["\n", ""][usize::from(s.is_empty() || s.ends_with('\n'))]
}
pub fn format_source(pre: &str) -> String {
    format!("{pre}{}\\begin{{document}}\n\\end{{document}}\n", nl(pre))
}
pub fn body(route: Route, pre: &str, defs: &str, kind: &FormulaKind, formula: &str) -> Body {
    let head = if route == Route::Format {
        "\\endofdump\n"
    } else {
        pre
    };
    let (open, close) = if kind.is_block() {
        (
            "\\setbox0=\\vbox{\\hsize=\\linewidth\\noindent\n",
            "\n\\par}%\n",
        )
    } else {
        ("\\setbox0=\\hbox{%\n", "%\n}%\n")
    };
    let pfx = format!(
        "{head}{}\\nofiles\n{defs}{}{SETUP}{open}",
        nl(head),
        nl(defs)
    );
    let formula_line = pfx.bytes().filter(|&b| b == b'\n').count() as u32 + 1;
    let f = formula.trim_end_matches(['\n', '\r']);
    Body {
        text: format!("{pfx}{f}{close}\\lemmapreviewship\n\\end{{document}}\n"),
        formula_line,
    }
}

pub fn doc_parts(text: &str) -> (DocParts<'_>, EditWatch) {
    let sp = split_preamble(text)
        .filter(|(p, _)| p.contains("\\documentclass") || p.contains("\\input"));
    let (preamble, body_start) = sp.map_or((None, 0), |(p, b)| (Some(p), text.len() - b.len()));
    let (definitions, found) = watched_definitions(&text[body_start..]);
    let mut spans: Vec<Range<usize>> = Vec::with_capacity(found.len());
    for s in found {
        let s = body_start + s.start..body_start + s.end;
        match spans.last_mut() {
            Some(l) if s.start < l.end => l.end = l.end.max(s.end),
            _ => spans.push(s),
        }
    }
    (
        DocParts {
            preamble,
            definitions,
        },
        EditWatch { body_start, spans },
    )
}

impl EditWatch {
    pub fn keeps(&self, line: &str, ls: usize, r: Range<usize>, new: &str) -> bool {
        let sp = |s: &str| s.contains(['\\', '%', '\n', '\r']);
        let (a, b) = (r.start.wrapping_sub(ls), r.end.wrapping_sub(ls));
        let ok = r.start >= self.body_start.max(ls) && r.end >= r.start;
        if !ok || !line.get(a..b).is_some_and(|rem| !sp(rem) && !sp(new)) {
            return false;
        }
        let bd = "\\begin{document}";
        if self.body_start == 0
            && line.contains('\\')
            && (line.contains(bd) || [&line[..a], new, &line[b..]].concat().contains(bd))
        {
            return false;
        }
        let pre = &line.as_bytes()[..a];
        let n = pre
            .iter()
            .rev()
            .take_while(|c| c.is_ascii_alphabetic() || **c == b'@')
            .count();
        let in_cs = pre.len() > n && pre[pre.len() - n - 1] == b'\\';
        let i = self.spans.partition_point(|s| s.end <= r.start);
        !in_cs && !self.spans.get(i).is_some_and(|s| s.start < r.end)
    }
    pub fn follow(&mut self, r: Range<usize>, new_len: usize) {
        let (d, i) = (r.len(), self.spans.partition_point(|s| s.start < r.end));
        for s in &mut self.spans[i..] {
            (s.start, s.end) = (s.start - d + new_len, s.end - d + new_len);
        }
    }
}

fn shape(name: &str) -> Option<(u8, u8)> {
    const T: &str = "newcommand:11|renewcommand:11|providecommand:11|DeclareRobustCommand:11|\
        DeclareMathOperator:01|DeclarePairedDelimiter:12|NewDocumentCommand:12|RenewDocumentCommand:12|\
        ProvideDocumentCommand:12|DeclareDocumentCommand:12|DeclarePairedDelimiterX:13|\
        newenvironment:22|renewenvironment:22|NewDocumentEnvironment:23|RenewDocumentEnvironment:23|\
        def:30|gdef:30|edef:30|xdef:30|let:40";
    let v = T
        .split('|')
        .find_map(|e| e.strip_prefix(name)?.strip_prefix(':'))?
        .as_bytes();
    Some((v[0] - b'0', v[1] - b'0'))
}

pub fn definitions(text: &str) -> String {
    watched_definitions(text).0
}

fn watched_definitions(text: &str) -> (String, Vec<Range<usize>>) {
    const VERB: &str = "verbatim verbatim* Verbatim lstlisting minted comment";
    let (b, mut out, mut spans, mut i) = (text.as_bytes(), String::new(), Vec::new(), 0);
    while i < b.len() {
        if b[i] != b'\\' {
            i = if b[i] == b'%' { eol(b, i) } else { i + 1 };
            continue;
        }
        let (name, after) = cs(text, i);
        if name == "begin" {
            let arg = group(text, ws(b, after));
            if let Some((env, body)) = arg
                && VERB.split(' ').any(|v| v == env.trim())
            {
                let m = format!("\\end{{{}}}", env.trim());
                let end = text[body..]
                    .find(&m)
                    .map_or(b.len(), |k| body + k + m.len());
                spans.push(i..end + 1);
                i = end;
                continue;
            }
            spans.push(i..arg.map_or(b.len(), |(_, e)| e) + 1);
        }
        let Some(sh) = (!name.is_empty()).then(|| shape(name)).flatten() else {
            i = after;
            continue;
        };
        let Some(end) = parse(text, after, sh) else {
            spans.push(i..b.len() + 1);
            i = after;
            continue;
        };
        spans.push(i..end + 1);
        if end - i <= MAX_DEFINITION {
            let def = rewrite(name, &text[after..end]);
            if out.len() + def.len() + 1 > MAX_DEFINITIONS {
                break;
            }
            out.push_str(&def);
            out.push('\n');
        }
        i = end;
    }
    if !out.is_empty() {
        out = format!("\\makeatletter\n{out}\\makeatother\n");
    }
    (out, spans)
}

fn rewrite(name: &str, args: &str) -> String {
    match name {
        "newcommand" => format!("\\providecommand{args}"),
        "NewDocumentCommand" => format!("\\ProvideDocumentCommand{args}"),
        "DeclareMathOperator" => {
            let star = args.starts_with('*');
            let Some((c, a)) = name_arg(args, ws(args.as_bytes(), usize::from(star))) else {
                return format!("\\DeclareMathOperator{args}");
            };
            let s = ["", "*"][usize::from(star)];
            format!(
                "\\providecommand{{{c}}}{{\\operatorname{s}{}}}",
                args[a..].trim_start()
            )
        }
        _ => format!("\\{name}{args}"),
    }
}

fn parse(t: &str, mut i: usize, (k, n): (u8, u8)) -> Option<usize> {
    let b = t.as_bytes();
    i = ws(b, i + usize::from(k < 3 && b.get(i) == Some(&b'*')));
    match k {
        0..=2 => {
            let mut at = if k == 2 { group(t, i) } else { name_arg(t, i) }?.1;
            for _ in 0..n {
                at = ws(b, at);
                while k != 0 && b.get(at) == Some(&b'[') {
                    let Some(e) = scan(b, at + 1, b']', false) else {
                        break;
                    };
                    at = ws(b, e);
                }
                at = group(t, at)?.1;
            }
            Some(at)
        }
        3 => {
            let (nm, mut j) = (b.get(i) == Some(&b'\\')).then(|| cs(t, i))?;
            (!nm.is_empty()).then_some(())?;
            while j < b.len() && b[j] != b'{' {
                if b[j] == b'%' || b[j..].starts_with(b"\n\n") {
                    return None;
                }
                j += 1;
            }
            Some(group(t, j)?.1)
        }
        _ => {
            let mut j = ws(b, (b.get(i) == Some(&b'\\')).then(|| cs(t, i).1)?);
            if b.get(j) == Some(&b'=') {
                j = ws(b, j + 1);
            }
            match *b.get(j)? {
                b'\\' => Some(cs(t, j).1),
                b'\n' | b'%' => None,
                _ => Some(j + t[j..].chars().next()?.len_utf8()),
            }
        }
    }
}

fn name_arg(t: &str, i: usize) -> Option<(&str, usize)> {
    match t.as_bytes().get(i)? {
        b'{' => group(t, i).and_then(|(s, e)| s.trim().starts_with('\\').then_some((s.trim(), e))),
        b'\\' => Some((&t[i..cs(t, i).1], cs(t, i).1)),
        _ => None,
    }
}

fn scan(b: &[u8], mut j: usize, close: u8, comments: bool) -> Option<usize> {
    let mut d = 0u32;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 1,
            b'%' if comments => {
                j = eol(b, j);
                continue;
            }
            b'{' => d += 1,
            b'}' if close == b'}' && d <= 1 => return Some(j + 1),
            b'}' => d = d.saturating_sub(1),
            c if c == close && d == 0 => return Some(j + 1),
            _ => {}
        }
        j += 1;
    }
    None
}

fn group(t: &str, i: usize) -> Option<(&str, usize)> {
    let (b, i) = (t.as_bytes(), ws(t.as_bytes(), i));
    let e = (b.get(i) == Some(&b'{')).then(|| scan(b, i, b'}', true))??;
    Some((&t[i + 1..e - 1], e))
}

fn cs(t: &str, i: usize) -> (&str, usize) {
    let r = &t[i + 1..];
    let n = r
        .bytes()
        .take_while(|&c| c.is_ascii_alphabetic() || c == b'@')
        .count();
    if n > 0 {
        (&r[..n], i + 1 + n)
    } else {
        ("", i + 1 + r.chars().next().map_or(0, char::len_utf8))
    }
}

fn ws(b: &[u8], mut i: usize) -> usize {
    while let Some(&c) = b.get(i) {
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'%' => i = eol(b, i),
            _ => break,
        }
    }
    i
}

fn eol(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |k| i + k + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_at(t: &str, at: usize) -> (&str, usize) {
        let s = t[..at].rfind('\n').map_or(0, |k| k + 1);
        (&t[s..t[at..].find('\n').map_or(t.len(), |k| at + k)], s)
    }
    fn keeps(t: &str, r: Range<usize>, new: &str) -> bool {
        let ((_, w), (l, ls)) = (doc_parts(t), line_at(t, r.start));
        w.keeps(l, ls, r, new)
    }

    #[test]
    fn split_body_defs_and_watch() {
        let s = "\\dc{a}\n% \\begin{document}\n\\up{x}\n\\begin{document}\nHi\n";
        let (p, r) = split_preamble(s).unwrap();
        assert!(p.ends_with("\\up{x}\n") && r == "\nHi\n");
        assert_eq!(
            split_preamble("50\\% \\begin{document}x").unwrap().0,
            "50\\% "
        );
        assert!(split_preamble("$a$").is_none() && split_preamble("% \\begin{document}").is_none());
        assert_eq!(
            format_source("\\dc{a}"),
            "\\dc{a}\n\\begin{document}\n\\end{document}\n"
        );
        let b = body(Route::Format, "ign", "", &FormulaKind::Inline, "$x$");
        let (ls, i): (Vec<_>, _) = (b.text.lines().collect(), b.formula_line as usize - 1);
        assert!(
            b.text
                .starts_with("\\endofdump\n\\nofiles\n\\begin{document}%\n")
        );
        assert!(!b.text.contains("ign") && (ls[i - 1], ls[i]) == ("\\setbox0=\\hbox{%", "$x$%"));
        assert!(
            b.text
                .ends_with("}%\n\\lemmapreviewship\n\\end{document}\n")
        );
        let d = "\\makeatletter\n\\providecommand{\\x}{y}\n\\makeatother\n";
        let b = body(
            Route::Full,
            "\\dc{a}",
            d,
            &FormulaKind::Display,
            "\\begin{a}\nx\n\\end{a}",
        );
        let (ls, i): (Vec<_>, _) = (b.text.lines().collect(), b.formula_line as usize - 1);
        assert!(b.text.starts_with("\\dc{a}\n\\nofiles\n\\makeatletter\n"));
        assert_eq!(ls[i - 1], "\\setbox0=\\vbox{\\hsize=\\linewidth\\noindent");
        assert_eq!(
            (ls[i], ls[i + 2], ls[i + 3]),
            ("\\begin{a}", "\\end{a}", "\\par}%")
        );
        assert!(b.text.find("\\providecommand") < b.text.find("\\begin{document}"));

        let strip = |t: &str| {
            let a = definitions(t);
            a.strip_prefix("\\makeatletter\n").map_or(a.clone(), |s| {
                s.strip_suffix("\\makeatother\n").unwrap().trim_end().into()
            })
        };
        macro_rules! chk { ($($i:literal => $w:literal;)*) => { $(assert_eq!(strip($i), $w);)* }; }
        chk! {
            "\\newcommand{\\cF}{\\mathcal{F}}\n\\renewcommand*\\phi{\\varphi}\n\\newcommand{\\pair}[2][x]{\\langle #1, #2\\rangle}\n\\DeclareMathOperator{\\Hom}{Hom}\n\\DeclareMathOperator*{\\colim}{colim}\n\\providecommand\\Z{\\mathbb{Z}}\n"
                => "\\providecommand{\\cF}{\\mathcal{F}}\n\\renewcommand*\\phi{\\varphi}\n\\providecommand{\\pair}[2][x]{\\langle #1, #2\\rangle}\n\\providecommand{\\Hom}{\\operatorname{Hom}}\n\\providecommand{\\colim}{\\operatorname*{colim}}\n\\providecommand\\Z{\\mathbb{Z}}";
            "\\def\\norm#1{\\lVert #1\\rVert}\n\\let\\eps=\\varepsilon\n\\let\\to\\rightarrow\n\\NewDocumentCommand{\\abs}{m}{\\lvert #1\\rvert}\n\\DeclarePairedDelimiter{\\ceil}{\\lceil}{\\rceil}\n\\newenvironment{pf}[1][Proof]{\\textit{#1.}}{\\qed}\n"
                => "\\def\\norm#1{\\lVert #1\\rVert}\n\\let\\eps=\\varepsilon\n\\let\\to\\rightarrow\n\\ProvideDocumentCommand{\\abs}{m}{\\lvert #1\\rvert}\n\\DeclarePairedDelimiter{\\ceil}{\\lceil}{\\rceil}\n\\newenvironment{pf}[1][Proof]{\\textit{#1.}}{\\qed}";
            "% \\newcommand{\\a}{A}\n\\verb|x| \\begin{verbatim}\n\\newcommand{\\b}{B}\n\\end{verbatim}\n\\newcommandx{\\c}{C} \\\\newcommand \\definecolor{x}\n\\newcommand{\\d}{D}" => "\\providecommand{\\d}{D}";
            "\\newcommand{\\a}{unclosed\n\\newcommand{\\b}{B}\n\\def x{y}\n\\let\n" => "\\providecommand{\\b}{B}";
            "\\newcommand{a}{A}\n\\newcommand{\\b}{B}\n" => "\\providecommand{\\b}{B}";
            "\\let\\foo\\é\n\\newcommand\\€{E}\n\\DeclareMathOperator\\ß{ss}\n\\let\\\\ü\n\\let\\é=\\alpha\n\\let\\€\\relax\n\\let\\\\=\\relax\n\\let\\é=ö \\newcommand{\\R}{ℝ} \\def\\ü{x}"
                => "\\let\\foo\\é\n\\providecommand\\€{E}\n\\providecommand{\\ß}{\\operatorname{ss}}\n\\let\\\\ü\n\\let\\é=\\alpha\n\\let\\€\\relax\n\\let\\\\=\\relax\n\\let\\é=ö\n\\providecommand{\\R}{ℝ}";
            "\\newcommand{\\big}{%\n  \\left( % }\n  x\\right)}\nafter" => "\\providecommand{\\big}{%\n  \\left( % }\n  x\\right)}";
        }
        assert!(
            "none|\\def|x \\def  |\\let|\\newcommand|\\newcommand{\\a}"
                .split('|')
                .all(|s| definitions(s).is_empty())
        );
        let one = "\\newcommand{\\x}{y}\n";
        assert!(
            definitions(&one.repeat(MAX_DEFINITIONS / one.len() + 100)).len()
                <= MAX_DEFINITIONS + 40
        );
        assert_eq!(
            strip(&format!(
                "\\newcommand{{\\h}}{{{}}}\n\\newcommand{{\\k}}{{K}}",
                "x".repeat(10_000)
            )),
            "\\providecommand{\\k}{K}"
        );

        const DOC: &str = "\\documentclass{article}\n\\newcommand{\\pre}{P}\n\\begin{document}\n\
            Text and $x + y$ here.\n\\newcommand{\\cF}{\\mathcal{F}} after\n\\begin{equation}\na = b\n\
            \\end{equation}\n% a comment \\newcommand{\\no}{N}\n\\begin{verbatim}\nverbatim \\def\\v{V}\n\
            \\end{verbatim}\nEnd.\n\\end{document}\n";
        let at = |s: &str, n: &str| s.find(n).unwrap();
        let (p, mut w) = doc_parts(DOC);
        assert_eq!(
            p.preamble,
            Some("\\documentclass{article}\n\\newcommand{\\pre}{P}\n")
        );
        assert!(
            p.definitions
                .contains("\\providecommand{\\cF}{\\mathcal{F}}")
        );
        let c = doc_parts("\\section{S}\n\\newcommand{\\cG}{G}\nText.\n").0;
        assert!(c.preamble.is_none() && c.definitions.contains("\\providecommand{\\cG}{G}"));
        assert_eq!(
            doc_parts("\\input{p}\n\\begin{document}\nx\n").0.preamble,
            Some("\\input{p}\n")
        );
        let rows = "1|Text and|4|0|s;1|Text and|4|4|;1|x + y|1|0|+z;1|a = b|5|0|+c;\
            1|a comment|2|0|x ;1|End.|0|3|Fin;1|}} after|4|0|x;0|{P}|1|0|Q;\
            0|\\mathcal{F}|1|0|x;0|}} after|1|0|x;0|}} after|2|1|;0|{equation}|3|0|x;\
            0|verbatim \\def|2|0|x;0|Text and|4|0|\\;0|Text and|4|0|%;0|Text and|4|0|\n;\
            0|here.\n|5|1|;0|% a comment|0|1|;0|\\end{document}|4|0|x;0|\\mathcal|1|0|x";
        for row in rows.split(';') {
            let c: Vec<_> = row.split('|').collect();
            let i = at(DOC, c[1]) + c[2].parse::<usize>().unwrap();
            assert_eq!(
                keeps(DOC, i..i + c[3].parse::<usize>().unwrap(), c[4]),
                c[0] == "1",
                "{row}"
            );
        }
        let ch = "Some \\textbf{text}.\n\\newcommandx{\\a}{A}\n\\documentclas text\n";
        let (ix, ic) = (at(ch, "x{\\a}"), at(ch, "clas ") + 4);
        assert!(keeps(ch, 4..4, " more") && !keeps(ch, ix..ix + 1, "") && !keeps(ch, ic..ic, "s"));
        for s in [
            "\\dc{a}\n\\\\begin{docment}\nx\n",
            "\\dc{a}\n\\let\\a\\begin{docment}\nx\n",
        ] {
            let s = s.replace("\\dc", "\\documentclass");
            let i = at(&s, "docment") + 3;
            assert!(!keeps(&s, i..i, "u") && doc_parts(&s).0.preamble.is_none());
        }
        let hid = "\\\\begin{document}\n\\documentclass{article}\n\\begin{document}\nx\n";
        let (id, ix) = (at(hid, "document}") + 3, at(hid, "\nx\n") + 1);
        assert!(doc_parts(hid).0.preamble.is_none() && !keeps(hid, id..id + 1, ""));
        assert!(keeps(hid, ix..ix, "y") && !keeps("\\newcommand{\\a}\nlater\n", 22..22, "x"));
        assert!(keeps("Before \\newcommand{\\a}\nlater\n", 2..2, "x"));
        let i = at(DOC, "Text and") + 4;
        let (line, ls) = line_at(DOC, i);
        assert!(w.keeps(line, ls, i..i, "s and so on"));
        w.follow(i..i, 11);
        assert_eq!(
            w,
            doc_parts(&format!("{}s and so on{}", &DOC[..i], &DOC[i..])).1
        );
        w.follow(i..i + 11, 0);
        assert_eq!(w, doc_parts(DOC).1);
    }

    const FRAGS: &str = "\\documentclass{article}\n|\\input{defs}|\\begin{document}\n|\\\\begin{document}|\
\\let\\a\\begin{document}|\\newcommand{\\a}{b}|\\newcommand|\\renewcommand*\\c[1]{#1}|\\def\\x#1{y}|\\def|\
\\let\\a=\\b|\\let|\\DeclareMathOperator{\\H}{H}|\\begin{verbatim}|\\end{verbatim}|\\begin{equation}|\\begin{|\
verbatim|document|{|}|[|]|% |\n|\n\n| |x|ab|\\x|\\\\|\\%|=|*|@|$|é";
    const TYPED: &str = "|x|s|ab| |{|}|[|]|=|*|@|é|ument|batim";
    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(96))]
        #[test]
        fn kept_edits_change_nothing(parts in proptest::collection::vec(0usize..37, 1..24)) {
            let frags: Vec<_> = FRAGS.split('|').collect();
            let text: String = parts.iter().map(|&p| frags[p]).collect();
            let (old, watch) = doc_parts(&text);
            let bs: Vec<_> = (0..=text.len()).filter(|&i| text.is_char_boundary(i)).collect();
            for (k, &s) in bs.iter().enumerate() {
                let (line, ls) = line_at(&text, s);
                for &e in bs.get(k..bs.len().min(k + 3)).unwrap_or(&[]) {
                    for t in TYPED.split('|') {
                        if !watch.keeps(line, ls, s..e, t) { continue }
                        let ed = format!("{}{t}{}", &text[..s], &text[e..]);
                        let (np, nw) = doc_parts(&ed);
                        let mut fw = watch.clone();
                        fw.follow(s..e, t.len());
                        proptest::prop_assert_eq!((&np, &fw), (&old, &nw));
                    }
                }
            }
        }
    }
}
