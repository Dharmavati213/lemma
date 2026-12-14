//! Editing commands: Toggle Comment, styles, inline/display math, delimiters, quotes, lines.

use super::{
    Editor, TexView, completion, ends_with_unescaped_backslash as esc_bs,
    envtools::line_bounds,
    indent_of,
    pairs::{self, DelimSize, MathDelimSpan, MathKind},
    typing::Mode,
};
use crate::{
    app::{self, ShortcutGroup},
    document::Document,
    ui::add_action,
    weak_cb,
    window::WindowState,
};
use adw::prelude::*;
use lemma_core::{Origin, TextEdit};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

type EditRes = Result<(Vec<TextEdit>, Range<usize>), &'static str>;
type Ctx<'a> = (&'a str, &'a str, &'a str);
type Cmd = (
    &'static str,
    &'static str,
    &'static [&'static str],
    fn(&WindowState, &Editor) -> Result<(), String>,
);

fn rep(range: Range<usize>, text: impl Into<String>) -> TextEdit {
    TextEdit {
        range,
        text: text.into(),
    }
}
fn eol_at(t: &str, e: usize) -> &'static str {
    ["\n", "\r\n"][usize::from(t[..e].ends_with('\r'))]
}

#[rustfmt::skip]
const ACTIONS: &[Cmd] = &[
    ("toggle-comment", "Toggle Comment", &["<Control>slash"], toggle_comment_in),
    ("bold", "Bold", &["<Control>b"], |_, e| style_in(e, Style::Bold)),
    ("italic", "Italic", &["<Control>i"], |_, e| style_in(e, Style::Italic)),
    ("emphasize", "Emphasize", &[], |_, e| style_in(e, Style::Emphasis)),
    ("monospace", "Monospace / Code", &["<Control><Alt>t"], |_, e| style_in(e, Style::Monospace)),
    ("underline", "Underline", &["<Control><Alt>u"], |_, e| style_in(e, Style::Underline)),
    ("inline-math", "Inline Math", &["<Control><Shift>m"], |_, e| inline_math_in(e)),
    ("display-math", "Display Math", &["<Control><Alt>m"], |_, e| display_math_in(e)),
    ("math-text", "Text in Math", &[], |_, e| style_in(e, Style::MathText)),
    ("toggle-left-right", "Toggle \\left / \\right", &[], |_, e| toggle_left_right_in(e)),
    ("cycle-delimiter-size", "Cycle Delimiter Size", &[], |_, e| cycle_delimiter_size_in(e)),
    ("insert-fraction", "Insert Fraction", &["<Control><Alt>slash"], |_, e| fraction_in(e)),
    ("smart-quotes", "LaTeX Quotes", &["<Control><Alt>apostrophe"], |_, e| smart_quotes_in(e)),
    ("duplicate-line", "Duplicate Line or Selection", &["<Control><Shift>d"], |_, e| duplicate_in(e)),
    ("move-line-up", "Move Line Up", &["<Alt>Up"], |_, e| move_lines_in(e, true)),
    ("move-line-down", "Move Line Down", &["<Alt>Down"], |_, e| move_lines_in(e, false)),
];
#[rustfmt::skip]
const DELIM_PRE: &[(&str, &str)] = &[
    ("", ""), ("\\left", "\\right"), ("\\bigl", "\\bigr"),
    ("\\Bigl", "\\Bigr"), ("\\biggl", "\\biggr"), ("\\Biggl", "\\Biggr"),
];
const VIM_KEYS: &[&str] = &["bold", "italic"];
const BIB_NO_BIBER: &str = "BibTeX reads lines starting with % in a .bib file: \
    Toggle Comment works there when biber reads it (biblatex)";
const UNMATCHED: &str = "The selection has unmatched braces";
const ENDS_IN_COMMENT: &str = "The selection ends in a comment";
const STARTS_IN_COMMENT: &str = "The selection starts in a comment";
const SPLITS_COMMAND: &str = "The selection starts or ends inside a command";
const NO_MATH_DELIM: &str = "No resizable delimiter pair at cursor";
const INVISIBLE_DELIM: &str = "Cannot resize delimiters with an invisible '.'";

pub fn comment_edits(lines: &[(usize, &str)]) -> Vec<TextEdit> {
    let mut f: Vec<_> = lines
        .iter()
        .copied()
        .filter(|(_, l)| !l.trim().is_empty())
        .collect();
    if f.is_empty() {
        return Vec::new();
    }
    let un = f
        .iter()
        .all(|(_, l)| l[indent_of(l).len()..].starts_with('%'));
    let sh = f.iter().fold(indent_of(f[0].1), |s, (_, l)| {
        &s[..s
            .bytes()
            .zip(indent_of(l).bytes())
            .take_while(|(a, b)| a == b)
            .count()]
    });
    f.reverse();
    f.into_iter()
        .map(|(s, l)| {
            if un {
                let i = indent_of(l).len();
                TextEdit::delete(s + i..s + i + 1 + usize::from(l[i + 1..].starts_with(' ')))
            } else {
                TextEdit::insert(s + sh.len(), "% ")
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Bold,
    Italic,
    Emphasis,
    Monospace,
    Underline,
    MathText,
}

impl Style {
    pub fn command(self, math: bool) -> &'static str {
        match (self, math) {
            (Self::Bold, false) => "\\textbf",
            (Self::Bold, true) => "\\mathbf",
            (Self::Italic, false) => "\\textit",
            (Self::Emphasis, false) => "\\emph",
            (Self::Italic | Self::Emphasis, true) => "\\mathit",
            (Self::Monospace, false) => "\\texttt",
            (Self::Monospace, true) => "\\mathtt",
            (Self::Underline, _) => "\\underline",
            (Self::MathText, _) => "\\text",
        }
    }
}

fn balanced(s: &str) -> bool {
    let (b, mut d, mut i) = (s.as_bytes(), 0i32, 0);
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b'%' => i += b[i..].iter().take_while(|&&c| c != b'\n').count(),
            b'{' => d += 1,
            b'}' if d <= 0 => return false,
            b'}' => d -= 1,
            _ => {}
        }
        i += 1;
    }
    d == 0
}

