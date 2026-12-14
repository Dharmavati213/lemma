//! Align helper: Align Columns, Insert Row / Item Below, and Add Column.

use super::{
    Editor,
    envtools::{self, indent_of, line_bounds},
    pairs::{self, EnvSpan},
};
use crate::{
    app::{self, ShortcutGroup},
    ui::add_action,
    weak_cb,
    window::WindowState,
};
use glib::Unichar;
use lemma_core::{Origin, TextEdit};
use std::{fmt::Write, ops::Range, rc::Rc};

#[rustfmt::skip]
pub const ALIGN_FAMILY: &[&str] = &[
    "align", "alignat", "aligned", "alignedat", "flalign", "xalignat", "xxalignat", "eqnarray",
    "split", "cases", "dcases", "rcases", "drcases", "tabular", "tabularx", "tabulary",
    "longtable", "tblr", "array", "matrix", "pmatrix", "bmatrix", "Bmatrix", "vmatrix", "Vmatrix",
    "smallmatrix", "tikzcd", "cd",
];
pub const TABLE_FAMILY: &[&str] = ALIGN_FAMILY.split_at(13).1;
pub const ROW_FAMILY: &[&str] = &["gather", "multline"];
pub const LIST_FAMILY: &[&str] = &["itemize", "enumerate", "description"];

type RowPlan = Option<(Vec<TextEdit>, usize)>;
type RunPlan = Result<(Vec<TextEdit>, Option<usize>), String>;

fn in_fam(f: &[&str], n: &str) -> bool {
    f.contains(&n.trim_end_matches('*'))
}
fn rep(range: Range<usize>, text: impl Into<String>) -> TextEdit {
    TextEdit {
        range,
        text: text.into(),
    }
}
fn dw(s: &str) -> usize {
    if s.is_ascii() {
        return s.len();
    }
    s.chars().fold(0, |a, c| {
        a + usize::from(!c.is_zero_width()) + usize::from(c.is_wide())
    })
}

// (cells, cells_end, tail, comment, skip)
struct Line<'a>(Vec<&'a str>, usize, Option<&'a str>, Option<&'a str>, bool);