fn has_comment(l: &str) -> bool {
    l.match_indices('%').any(|(i, _)| !esc_bs(&l[..i]))
}

fn check_bounds(b: &str, sel: &str) -> Result<(), &'static str> {
    if esc_bs(b) || esc_bs(sel) {
        return Err(SPLITS_COMMAND);
    }
    let bc = has_comment(b);
    let ec = sel
        .rfind('\n')
        .map_or(bc || has_comment(sel), |i| has_comment(&sel[i + 1..]));
    match (bc, ec) {
        (false, true) => Err(ENDS_IN_COMMENT),
        (true, false) => Err(STARTS_IN_COMMENT),
        _ => Ok(()),
    }
}

// flags: bit 0 = check escapes, bit 1 = require balanced inner
fn find_wrap(
    (b, sel, a): Ctx<'_>,
    s: usize,
    (o, c): (&str, &str),
    f: u8,
) -> Option<(Range<usize>, Range<usize>, bool)> {
    let (e, ol, cl, esc, bal) = (s + sel.len(), o.len(), c.len(), f & 1 != 0, f & 2 != 0);
    if let Some(inn) = sel.strip_prefix(o).and_then(|x| x.strip_suffix(c))
        && !(o == "$" && sel.starts_with("$$"))
        && (!bal || balanced(inn))
        && (!esc || (!esc_bs(b) && (bal || !esc_bs(inn))))
    {
        return Some((s..s + ol, e - cl..e, true));
    }
    if let Some(h) = b.strip_suffix(o)
        && a.starts_with(c)
        && !(o == "$" && (h.ends_with('$') || a.starts_with("$$")))
        && (!esc || !esc_bs(h))
    {
        return Some((s - ol..s, e..e + cl, false));
    }
    None
}

fn unwrap_pair(
    s: usize,
    len: usize,
    or: Range<usize>,
    cr: Range<usize>,
    inc: bool,
) -> (Vec<TextEdit>, Range<usize>) {
    let r = if inc {
        s..s + len - or.len() - cr.len()
    } else {
        or.start..cr.start - or.len()
    };
    (vec![TextEdit::delete(cr), TextEdit::delete(or)], r)
}

fn wrap_pair(s: usize, sel: &str, o: &str, c: &str) -> (Vec<TextEdit>, Range<usize>) {
    let ol = o.len();
    if sel.is_empty() {
        return (vec![TextEdit::insert(s, format!("{o}{c}"))], s + ol..s + ol);
    }
    (
        vec![TextEdit::insert(s + sel.len(), c), TextEdit::insert(s, o)],
        s + ol..s + sel.len() + ol,
    )
}

fn toggle_delims(c: Ctx<'_>, s: usize, ps: &[(&str, &str)], f: u8) -> EditRes {
    for &p in ps {
        if let Some((or, cr, inc)) = find_wrap(c, s, p, f) {
            return Ok(unwrap_pair(s, c.1.len(), or, cr, inc));
        }
    }
    check_bounds(c.0, c.1)?;
    Ok(wrap_pair(s, c.1, ps[0].0, ps[0].1))
}

pub fn style_edits(st: Style, m: Mode, b: &str, sel: &str, a: &str, s: usize) -> EditRes {
    if !balanced(sel) {
        return Err(UNMATCHED);
    }
    let x = format!("{}{{", st.command(m == Mode::Math));
    let y = format!("{}{{", st.command(m != Mode::Math));
    toggle_delims((b, sel, a), s, &[(&x, "}"), (&y, "}")], 3)
}
pub fn inline_math_edits(b: &str, sel: &str, a: &str, s: usize) -> EditRes {
    toggle_delims((b, sel, a), s, &[("$", "$"), ("\\(", "\\)")], 1)
}
pub fn smart_quotes_edits(b: &str, sel: &str, a: &str, s: usize) -> EditRes {
    toggle_delims((b, sel, a), s, &[("``", "''")], 0)
}

pub fn display_math_edits(text: &str, start: usize, end: usize) -> EditRes {
    let (fl, ll) = (line_bounds(text, start), line_bounds(text, end));
    let c = (
        &text[fl.start..start],
        &text[start..end],
        &text[end..ll.end],
    );
    for p in [("\\[", "\\]"), ("$$", "$$")] {
        if let Some((mut or, mut cr, inc)) = find_wrap(c, start, p, 1) {
            if inc {
                let inn = &text[or.end..cr.start];
                let lead =
                    usize::from(inn.starts_with('\n')) + 2 * usize::from(inn.starts_with("\r\n"));
                let r = &inn[lead..];
                let tr = r
                    .rfind('\n')
                    .filter(|&i| r[i + 1..].trim().is_empty())
                    .map_or(0, |i| r.len() - i + usize::from(r[..i].ends_with('\r')));
                (or.end, cr.start) = (or.end + lead, cr.start - tr);
            }
            return Ok(unwrap_pair(start, c.1.len(), or, cr, inc));
        }
    }
    if fl.start > 0 && ll.end < text.len() {
        let (pl, nl) = (
            line_bounds(text, fl.start - 1),
            line_bounds(text, ll.end + 1),
        );
        if matches!(
            (text[pl.clone()].trim(), text[nl.clone()].trim()),
            ("\\[", "\\]") | ("$$", "$$")
        ) {
            let sh = fl.start - pl.start;
            let ed = vec![
                TextEdit::delete(ll.end..nl.end),
                TextEdit::delete(pl.start..fl.start),
            ];
            return Ok((ed, start - sh..end - sh));
        }
    }
    for p in [("$", "$"), ("\\(", "\\)")] {
        if let Some((or, cr, _)) = find_wrap(c, start, p, 1) {
            return promote_inline_math_edits(text, or, cr, start, end);
        }
    }
    check_bounds(c.0, c.1)?;
    let (eol, own) = (
        eol_at(text, fl.end),
        c.0.trim().is_empty() && c.2.trim().is_empty(),
    );
    let ind = ["", indent_of(c.0)][usize::from(own)];
    if c.1.is_empty() && own {
        let cur = start + 4 + eol.len() + ind.len();
        return Ok((
            vec![TextEdit::insert(
                start,
                format!("\\[{eol}{ind}  {eol}{ind}\\]"),
            )],
            cur..cur,
        ));
    }
    let (o, cl) = if !c.1.is_empty() && (own || c.1.contains('\n')) {
        (format!("\\[{eol}{ind}"), format!("{eol}{ind}\\]"))
    } else {
        ("\\[".into(), "\\]".into())
    };
    Ok(wrap_pair(start, c.1, &o, &cl))
}

fn trim_map<'t>(
    t: &'t str,
    o: &Range<usize>,
    c: &Range<usize>,
    bs: usize,
    ss: usize,
    se: usize,
) -> (&'t str, Range<usize>) {
    let raw = &t[o.end..c.start];
    let lead = raw.len() - raw.trim_start().len();
    let tr = raw[lead..].trim_end();
    let r = if ss >= o.end && se <= c.start {
        let f = |p: usize| bs + p.saturating_sub(o.end + lead).min(tr.len());
        f(ss)..f(se)
    } else {
        bs..bs + usize::from(ss < se) * tr.len()
    };
    (tr, r)
}

pub fn promote_inline_math_edits(
    text: &str,
    o: Range<usize>,
    c: Range<usize>,
    ss: usize,
    se: usize,
) -> EditRes {
    let (fl, ll) = (line_bounds(text, o.start), line_bounds(text, c.end));
    let (bef, aft) = (&text[fl.start..o.start], &text[c.end..ll.end]);
    let (eol, ind) = (eol_at(text, fl.end), indent_of(&text[fl]));
    let (hb, ha) = (!bef.trim().is_empty(), !aft.trim().is_empty());
    let tb = usize::from(hb) * (bef.len() - bef.trim_end_matches([' ', '\t']).len());
    let aw = usize::from(ha) * (aft.len() - aft.trim_start_matches([' ', '\t']).len());
    let (ta, suf) = if aw > 0 {
        (aw, format!("{eol}{ind}"))
    } else {
        (0, String::new())
    };
    let pre = if hb {
        format!("{eol}{ind}")
    } else {
        String::new()
    };
    let hdr = format!("{pre}\\[{eol}{ind}  ");
    let (tr, range) = trim_map(text, &o, &c, o.start - tb + hdr.len(), ss, se);
    Ok((
        vec![rep(
            o.start - tb..c.end + ta,
            format!("{hdr}{tr}{eol}{ind}\\]{suf}"),
        )],
        range,
    ))
}

pub fn demote_display_math_edits(
    text: &str,
    o: Range<usize>,
    c: Range<usize>,
    ss: usize,
    se: usize,
) -> EditRes {
    let (tr, range) = trim_map(text, &o, &c, o.start + 1, ss, se);
    if esc_bs(tr) {
        return Err(SPLITS_COMMAND);
    }
    if tr.rsplit('\n').next().is_some_and(has_comment) {
        return Err(ENDS_IN_COMMENT);
    }
    Ok((vec![rep(o.start..c.end, format!("${tr}$"))], range))
}

pub(crate) fn resize_delim_edits(
    sp: &MathDelimSpan,
    target: DelimSize,
    ss: usize,
    se: usize,
) -> EditRes {
    if sp.open_delim.is_empty() || sp.close_delim.is_empty() {
        return Err(NO_MATH_DELIM);
    }
    if target != DelimSize::LeftRight && (sp.open_delim == "." || sp.close_delim == ".") {
        return Err(INVISIBLE_DELIM);
    }
    let (op, cp) = DELIM_PRE[target as usize];
    let (no, nc) = (
        format!("{op}{}", sp.open_delim),
        format!("{cp}{}", sp.close_delim),
    );
    let d1 = no.len() as isize - sp.open.len() as isize;
    let d2 = nc.len() as isize - sp.close.len() as isize;
    let m = |o: usize| match () {
        _ if o <= sp.open.start => o,
        _ if o < sp.open.end => sp.open.start,
        _ if o <= sp.close.start => (o as isize + d1) as usize,
        _ if o < sp.close.end => (sp.close.start as isize + d1) as usize,
        _ => (o as isize + d1 + d2) as usize,
    };
    Ok((
        vec![rep(sp.close.clone(), nc), rep(sp.open.clone(), no)],
        m(ss)..m(se),
    ))
}