fn split_line<'a>(line: &'a str, depth: &mut i32) -> Line<'a> {
    let (ind, b, nested) = (indent_of(line).len(), line.as_bytes(), *depth > 0);
    let (mut br, mut re, mut cm, mut two) = (0i32, None, None, false);
    let (mut cells, mut from, mut i) = (Vec::new(), ind, ind);
    while i < b.len() {
        match b[i] {
            b'\\' if line[i + 1..].starts_with('\\') => {
                if br == 0 && *depth == 0 {
                    re.get_or_insert(i);
                }
                i += 1;
            }
            b'\\' => {
                let r = &line[i + 1..];
                let w = r.bytes().take_while(u8::is_ascii_alphabetic).count();
                *depth += i32::from(&r[..w] == "begin") - i32::from(&r[..w] == "end");
                i += w.max(1);
            }
            b'{' => br += 1,
            b'}' => br -= 1,
            b'%' => {
                cm = Some(i);
                break;
            }
            b'&' if br == 0 && *depth == 0 && re.is_some() => two = true,
            b'&' if br == 0 && *depth == 0 => {
                cells.push(&line[from..i]);
                from = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let ce = cm.unwrap_or(line.len());
    let cells_end = re.unwrap_or(ce);
    cells.push(&line[from..cells_end.max(from)]);
    let tail = re.map(|r| line[r..ce].trim());
    Line(
        cells,
        cells_end.max(ind),
        tail,
        cm.map(|c| &line[c..]),
        nested || two || *depth < 0,
    )
}

pub fn align_lines(lines: &[&str]) -> Vec<Option<String>> {
    let mut d = 0;
    let parsed: Vec<_> = lines.iter().map(|l| split_line(l, &mut d)).collect();
    let rows: Vec<_> = (0..parsed.len())
        .filter(|&i| !parsed[i].4 && parsed[i].0.len() > 1)
        .collect();
    let mut out = vec![None; lines.len()];
    let Some(&first) = rows.first() else {
        return out;
    };
    let cols = rows.iter().fold(0, |m, &r| m.max(parsed[r].0.len()));
    let mut cw = vec![(false, 0usize); cols];
    for &r in &rows {
        let p = &parsed[r];
        let full = p.0.len() == cols && p.2.is_some();
        for (i, c) in p.0.iter().enumerate() {
            cw[i].0 |= i > 0 && c.starts_with([' ', '\t']);
            if i + 1 < p.0.len() || full {
                cw[i].1 = cw[i].1.max(dw(c.trim()));
            }
        }
    }
    for &r in &rows {
        let p = &parsed[r];
        let full = p.0.len() == cols && p.2.is_some();
        let mut s = String::from(indent_of(lines[first]));
        for (i, raw) in p.0.iter().enumerate() {
            let (t, last, (lead, w)) = (raw.trim(), i + 1 == p.0.len(), cw[i]);
            let pad = usize::from(!last || full) * w.saturating_sub(dw(t));
            let sp = ["", " "][usize::from(lead)];
            let sep = if last {
                ""
            } else {
                [" &", "&"][usize::from(!lead && t.is_empty() && pad == 0)]
            };
            let _ = write!(s, "{sp}{t}{:pad$}{sep}", "");
        }
        if let Some(t) = p.2 {
            let _ = write!(s, " {t}");
        }
        if let Some(c) = p.3 {
            s.truncate(s.trim_end().len());
            let _ = write!(s, " {c}");
        }
        s.truncate(s.trim_end().len());
        out[r] = (s != lines[r]).then_some(s);
    }
    out
}

fn body_lines<'t>(text: &'t str, span: &EnvSpan) -> Vec<(usize, &'t str)> {
    let mut at = line_bounds(text, span.begin.start).end + 1;
    let Some(body) = text.get(at..line_bounds(text, span.end.start).start) else {
        return Vec::new();
    };
    body.split_inclusive('\n')
        .map(|l| {
            let s = at;
            at += l.len();
            (s, l.trim_end_matches(['\r', '\n']))
        })
        .collect()
}

pub fn align_edits(text: &str, span: &EnvSpan) -> Vec<TextEdit> {
    let body = body_lines(text, span);
    let ls: Vec<_> = body.iter().map(|(_, l)| *l).collect();
    body.iter()
        .zip(align_lines(&ls))
        .rev()
        .filter_map(|((s, l), t)| Some(rep(*s..s + l.len(), t?)))
        .collect()
}

pub fn insert_row_edits(text: &str, span: &EnvSpan, cur: usize) -> RowPlan {
    let (body, mut d) = (body_lines(text, span), 0);
    let at = body
        .iter()
        .position(|(s, l)| (*s..=s + l.len()).contains(&cur))?;
    let p: Vec<_> = body.iter().map(|(_, l)| split_line(l, &mut d)).collect();
    let end = (at..body.len())
        .find(|&i| p[i].2.is_some() && !p[i].4)
        .unwrap_or(body.len() - 1);
    let cols = if p[at].0.len() > 1 {
        p[at].0.len()
    } else {
        p.iter().fold(1, |m, l| m.max(l.0.len()))
    };
    let ((start, line), ind) = (body[end], indent_of(body[at].1));
    let le = start + line.len();
    let eol = ["\n", "\r\n"][usize::from(text[le..].starts_with('\r'))];
    let (amps, suf) = (
        " &".repeat(cols - 1),
        ["", " \\\\"][usize::from(p[end].2.is_some())],
    );
    let mut edits = vec![TextEdit::insert(le, format!("{eol}{ind}{amps}{suf}"))];
    let mut shift = 0isize;
    if p[end].2.is_none() {
        let ce = p[end].3.map_or(le, |c| le - c.len());
        let te = start + text[start..ce].trim_end().len();
        let term = [" \\\\", " \\\\ "][usize::from(ce < le)];
        shift = term.len() as isize - (ce - te) as isize;
        edits.push(rep(te..ce, term));
    }
    Some((
        edits,
        (le as isize + shift) as usize + eol.len() + ind.len(),
    ))
}

fn spec_range(text: &str, name: &str, at: usize) -> Option<Range<usize>> {
    let want = match name.trim_end_matches('*') {
        "tabular" | "longtable" | "array" | "tblr" if !name.ends_with('*') => 1,
        "tabular" | "tabularx" | "tabulary" => 2,
        _ => return None,
    };
    let s = &text[at..line_bounds(text, at).end];
    let (b, mut i, mut seen) = (s.as_bytes(), 0, 0);
    while i < b.len() {
        i += s[i..].len() - s[i..].trim_start_matches([' ', '\t']).len();
        let (o, c) = match *b.get(i)? {
            b'[' => (b'[', b']'),
            b'{' => (b'{', b'}'),
            _ => return None,
        };
        let (mut d, mut j) = (0i32, i);
        while j < b.len() {
            if b[j] == b'\\' {
                j += 1;
            } else {
                d += i32::from(b[j] == o) - i32::from(b[j] == c);
            }
            if d == 0 {
                break;
            }
            j += 1;
        }
        (d == 0).then_some(())?;
        seen += usize::from(o == b'{');
        if o == b'{' && seen == want {
            return Some(at + i + 1..at + j);
        }
        i = j + 1;
    }
    None
}

pub fn widen_spec(spec: &str) -> String {
    let (_, ch) = spec.chars().fold((0i32, 'l'), |(d, ch), c| {
        let d = d + i32::from(c == '{') - i32::from(c == '}');
        (
            d,
            if d == 0 && matches!(c, 'l' | 'c' | 'r') {
                c
            } else {
                ch
            },
        )
    });
    if let Some(s) = spec.strip_suffix('|') {
        format!("{s}|{ch}|")
    } else if let Some(s) = spec.strip_suffix("@{}") {
        format!("{s}{ch}@{{}}")
    } else {
        format!("{spec}{ch}")
    }
}

pub fn add_column_edits(text: &str, span: &EnvSpan) -> Vec<TextEdit> {
    let (mut d, mut edits) = (0, Vec::new());
    for (s, l) in body_lines(text, span) {
        let p = split_line(l, &mut d);
        if !p.4 && (p.0.len() >= 2 || p.2.is_some()) {
            edits.push(TextEdit::insert(
                s + text[s..s + p.1].trim_end().len(),
                " &",
            ));
        }
    }
    edits.reverse();
    if let Some(r) = spec_range(text, &span.name, span.begin.end)
        && !text[r.clone()].contains('=')
    {
        edits.push(rep(r.clone(), widen_spec(&text[r])));
    }
    edits
}

fn add_column_cursor(text: &str, span: &EnvSpan, cur: usize, edits: &[TextEdit]) -> Option<usize> {
    let (ls, l) = body_lines(text, span)
        .into_iter()
        .find(|&(s, l)| (s..=s + l.len()).contains(&cur))?;
    let t = edits
        .iter()
        .find(|e| (ls..=ls + l.len()).contains(&e.range.start))?;
    let d: isize = edits.iter().fold(0, |a, e| {
        a + isize::from(e.range.start < t.range.start) * e.delta()
    });
    usize::try_from(t.range.start as isize + d + t.text.len() as isize).ok()
}

pub fn insert_list_item_edits(text: &str, span: &EnvSpan, cur: usize) -> RowPlan {
    let (line, bl) = (line_bounds(text, cur), line_bounds(text, span.begin.start));
    let crlf = text[..line.end].ends_with('\r');
    let (ce, eol) = (
        line.end - usize::from(crlf),
        ["\n", "\r\n"][usize::from(crlf)],
    );
    let (base, cstr) = (indent_of(&text[bl.clone()]), &text[line.start..ce]);
    let tab = ["  ", "\t"][usize::from(base.starts_with('\t'))];
    let ind = if line.start == bl.start || cstr.trim().is_empty() {
        format!("{base}{tab}")
    } else {
        indent_of(cstr).into()
    };
    let item = format!("{eol}{ind}\\item ");
    let at = ce + item.len();
    Some((vec![TextEdit::insert(ce, item)], at))
}

pub fn install(state: &Rc<WindowState>) {
    #[rustfmt::skip]
    let specs: &[(&str, &str)] = &[
        ("align-columns", "Align Columns"),
        ("insert-row-below", "Insert Row / Item Below"),
        ("add-column", "Add Column"),
    ];
    for &(name, label) in specs {
        let cb = weak_cb!(state, |st| {
            let Some(ed) = st.active_editor() else { return };
            let r = match name {
                "align-columns" => run_align(&ed).map(|ok| {
                    if !ok {
                        st.toast("Columns are already aligned");
                    }
                }),
                "insert-row-below" => insert_row_in(&ed),
                _ => add_column_in(&ed),
            };
            if let Err(m) = r {
                st.toast(&m);
            }
        });
        add_action(&state.window, name, cb);
        app::describe_action(&format!("win.{name}"), label, ShortcutGroup::Editing, None);
    }
    let accels: &[(&str, &[&str])] = &[
        ("win.align-columns", &["<Control><Shift>a"]),
        ("win.insert-row-below", &["<Control><Shift>Return"]),
    ];
    app::set_default_accels(state, accels);
}

fn run_in(
    ed: &Editor,
    fams: &[&[&str]],
    err: &str,
    plan: impl FnOnce(&str, &EnvSpan, usize) -> RunPlan,
) -> Result<bool, String> {
    let (cur, mut off) = (ed.cursor_offset(), ed.cursor_offset());
    let span = loop {
        let s = pairs::enclosing_env(ed, off).ok_or_else(|| err.to_owned())?;
        if fams.iter().any(|f| in_fam(f, &s.name)) {
            break s;
        }
        off = s.begin.start.checked_sub(1).ok_or_else(|| err.to_owned())?;
    };
    let (edits, next) = ed.document().with_text(|t| plan(t, &span, cur))?;
    if edits.is_empty() {
        return Ok(false);
    }
    envtools::without_live_rename(|| ed.document().apply_edits(&edits, Origin::User))
        .map_err(|e| format!("Could not change the text: {e}"))?;
    if let Some(at) = next {
        ed.place_cursor_at(at);
    }
    Ok(true)
}

fn run_align(ed: &Editor) -> Result<bool, String> {
    let err = "Put the cursor inside an align, tabular, array or matrix environment";
    run_in(ed, &[ALIGN_FAMILY], err, |t, s, _| {
        Ok((align_edits(t, s), None))
    })
}
pub fn align_in(editor: &Editor) -> Result<(), String> {
    run_align(editor).map(|_| ())
}
pub fn insert_row_in(editor: &Editor) -> Result<(), String> {
    let err = "Put the cursor inside a tabular, align, gather, matrix or list environment";
    run_in(
        editor,
        &[ALIGN_FAMILY, ROW_FAMILY, LIST_FAMILY],
        err,
        |t, s, c| {
            let p = if in_fam(LIST_FAMILY, &s.name) {
                insert_list_item_edits(t, s, c).ok_or("Put the cursor inside the list")?
            } else {
                insert_row_edits(t, s, c).ok_or("Put the cursor on a row")?
            };
            Ok((p.0, Some(p.1)))
        },
    )
    .map(|_| ())
}
pub fn add_column_in(editor: &Editor) -> Result<(), String> {
    let err = "Put the cursor inside a tabular, array or matrix environment";
    run_in(editor, &[TABLE_FAMILY], err, |t, s, c| {
        let e = add_column_edits(t, s);
        let n = add_column_cursor(t, s, c, &e);
        Ok((e, n))
    })
    .map(|_| ())
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    fn span(t: &str, n: &str) -> EnvSpan {
        let (b, e) = (t.find(&format!("\\begin{{{n}}}")).unwrap(), t.rfind(&format!("\\end{{{n}}}")).unwrap());
        EnvSpan { name: n.into(), begin: b..b + n.len() + 8, end: e..e + n.len() + 6 }
    }
    fn apply(t: &str, ed: &[TextEdit]) -> String {
        assert!(ed.windows(2).all(|w| w[1].range.end <= w[0].range.start));
        let mut s = t.to_owned(); lemma_core::apply_all(&mut s, ed); s
    }
    fn wrap(e: &str, a: &str, b: &str) -> String {
        format!("\\begin{{{e}}}{a}{0}{b}{0}\\end{{{e}}}", ["\n", "\r\n"][usize::from(b.contains("\r\n"))])
    }
    #[test]
    fn align_row_col_list_and_families() {
        for (e, a, b, w) in [
            ("align", "", "  a &= b \\\\\n  ccc &= d + e", "  a   &= b \\\\\n  ccc &= d + e"),
            ("tabular", "{lcr}", "\\hline\nName & Value & X \\\\\nLonger name & 1 & 22 \\\\ \\hline\na&b&c\\\\",
             "\\hline\nName        & Value & X  \\\\\nLonger name & 1     & 22 \\\\ \\hline\na           & b     & c  \\\\"),
            ("tabular", "{ll}", "  R\\&D & {a & b} \\\\ % one\n  x & y", "  R\\&D & {a & b} \\\\ % one\n  x    & y"),
            ("align", "", "  f &= \\begin{pmatrix} 1 & 2 \\end{pmatrix} \\\\\n  gg &= \\begin{cases}\n    a & b\n  \\end{cases}",
             "  f  &= \\begin{pmatrix} 1 & 2 \\end{pmatrix} \\\\\n  gg &= \\begin{cases}\n    a & b\n  \\end{cases}"),
            ("alignat", "{2}", "  &x &&= 1 \\\\[2pt]\n  &yyy &&= 22", "  &x   &&= 1 \\\\[2pt]\n  &yyy &&= 22"),
            ("pmatrix", "", "  1 & 100 \\\\\n  10 & 1", "  1  & 100 \\\\\n  10 & 1"), ("align", "", "  a &= b", "  a &= b"),
            ("tabular", "{ll}", "α & x \\\\\nabc & y \\\\", "α   & x \\\\\nabc & y \\\\"),
            ("tabular", "{ll}", "数学 & x \\\\\nabcde & y \\\\", "数学  & x \\\\\nabcde & y \\\\"),
            ("tabular", "{ll}", "🙂 & x \\\\\nab & y \\\\\nabc & z \\\\", "🙂  & x \\\\\nab  & y \\\\\nabc & z \\\\"),
            ("align", "", "  e\u{301}t\u{e9} &= 1 \\\\\n  abcd &= 2", "  e\u{301}t\u{e9}  &= 1 \\\\\n  abcd &= 2"),
            ("align", "", "  a &= b \\\\\r\n  ccc &= dd", "  a   &= b \\\\\r\n  ccc &= dd"),
            ("tikzcd", "", "  A \\arrow[r, \"f\"] & B \\\\\n  C \\arrow[r, \"k\"'] & D", "  A \\arrow[r, \"f\"]  & B \\\\\n  C \\arrow[r, \"k\"'] & D"),
        ] {
            let (src, want) = (wrap(e, a, b), wrap(e, a, w));
            assert_eq!(apply(&src, &align_edits(&src, &span(&src, e))), want);
            assert!(align_edits(&want, &span(&want, e)).is_empty());
        }
        for (e, a, b, n, w, after) in [
            ("tabular", "{ll}", "  a & b \\\\\n  c & d", "a &", "  a & b \\\\\n   & \\\\\n  c & d", " & \\\\"),
            ("tabular", "{ll}", "  a & b \\\\\n  c & d", "c &", "  a & b \\\\\n  c & d \\\\\n   &", " &"),
            ("pmatrix", "", "  1 & 2 % c", "1", "  1 & 2 \\\\ % c\n   &", " &"),
            ("pmatrix", "", "  1 & 2        % c", "1", "  1 & 2 \\\\ % c\n   &", " &\n\\end{pmatrix}"),
            ("align", "", "  a &= b \\\\\r\n  ccc &= dd", "a &", "  a &= b \\\\\r\n   & \\\\\r\n  ccc &= dd", " &"),
            ("align", "", "  a &= b \\\\\r\n  ccc &= dd", "ccc", "  a &= b \\\\\r\n  ccc &= dd \\\\\r\n   &", " &"),
            ("gather*", "", "  a = 1 \\\\\n  b = 2", "a = 1", "  a = 1 \\\\\n   \\\\\n  b = 2", " \\\\"),
            ("multline", "", "  x + y", "x + y", "  x + y \\\\\n  ", "\n"),
        ] {
            let src = wrap(e, a, b);
            let (ed, c) = insert_row_edits(&src, &span(&src, e), src.find(n).unwrap()).unwrap();
            let out = apply(&src, &ed);
            assert_eq!((out.as_str(), out[c..].starts_with(after)), (wrap(e, a, w).as_str(), true));
        }
        let p = wrap("pmatrix", "", "  1 & 2");
        assert!(insert_row_edits(&p, &span(&p, "pmatrix"), 0).is_none());
        let list = "\\begin{itemize}\n  \\item First\n\\end{itemize}\n";
        let (e, c) = insert_list_item_edits(list, &span(list, "itemize"), list.find("First").unwrap()).unwrap();
        assert_eq!((apply(list, &e).as_str(), &apply(list, &e)[c..c + 1]), ("\\begin{itemize}\n  \\item First\n  \\item \n\\end{itemize}\n", "\n"));
        for (n, a, b, a2, b2) in [
            ("tabular", "{|l|c|}", "  a & b \\\\\n  \\hline\n  c & d", "{|l|c|c|}", "  a & b & \\\\\n  \\hline\n  c & d &"),
            ("tabular*", "{\\textwidth}[t]{lr}", "  a & b \\\\", "{\\textwidth}[t]{lrr}", "  a & b & \\\\"),
            ("bmatrix", "", "  1 & 2 \\\\ % x\n  3 & 4", "", "  1 & 2 & \\\\ % x\n  3 & 4 &"),
            ("tabular", "{ll}", "  a & b \\\\\r\n  c & d", "{lll}", "  a & b & \\\\\r\n  c & d &"),
            ("tikzcd", "", "  A & B \\\\\n  C & D", "", "  A & B & \\\\\n  C & D &"),
        ] { let s = wrap(n, a, b); assert_eq!(apply(&s, &add_column_edits(&s, &span(&s, n))), wrap(n, a2, b2)); }
        for (s, w) in [("lc", "lcc"), ("|l|r|", "|l|r|r|"), ("@{}lr@{}", "@{}lrr@{}"), ("p{3cm}", "p{3cm}l")] { assert_eq!(widen_spec(s), w); }
        let t = wrap("tabular", "{lc}", "  a & b \\\\\n  c & d");
        let (s, ed) = (span(&t, "tabular"), add_column_edits(&t, &span(&t, "tabular")));
        let out = apply(&t, &ed);
        assert_eq!((&out[add_column_cursor(&t, &s, t.find("a & b").unwrap(), &ed).unwrap()..][..3], &out[add_column_cursor(&t, &s, t.find("c & d").unwrap(), &ed).unwrap()..][..1]), (" \\\\", "\n"));
        for (f, n, y) in [
            (ALIGN_FAMILY, "align*", true), (ALIGN_FAMILY, "equation", false), (ALIGN_FAMILY, "tikzcd", true),
            (TABLE_FAMILY, "pmatrix", true), (TABLE_FAMILY, "align", false), (TABLE_FAMILY, "cd", true),
            (LIST_FAMILY, "itemize", true), (LIST_FAMILY, "enumerate*", true), (ROW_FAMILY, "gather*", true),
        ] { assert_eq!(in_fam(f, n), y, "{n}"); }
    }
}