pub fn fraction_edits(before: &str, sel: &str, s: usize) -> EditRes {
    if !balanced(sel) {
        return Err(UNMATCHED);
    }
    check_bounds(before, sel)?;
    if sel.is_empty() {
        return Ok((vec![TextEdit::insert(s, "\\frac{}{}")], s + 6..s + 6));
    }
    let d = s + 8 + sel.len();
    let ed = vec![
        TextEdit::insert(s + sel.len(), "}{}"),
        TextEdit::insert(s, "\\frac{"),
    ];
    Ok((ed, d..d))
}

pub fn duplicate_edits(text: &str, s: usize, e: usize) -> (Vec<TextEdit>, Range<usize>) {
    if s < e {
        return (vec![TextEdit::insert(e, &text[s..e])], e..e + (e - s));
    }
    let l = line_bounds(text, s);
    let eol = eol_at(text, l.end);
    let ce = l.end - usize::from(eol.len() == 2);
    let cur = ce + eol.len() + (s.min(ce) - l.start);
    (
        vec![TextEdit::insert(ce, format!("{eol}{}", &text[l.start..ce]))],
        cur..cur,
    )
}

pub fn move_lines_edits(
    text: &str,
    s: usize,
    e: usize,
    up: bool,
) -> Option<(Vec<TextEdit>, Range<usize>)> {
    let ce = |r: &Range<usize>| r.end - usize::from(text[r.start..r.end].ends_with('\r'));
    let fl = line_bounds(text, s);
    let ll = line_bounds(
        text,
        e - usize::from(e > fl.end && text[..e].ends_with('\n')),
    );
    let (bs, bce) = (fl.start, ce(&ll));
    let (a, b, sh) = if up {
        let pl = line_bounds(text, bs.checked_sub(1)?);
        (pl.start..ce(&pl), bs..bce, -((bs - pl.start) as isize))
    } else {
        let nl = (ll.end < text.len()).then(|| line_bounds(text, ll.end + 1))?;
        let nce = ce(&nl);
        (bs..bce, nl.start..nce, (nce - bce) as isize)
    };
    let sw = format!(
        "{}{}{}",
        &text[b.clone()],
        &text[a.end..b.start],
        &text[a.clone()]
    );
    let mv = |p: usize| (p as isize + sh).clamp(0, text.len() as isize) as usize;
    Some((vec![rep(a.start..b.end, sw)], mv(s)..mv(e)))
}

// ───────────── Commands ─────────────

pub fn install(state: &Rc<WindowState>) {
    for &(name, label, _, f) in ACTIONS {
        add_action(
            &state.window,
            name,
            weak_cb!(state, |st| {
                if let Some(ed) = st.active_editor()
                    && let Err(m) = f(&st, &ed)
                {
                    st.toast(&m);
                }
            }),
        );
        let un = VIM_KEYS
            .contains(&name)
            .then_some("Turn off Vim mode first");
        app::describe_action(&format!("win.{name}"), label, ShortcutGroup::Editing, un);
    }
    let acc: Vec<_> = ACTIONS
        .iter()
        .filter(|a| !a.2.is_empty())
        .map(|a| (format!("win.{}", a.0), a.2))
        .collect();
    let refs: Vec<_> = acc.iter().map(|(n, k)| (n.as_str(), *k)).collect();
    app::set_default_accels(state, &refs);
    follow_vim(state);
    if let Some(a) = state.window.lookup_action("toggle-vim") {
        a.connect_notify_local(Some("state"), weak_cb!(state, |st, _a, _p| follow_vim(&st)));
    }
    let ctl = gtk::EventControllerKey::new();
    ctl.set_propagation_phase(gtk::PropagationPhase::Capture);
    ctl.set_name(Some("lemma-editing-text-field-keys"));
    let weak = Rc::downgrade(state);
    ctl.connect_key_pressed(move |c, kv, _, mods| {
        let Some(st) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let Some(f) = GtkWindowExt::focus(&st.window)
            .filter(|w| (w.is::<gtk::Text>() || w.is::<gtk::TextView>()) && !w.is::<TexView>())
        else {
            return glib::Propagation::Proceed;
        };
        let ours = ACTIONS.iter().any(|&(n, _, _, _)| {
            st.window.lookup_action(n).is_some_and(|a| a.is_enabled())
                && crate::palette::accel_matches(&st, &format!("win.{n}"), kv, mods)
        });
        if !ours {
            return glib::Propagation::Proceed;
        }
        c.forward(&f);
        glib::Propagation::Stop
    });
    state.window.add_controller(ctl);
}

fn follow_vim(st: &WindowState) {
    for n in VIM_KEYS {
        if let Some(a) = st
            .window
            .lookup_action(n)
            .and_then(|a| a.downcast::<gio::SimpleAction>().ok())
        {
            a.set_enabled(!st.vim_enabled());
        }
    }
}

pub fn biber_reads_bibliographies(state: &WindowState) -> bool {
    let loaders: Vec<PathBuf> = state
        .workspace
        .index
        .borrow()
        .files
        .iter()
        .filter(|(_, f)| f.packages.iter().any(|x| x == "biblatex"))
        .map(|(p, _)| p.clone())
        .collect();
    let mut bib = !loaders.is_empty();
    for doc in state.workspace.documents() {
        if !completion::is_latex(doc.path()) {
            continue;
        }
        let (u, b) = doc.with_text(|t| (crate::paste::uses_biblatex(t), bibtex_backend(t)));
        if b {
            return false;
        }
        bib |= u;
    }
    bib && !loaders.iter().any(|p| {
        state.workspace.get(p).is_none()
            && crate::fsutil::read_regular_bounded(p, 256 << 10).is_some_and(|t| bibtex_backend(&t))
    })
}

fn bibtex_backend(text: &str) -> bool {
    text.lines().any(|l| {
        let l = crate::paste::strip_comment(l);
        l.match_indices("backend").any(|(i, _)| {
            l[i + 7..]
                .trim_start()
                .strip_prefix('=')
                .is_some_and(|v| v.trim_start().starts_with("bibtex"))
        })
    })
}

fn sel(ed: &Editor) -> (gtk::TextIter, gtk::TextIter, bool) {
    let buf = ed.buffer();
    let cur = buf.iter_at_mark(&buf.get_insert());
    buf.selection_bounds()
        .map_or((cur, cur, false), |(a, b)| (a, b, cur == a))
}
fn sel_off(ed: &Editor) -> (usize, usize, bool) {
    let (a, b, s) = sel(ed);
    (
        ed.document().byte_offset(&a),
        ed.document().byte_offset(&b),
        s,
    )
}
fn mode_at(doc: &Document, off: usize) -> Mode {
    let ls = {
        let i = doc.line_index();
        i.line_start(i.line_of(off))
    };
    Mode::of(&doc.context_at_byte(off), |at| {
        doc.context_at_byte(ls + at as usize)
    })
}

fn apply_sel(ed: &Editor, edits: &[TextEdit], r: Range<usize>, at_s: bool) -> Result<(), String> {
    let (doc, buf) = (ed.document(), ed.buffer());
    doc.apply_edits(edits, Origin::User)
        .map_err(|e| format!("Could not change the text: {e}"))?;
    if let (Some(a), Some(b)) = (doc.iter_at_byte(r.start), doc.iter_at_byte(r.end)) {
        if at_s {
            buf.select_range(&a, &b);
        } else {
            buf.select_range(&b, &a);
        }
    }
    ed.view().scroll_mark_onscreen(&buf.get_insert());
    Ok(())
}

fn run_slices(
    ed: &Editor,
    err: &str,
    keep: bool,
    f: impl FnOnce(&str, &str, &str, usize) -> EditRes,
) -> Result<(), String> {
    if !completion::is_latex(ed.document().path()) {
        return Err(err.into());
    }
    let (doc, buf) = (ed.document(), ed.buffer());
    let (a, b, at_s) = sel(ed);
    let (mut ls, mut le) = (a, b);
    ls.set_line_offset(0);
    if !le.ends_line() {
        le.forward_to_line_end();
    }
    let sl = |x: &gtk::TextIter, y: &gtk::TextIter| buf.slice(x, y, true).to_string();
    let (edits, r) = f(&sl(&ls, &a), &sl(&a, &b), &sl(&b, &le), doc.byte_offset(&a))?;
    apply_sel(ed, &edits, r, keep && at_s)
}

pub fn toggle_comment_in(state: &WindowState, editor: &Editor) -> Result<(), String> {
    let doc = editor.document();
    if !crate::document::language_for(doc.path())
        .is_some_and(|l| matches!(l.id().as_str(), "latex" | "bibtex"))
    {
        return Err("Toggle Comment works in LaTeX and BibTeX documents".into());
    }
    if !completion::is_latex(doc.path()) && !biber_reads_bibliographies(state) {
        return Err(BIB_NO_BIBER.into());
    }
    let (s, e, _) = sel_off(editor);
    let starts: Vec<_> = {
        let idx = doc.line_index();
        let (f, mut l) = (idx.line_of(s), idx.line_of(e));
        if l > f && e == idx.line_start(l) {
            l -= 1;
        }
        (f..=l).map(|n| (n, idx.line_start(n))).collect()
    };
    let owned: Vec<_> = starts
        .into_iter()
        .filter_map(|(n, p)| Some((p, doc.line_text(n)?)))
        .collect();
    let refs: Vec<_> = owned.iter().map(|(p, l)| (*p, l.as_str())).collect();
    let edits = comment_edits(&refs);
    if !edits.is_empty() {
        doc.apply_edits(&edits, Origin::User)
            .map_err(|er| format!("Could not change the text: {er}"))?;
        editor
            .view()
            .scroll_mark_onscreen(&editor.buffer().get_insert());
    }
    Ok(())
}

pub fn style_in(ed: &Editor, style: Style) -> Result<(), String> {
    run_slices(
        ed,
        "Text formatting commands work in LaTeX documents",
        true,
        |b, s, a, st| style_edits(style, mode_at(ed.document(), st), b, s, a, st),
    )
}

fn math_toggle_in(ed: &Editor, inl: bool) -> Result<(), String> {
    let msg = [
        "Display Math works in LaTeX documents",
        "Inline Math works in LaTeX documents",
    ][usize::from(inl)];
    if !completion::is_latex(ed.document().path()) {
        return Err(msg.into());
    }
    let (doc, (s, e, at_s)) = (ed.document(), sel_off(ed));
    if let Some(sp) = pairs::enclosing_math(ed, s)
        && ((inl && matches!(sp.kind, MathKind::Bracket | MathKind::DoubleDollar))
            || (!inl && matches!(sp.kind, MathKind::Dollar | MathKind::Paren)))
        && e <= sp.close.end
        && (mode_at(doc, s) == Mode::Math || (s == sp.open.start && e == sp.close.end))
    {
        let (edts, r) = doc.with_text(|t| {
            if inl {
                demote_display_math_edits(t, sp.open, sp.close, s, e)
            } else {
                promote_inline_math_edits(t, sp.open, sp.close, s, e)
            }
        })?;
        return apply_sel(ed, &edts, r, at_s);
    }
    if inl {
        return run_slices(ed, msg, true, inline_math_edits);
    }
    let (edts, r) = doc.with_text(|t| display_math_edits(t, s, e))?;
    apply_sel(ed, &edts, r, at_s)
}

pub fn inline_math_in(ed: &Editor) -> Result<(), String> {
    math_toggle_in(ed, true)
}
pub fn display_math_in(ed: &Editor) -> Result<(), String> {
    math_toggle_in(ed, false)
}

fn resize_delim_in(ed: &Editor, next: fn(DelimSize) -> DelimSize) -> Result<(), String> {
    if !completion::is_latex(ed.document().path()) {
        return Err("Delimiter commands work in LaTeX documents".into());
    }
    let (s, e, at_s) = sel_off(ed);
    let sp = pairs::enclosing_math_delim(ed, s).ok_or_else(|| NO_MATH_DELIM.to_owned())?;
    let (edits, r) = resize_delim_edits(&sp, next(sp.size), s, e)?;
    apply_sel(ed, &edits, r, at_s)
}

pub fn toggle_left_right_in(ed: &Editor) -> Result<(), String> {
    resize_delim_in(ed, |s| {
        [DelimSize::LeftRight, DelimSize::Bare][usize::from(s == DelimSize::LeftRight)]
    })
}
pub fn cycle_delimiter_size_in(ed: &Editor) -> Result<(), String> {
    use DelimSize::*;
    resize_delim_in(ed, |s| {
        [LeftRight, Big, BigCap, Bigg, Bare, Bare][s as usize]
    })
}
pub fn fraction_in(ed: &Editor) -> Result<(), String> {
    run_slices(
        ed,
        "Insert Fraction works in LaTeX documents",
        false,
        |b, s, _, st| fraction_edits(b, s, st),
    )
}
pub fn smart_quotes_in(ed: &Editor) -> Result<(), String> {
    run_slices(
        ed,
        "LaTeX Quotes works in LaTeX documents",
        true,
        smart_quotes_edits,
    )
}
pub fn duplicate_in(ed: &Editor) -> Result<(), String> {
    let (s, e, at_s) = sel_off(ed);
    let (edits, r) = ed.document().with_text(|t| duplicate_edits(t, s, e));
    apply_sel(ed, &edits, r, at_s)
}
pub fn move_lines_in(ed: &Editor, up: bool) -> Result<(), String> {
    let (s, e, at_s) = sel_off(ed);
    let Some((edits, r)) = ed.document().with_text(|t| move_lines_edits(t, s, e, up)) else {
        return Ok(());
    };
    apply_sel(ed, &edits, r, at_s)
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    fn apply(t: &str, ed: &[TextEdit]) -> String {
        assert!(ed.windows(2).all(|w| w[1].range.end <= w[0].range.start));
        let mut s = t.to_owned(); lemma_core::apply_all(&mut s, ed); s
    }
    fn wm(text: &str, f: impl FnOnce(&str, usize, usize) -> EditRes) -> Result<String, &'static str> {
        let m: Vec<_> = text.match_indices('|').map(|(i, _)| i).collect();
        let (s, e) = match m[..] { [a] => (a, a), [a, b] => (a, b - 1), _ => panic!("{text:?}") };
        let plain = text.replace('|', "");
        let (edits, r) = f(&plain, s, e)?;
        let mut out = apply(&plain, &edits);
        if r.is_empty() { out.insert(r.start, '|'); } else { out.insert(r.end, '|'); out.insert(r.start, '|'); }
        Ok(out)
    }
    fn sl(p: &str, s: usize, e: usize) -> (&str, &str, &str) {
        (&p[p[..s].rfind('\n').map_or(0, |i| i + 1)..s], &p[s..e], &p[e..p[e..].find('\n').map_or(p.len(), |i| e + i)])
    }
    #[test]
    fn comments_styles_math_lines_and_delims() {
        let tog = |t: &str| {
            let mut at = 0;
            let ls: Vec<_> = t.split('\n').map(|l| { let s = at; at += l.len() + 1; (s, l) }).collect();
            apply(t, &comment_edits(&ls))
        };
        for (src, want) in [
            ("a", "% a"), ("a\n  b\n\n  c", "% a\n%   b\n\n%   c"), ("  a\n    b", "  % a\n  %   b"),
            ("\tx\n\t\ty", "\t% x\n\t% \ty"), ("  a\n\tb", "%   a\n% \tb"), ("% a\nb", "% % a\n% b"),
            ("\\% of all", "% \\% of all"), ("x % note", "% x % note"), ("a\r\n\r\nb\r", "% a\r\n\r\n% b\r"),
            ("% a", "a"), ("%a", "a"), ("%  a", " a"), ("%% a", "% a"), ("  % a\n  %   b\n\n%c", "  a\n    b\n\nc"), ("% a\r\n%\r", "a\r\n\r"),
        ] { assert_eq!(tog(src), want); }
        for t in ["a", "\\begin{figure}\n  \\centering\n\n  \\includegraphics{x}\n\\end{figure}", "% a\nb\n  %c", "\tx\n  y"] { assert_eq!(tog(&tog(t)), t); }
        assert!(comment_edits(&[(0, ""), (1, "  "), (4, "\t")]).is_empty());
        for (s, y) in [
            ("\\usepackage[backend=bibtex]{biblatex}\n", true), ("\\usepackage[style=alphabetic, backend = bibtex8]{biblatex}", true),
            ("\\ExecuteBibliographyOptions{backend=bibtexu}", true), ("\\usepackage[backend=biber]{biblatex}", false),
            ("\\usepackage{biblatex}", false), ("% \\usepackage[backend=bibtex]{biblatex}", false),
        ] { assert_eq!(bibtex_backend(s), y); }
        let styled = |st, t| wm(t, |p, s, e| {
            let (b, x, a) = sl(p, s, e);
            let m = if p[..s].matches('$').count() % 2 == 1 { Mode::Math } else if b.contains('%') { Mode::Off } else { Mode::Text };
            style_edits(st, m, b, x, a, s)
        });
        use Style::*;
        for (st, s, w) in [
            (Bold, "a |word| b", "a \\textbf{|word|} b"), (Italic, "a |word| b", "a \\textit{|word|} b"),
            (Emphasis, "a |word| b", "a \\emph{|word|} b"), (Bold, "|two\nlines|", "\\textbf{|two\nlines|}"),
            (Bold, "a |b", "a \\textbf{|}b"), (Emphasis, "|", "\\emph{|}"), (Bold, "a |\\textbf{word}| b", "a |word| b"),
            (Bold, "a \\textbf{|word|} b", "a |word| b"), (Emphasis, "\\emph{|}", "|"), (Italic, "x \\textit{|a {b} c|}", "x |a {b} c|"),
            (Bold, "|\\textbf{a\\}}|", "|a\\}|"), (Bold, "$|x|$", "$\\mathbf{|x|}$"), (Italic, "$|x|$", "$\\mathit{|x|}$"),
            (Emphasis, "$|x|$", "$\\mathit{|x|}$"), (Bold, "$|\\textbf{x}|$", "$|x|$"), (Bold, "|\\mathbf{x}|", "|x|"),
            (Bold, "|\\textbf{a} and \\textbf{b}|", "\\textbf{|\\textbf{a} and \\textbf{b}|}"),
            (Bold, "\\textbf{a|b|}", "\\textbf{a\\textbf{|b|}}"), (Bold, "\\textbf{|a|b}", "\\textbf{\\textbf{|a|}b}"),
            (Bold, "\\\\textbf{|x|}", "\\\\textbf{\\textbf{|x|}}"), (Bold, "|a \\{ b|", "\\textbf{|a \\{ b|}"),
            (Bold, "|a % {\nb|", "\\textbf{|a % {\nb|}"), (Bold, "% |a % b|", "% \\textbf{|a % b|}"),
            (Bold, "% |a\nb % c|", "% \\textbf{|a\nb % c|}"), (Bold, "|50\\%|", "\\textbf{|50\\%|}"),
            (Bold, "|a\\\\|", "\\textbf{|a\\\\|}"), (Bold, "a\\\\|b|", "a\\\\\\textbf{|b|}"),
            (Monospace, "a |code| b", "a \\texttt{|code|} b"), (Monospace, "$|x|$", "$\\mathtt{|x|}$"),
            (Monospace, "a \\texttt{|code|} b", "a |code| b"), (Underline, "a |word| b", "a \\underline{|word|} b"),
            (Underline, "|\\underline{word}|", "|word|"), (MathText, "$x |for all| y$", "$x \\text{|for all|} y$"),
            (MathText, "$x \\text{|for all|} y$", "$x |for all| y$"), (MathText, "$x |\\text{for all}| y$", "$x |for all| y$"),
            (MathText, "$x | y$", "$x \\text{|} y$"), (MathText, "$x \\text{|} y$", "$x | y$"),
        ] { assert_eq!(styled(st, s).as_deref(), Ok(w), "{st:?} {s:?}"); }
        for (st, s, e) in [
            (Bold, "|a}| b", UNMATCHED), (Bold, "|{a| b}", UNMATCHED), (Bold, "|a % b|", ENDS_IN_COMMENT),
            (Bold, "|a\nb % c|", ENDS_IN_COMMENT), (Bold, "% |a\nb|", STARTS_IN_COMMENT),
            (Bold, "|50\\|%", SPLITS_COMMAND), (Bold, "\\|textbf|", SPLITS_COMMAND), (Italic, "x \\|", SPLITS_COMMAND),
        ] { assert_eq!(styled(st, s), Err(e)); }
        let inl = |s| wm(s, |p, a, b| { let (x, y, z) = sl(p, a, b); inline_math_edits(x, y, z, a) });
        for (s, w) in [("let |x + 1| be", "let $|x + 1|$ be"), ("let $|x + 1|$ be", "let |x + 1| be"), ("let |$x + 1$| be", "let |x + 1| be"), ("let \\(|x|\\) be", "let |x| be"), ("a |b", "a $|$b"), ("a $|$b", "a |b")] {
            assert_eq!(inl(s).as_deref(), Ok(w));
        }
        for (s, w) in [
            ("  |x = 1|", "  \\[\n  |x = 1|\n  \\]"), ("  \\[\n  |x = 1|\n  \\]", "  |x = 1|"), ("a |x| b", "a \\[|x|\\] b"),
            ("a \\[|x|\\] b", "a |x| b"), ("  |", "  \\[\n    |\n  \\]"), ("  |$x + 1$|", "  \\[\n    |x + 1|\n  \\]"),
            ("We have |$x + 1$| here.", "We have\n\\[\n  |x + 1|\n\\]\nhere."), ("We have $|x + 1|$ here.", "We have\n\\[\n  |x + 1|\n\\]\nhere."),
            ("We have |\\(x + 1\\)|.", "We have\n\\[\n  |x + 1|\n\\]."),
        ] { assert_eq!(wm(s, display_math_edits).as_deref(), Ok(w)); }
        let pro = wm("  $x |+ 1$", |p, s, e| promote_inline_math_edits(p, 2..3, 8..9, s, e)).unwrap();
        assert_eq!(pro, "  \\[\n    x |+ 1\n  \\]");
        assert_eq!(wm(&pro, |p, s, e| demote_display_math_edits(p, 2..4, 17..19, s, e)).as_deref(), Ok("  $x |+ 1$"));
        assert_eq!(wm("  $$|x + 1|$$", |p, s, e| demote_display_math_edits(p, 2..4, 9..11, s, e)).as_deref(), Ok("  $|x + 1|$"));
        assert_eq!(wm("\\[\n  x |+ 1 % note\n\\]", |p, s, e| demote_display_math_edits(p, 0..2, 18..20, s, e)), Err(ENDS_IN_COMMENT));
        let frac = |s| wm(s, |p, a, b| fraction_edits(sl(p, a, b).0, &p[a..b], a));
        let qt = |s| wm(s, |p, a, b| { let (x, y, z) = sl(p, a, b); smart_quotes_edits(x, y, z, a) });
        assert_eq!((frac("$|$").as_deref(), frac("$|a+b|$").as_deref()), (Ok("$\\frac{|}{}$"), Ok("$\\frac{a+b}{|}$")));
        assert_eq!((qt("say |hello| now").as_deref(), qt("say ``|hello|'' now").as_deref(), qt("a |b").as_deref()), (Ok("say ``|hello|'' now"), Ok("say |hello| now"), Ok("a ``|''b")));
        assert_eq!((wm("one\ntw|o\nthree", |p, a, b| Ok(duplicate_edits(p, a, b))).as_deref(), wm("a |word| b", |p, a, b| Ok(duplicate_edits(p, a, b))).as_deref()), (Ok("one\ntwo\ntw|o\nthree"), Ok("a word|word| b")));
        let mv = |s, u| wm(s, |p, a, b| move_lines_edits(p, a, b, u).ok_or("edge"));
        assert_eq!((mv("one\ntw|o\nthree", true).as_deref(), mv("one\ntw|o\nthree", false).as_deref(), mv("on|e\ntwo", true), mv("one\ntw|o", false), mv("a\n|b\nc|\nd", true).as_deref()),
            (Ok("tw|o\none\nthree"), Ok("one\nthree\ntw|o"), Err("edge"), Err("edge"), Ok("|b\nc|\na\nd")));
        let sp = |size, open, close, o: &str, c: &str| MathDelimSpan { kind: pairs::PairKind::Paren, size, open, close, open_delim: o.into(), close_delim: c.into() };
        let mut cur = "$(x |+ y)$".to_owned();
        for (sz, nxt, o, c, want) in [
            (DelimSize::Bare, DelimSize::LeftRight, 1..2, 7..8, "$\\left(x |+ y\\right)$"),
            (DelimSize::LeftRight, DelimSize::Big, 1..7, 12..19, "$\\bigl(x |+ y\\bigr)$"),
            (DelimSize::Big, DelimSize::BigCap, 1..7, 12..18, "$\\Bigl(x |+ y\\Bigr)$"),
            (DelimSize::BigCap, DelimSize::Bigg, 1..7, 12..18, "$\\biggl(x |+ y\\biggr)$"),
            (DelimSize::Bigg, DelimSize::Bare, 1..8, 13..20, "$(x |+ y)$"),
        ] { cur = wm(&cur, |_, a, b| resize_delim_edits(&sp(sz, o, c, "(", ")"), nxt, a, b)).unwrap(); assert_eq!(cur, want); }
        let n1 = wm("$\\langle |u, v \\rangle$", |_, a, b| resize_delim_edits(&sp(DelimSize::Bare, 1..8, 14..21, "\\langle", "\\rangle"), DelimSize::LeftRight, a, b)).unwrap();
        assert_eq!((n1.as_str(), wm(&n1, |_, a, b| resize_delim_edits(&sp(DelimSize::LeftRight, 1..13, 19..32, "\\langle", "\\rangle"), DelimSize::Bare, a, b)).as_deref()),
            ("$\\left\\langle |u, v \\right\\rangle$", Ok("$\\langle |u, v \\rangle$")));
        let inv = sp(DelimSize::LeftRight, 1..8, 11..18, "\\{", ".");
        assert_eq!((resize_delim_edits(&inv, DelimSize::Bare, 9, 9), resize_delim_edits(&inv, DelimSize::Big, 9, 9)), (Err(INVISIBLE_DELIM), Err(INVISIBLE_DELIM)));
    }
}
