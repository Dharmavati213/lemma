//! Environment tools: live rename, Change/Wrap Environment, Toggle Star, Delete Environment.

use super::{
    Editor, buffer_is_dark, clamp_rect_to_view, completion,
    pairs::{self, EnvSpan, MathKind, Pair, PairKind, Partner, Side},
};
use crate::{
    app::{self, ShortcutGroup},
    document::{Document, ObserverId},
    ui::{IdleCoalescer, SignalGroup, add_action},
    weak_cb,
    window::WindowState,
};
use adw::prelude::*;
use gtk::gdk;
use lemma_core::{Origin, TextEdit};
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::ops::Range;
use std::rc::{Rc, Weak};

pub const LINK_TAG: &str = "lemma-env-link";
pub const DISPLAY_BRACKETS: &str = "\\[…\\]";

const COMMON_ENVS: &str = "equation equation* align align* gather gather* multline* aligned \
    cases pmatrix bmatrix tikzcd theorem lemma proposition corollary definition remark example \
    proof itemize enumerate figure table tabular frame";
#[rustfmt::skip]
const FAMILIES: &[(&str, &str, u8)] = &[
    ("theorem lemma proposition corollary definition remark example conjecture claim proof", "", 1),
    ("equation equation* align align* gather gather* multline* multline flalign* flalign alignat* alignat",
     "xalignat xxalignat eqnarray split dmath dgroup empheq IEEEeqnarray", 2),
    ("pmatrix bmatrix Bmatrix vmatrix Vmatrix matrix smallmatrix cases aligned array tikzcd",
     "dcases rcases drcases alignedat gathered cd", 0),
    ("itemize enumerate description", "", 0),
];
const NO_ENV: &str = "Put the cursor inside an environment";

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

#[rustfmt::skip]
fn rep(range: Range<usize>, text: impl Into<String>) -> TextEdit { TextEdit { range, text: text.into() } }
#[rustfmt::skip]
pub fn name_range(tok: &str) -> Option<Range<usize>> { let (o, c) = (tok.find('{')? + 1, tok.rfind('}')?); (o <= c).then_some(o..c) }
#[rustfmt::skip]
fn bad_char(s: &str) -> bool { s.chars().any(|c| matches!(c, '{' | '}' | '\\' | '%' | '#' | '$') || c.is_whitespace()) }
#[rustfmt::skip]
pub fn name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() { Some("Type an environment name") }
    else if bad_char(name) { Some("An environment name cannot contain braces, \\, %, #, $ or spaces") }
    else { None }
}
#[rustfmt::skip]
pub fn toggle_star(name: &str) -> String { name.strip_suffix('*').map_or_else(|| format!("{name}*"), str::to_owned) }
#[rustfmt::skip]
fn is_bracket_target(n: &str) -> bool { matches!(n, "\\[" | "\\[\\]" | "\\[…\\]" | "\\[...\\]") }
#[rustfmt::skip]
fn change_name_problem(n: &str) -> Option<&'static str> { (!is_bracket_target(n)).then(|| name_problem(n)).flatten() }
#[rustfmt::skip]
pub fn bracket_to_env_edits(b: &Range<usize>, e: &Range<usize>, new: &str) -> Vec<TextEdit> {
    vec![rep(e.clone(), format!("\\end{{{new}}}")), rep(b.clone(), format!("\\begin{{{new}}}"))]
}
#[rustfmt::skip]
pub fn env_to_bracket_edits(span: &EnvSpan) -> Vec<TextEdit> { vec![rep(span.end.clone(), "\\]"), rep(span.begin.clone(), "\\[")] }
#[rustfmt::skip]
pub fn rename_edits(text: &str, span: &EnvSpan, new: &str) -> Option<Vec<TextEdit>> {
    let at = |t: &Range<usize>| name_range(text.get(t.clone())?).map(|r| t.start + r.start..t.start + r.end);
    Some(vec![rep(at(&span.end)?, new), rep(at(&span.begin)?, new)])
}
#[rustfmt::skip]
pub(crate) fn line_bounds(text: &str, at: usize) -> Range<usize> {
    text[..at].rfind('\n').map_or(0, |i| i + 1)..text[at..].find('\n').map_or(text.len(), |i| at + i)
}
pub(crate) fn indent_of(line: &str) -> &str {
    super::indent_of(line)
}

#[rustfmt::skip]
pub(crate) fn arguments_len(s: &str, brackets_only: bool) -> usize {
    let (b, mut end, mut i) = (s.as_bytes(), 0, 0);
    loop {
        i += s[i..].len() - s[i..].trim_start_matches([' ', '\t']).len();
        let c = match b.get(i) { Some(b'[') => b']', Some(b'{') if !brackets_only => b'}', _ => return end };
        let (o, mut d, mut j) = (b[i], 0i32, i);
        while j < b.len() {
            match b[j] { b'\\' => j += 1, b'\n' => return end, x => d += i32::from(x == o) - i32::from(x == c) }
            if d == 0 { break; }
            j += 1;
        }
        if d != 0 { return end; }
        i = j + 1; end = i;
    }
}

#[rustfmt::skip]
fn whole_line(t: &str, l: Range<usize>) -> Range<usize> {
    if l.end < t.len() { l.start..l.end + 1 }
    else if l.start > 0 { l.start - 1 - usize::from(t[..l.start - 1].ends_with('\r'))..l.end }
    else { l }
}

#[rustfmt::skip]
pub fn delete_edits(text: &str, span: &EnvSpan) -> Vec<TextEdit> {
    let (el, bl) = (line_bounds(text, span.end.start), line_bounds(text, span.begin.start));
    let (be, ae) = (&text[el.start..span.end.start], &text[span.end.end..el.end]);
    let end_del = if be.trim().is_empty() && ae.trim().is_empty() { whole_line(text, el.clone()) }
        else if ae.trim().is_empty() { el.start + be.trim_end().len()..el.end - usize::from(ae.ends_with('\r')) }
        else { span.end.clone() };
    let mut edits = vec![TextEdit::delete(end_del)];
    if el.start > bl.end {
        let (base, mut at, mut ls) = (indent_of(&text[bl.clone()]), bl.end + 1, Vec::new());
        for raw in text[at..el.start].split_inclusive('\n') {
            let l = raw.trim_end_matches('\n');
            if !l.trim().is_empty() { ls.push((at, l)); }
            at += raw.len();
        }
        let extra = ls.iter().fold(usize::MAX, |m, (_, l)| m.min(l.strip_prefix(base).map_or(0, |r| indent_of(r).len())));
        if extra > 0 && extra < usize::MAX {
            let b = base.len();
            edits.extend(ls.iter().rev().map(|&(s, _)| TextEdit::delete(s + b..s + b + extra)));
        }
    }
    let (bb, rest) = (&text[bl.start..span.begin.start], &text[span.begin.end..bl.end]);
    let beg_del = if bb.trim().is_empty() && rest[arguments_len(rest, false)..].trim().is_empty() {
        whole_line(text, bl)
    } else {
        let mut to = span.begin.end + arguments_len(rest, true);
        let after = &text[to..bl.end];
        to += usize::from(bb.trim().is_empty()) * (after.len() - after.trim_start().len());
        let from = if after.trim().is_empty() { bl.start + bb.trim_end().len() } else { span.begin.start };
        from..to
    };
    edits.push(TextEdit::delete(beg_del));
    edits.sort_by_key(|e| std::cmp::Reverse(e.range.start));
    let mut out: Vec<TextEdit> = Vec::new();
    for e in edits {
        if let Some(l) = out.last_mut() && e.range.end > l.range.start {
            l.range = l.range.start.min(e.range.start)..l.range.end.max(e.range.end);
        } else { out.push(e); }
    }
    out
}

#[rustfmt::skip]
pub fn wrap_edits(text: &str, start: usize, end: usize, name: &str) -> (Vec<TextEdit>, usize) {
    let first = line_bounds(text, start);
    let crlf = text[..first.end].ends_with('\r');
    let eol = if crlf { "\r\n" } else { "\n" };
    let step = |b: &str| if b.starts_with('\t') { "\t" } else { "  " };
    if start == end {
        let ce = first.end - usize::from(crlf);
        let line = &text[first.start..ce];
        let (base, empty) = (indent_of(line), line.trim().is_empty());
        let pre = format!("{base}\\begin{{{name}}}{eol}{}{}", if empty { base } else { "" }, step(base));
        let body = if empty { "" } else { line };
        let cur = first.start + pre.len() + body.len();
        return (vec![rep(first.start..ce, format!("{pre}{body}{eol}{base}\\end{{{name}}}"))], cur);
    }
    let mut adj = end - usize::from(end > start && text.as_bytes()[end - 1] == b'\n');
    adj -= usize::from(adj < end && adj > start && text.as_bytes()[adj - 1] == b'\r');
    let last = line_bounds(text, adj);
    let lce = last.end - usize::from(text[..last.end].ends_with('\r'));
    if !text[first.start..start].trim().is_empty() || !text[adj..lce].trim().is_empty() {
        let base = indent_of(&text[first]);
        let pre = format!("\\begin{{{name}}}{eol}{base}{}", step(base));
        let cur = start + pre.len() + (end - start);
        return (vec![rep(start..end, format!("{pre}{}{eol}{base}\\end{{{name}}}", &text[start..end]))], cur);
    }
    let block = &text[first.start..lce];
    let base = block.lines().filter(|l| !l.trim().is_empty())
        .map(|l| indent_of(l.trim_end_matches('\r'))).min_by_key(|i| i.len()).unwrap_or("");
    let (st, mut out) = (step(base), format!("{base}\\begin{{{name}}}{eol}"));
    let body_start = first.start + out.len();
    for (i, raw) in block.split('\n').enumerate() {
        if i > 0 { out.push_str(eol); }
        let l = raw.trim_end_matches('\r');
        if !l.trim().is_empty() { out.push_str(st); }
        out.push_str(l);
    }
    out.push_str(&format!("{eol}{base}\\end{{{name}}}"));
    (vec![rep(first.start..lce, out)], body_start)
}

type Cmd = (
    &'static str,
    &'static str,
    &'static [&'static str],
    fn(&Rc<WindowState>, &Rc<Editor>) -> Result<(), String>,
);
#[rustfmt::skip]
const ACTIONS: &[Cmd] = &[
    ("change-environment", "Change Environment…", &["<Control><Shift>e"], |s, e| { open_prompt(s, e, false); Ok(()) }),
    ("wrap-environment", "Wrap in Environment…", &["<Control><Alt>e"], |s, e| { open_prompt(s, e, true); Ok(()) }),
    ("toggle-environment-star", "Toggle Environment Star", &["<Control>asterisk"], |_, e| toggle_star_in(e)),
    ("delete-environment", "Delete Environment", &[], |_, e| delete_environment_in(e)),
];

#[rustfmt::skip]
pub fn install(state: &Rc<WindowState>) {
    let mut acc = Vec::new();
    for &(name, label, keys, f) in ACTIONS {
        add_action(&state.window, name, weak_cb!(state, |st| {
            if let Some(ed) = st.active_editor() && let Err(m) = f(&st, &ed) { st.toast(&m); }
        }));
        let full = format!("win.{name}");
        app::describe_action(&full, label, ShortcutGroup::Editing, None);
        if !keys.is_empty() { acc.push((full, keys)); }
    }
    let refs: Vec<_> = acc.iter().map(|(n, k)| (n.as_str(), *k)).collect();
    app::set_default_accels(state, &refs);
}

enum Target {
    Env(EnvSpan),
    MathBracket(Range<usize>, Range<usize>),
}

#[rustfmt::skip]
fn current_target(ed: &Editor) -> Result<Target, String> {
    let off = ed.cursor_offset();
    let brk = pairs::enclosing_math(ed, off).filter(|m| m.kind == MathKind::Bracket);
    match (pairs::enclosing_env(ed, off), brk) {
        (Some(e), Some(m)) if m.open.start <= e.begin.start => Ok(Target::Env(e)),
        (_, Some(m)) => Ok(Target::MathBracket(m.open, m.close)),
        (Some(e), None) => Ok(Target::Env(e)),
        (None, None) => Err(NO_ENV.into()),
    }
}
#[rustfmt::skip]
fn apply(ed: &Editor, edits: &[TextEdit]) -> Result<(), String> {
    without_live_rename(|| ed.document().apply_edits(edits, Origin::User))
        .map_err(|e| format!("Could not change the text: {e}"))
}
#[rustfmt::skip]
pub fn change_environment_in(ed: &Editor, new: &str) -> Result<(), String> {
    if let Some(p) = change_name_problem(new) { return Err(p.into()); }
    let brk = is_bracket_target(new);
    match current_target(ed)? {
        Target::Env(sp) if brk => apply(ed, &env_to_bracket_edits(&sp)),
        Target::Env(sp) if sp.name == new => Ok(()),
        Target::Env(sp) => apply(ed, &ed.document().with_text(|t| rename_edits(t, &sp, new)).ok_or(NO_ENV)?),
        Target::MathBracket(_, _) if brk => Ok(()),
        Target::MathBracket(b, e) => apply(ed, &bracket_to_env_edits(&b, &e, new)),
    }
}
#[rustfmt::skip]
pub fn toggle_star_in(ed: &Editor) -> Result<(), String> {
    let new = match current_target(ed)? { Target::Env(sp) => toggle_star(&sp.name), Target::MathBracket(_, _) => "equation".into() };
    change_environment_in(ed, &new)
}
#[rustfmt::skip]
pub fn delete_environment_in(ed: &Editor) -> Result<(), String> {
    let sp = pairs::enclosing_env(ed, ed.cursor_offset()).ok_or(NO_ENV)?;
    apply(ed, &ed.document().with_text(|t| delete_edits(t, &sp)))
}
#[rustfmt::skip]
pub fn wrap_environment_in(ed: &Editor, name: &str) -> Result<(), String> {
    if !completion::is_latex(ed.document().path()) { return Err("Wrap in Environment works in LaTeX documents".into()); }
    if let Some(p) = name_problem(name) { return Err(p.into()); }
    let doc = ed.document();
    let (s, e) = ed.buffer().selection_bounds()
        .map_or_else(|| (ed.cursor_offset(), ed.cursor_offset()), |(a, b)| (doc.byte_offset(&a), doc.byte_offset(&b)));
    let (edits, cur) = doc.with_text(|t| wrap_edits(t, s, e, name));
    apply(ed, &edits)?;
    ed.place_cursor_at(cur);
    LAST_WRAP_ENV.with_borrow_mut(|l| *l = name.into());
    Ok(())
}

#[rustfmt::skip]
struct Prompt {
    state: Weak<WindowState>, editor: Weak<Editor>, popover: gtk::Popover, entry: gtk::Entry,
    list: gtk::ListBox, hint: gtk::Label, scroller: gtk::ScrolledWindow,
    rows: Vec<(String, gtk::ListBoxRow)>, nav: Cell<bool>, default_hint: &'static str, wrap: bool,
}

thread_local! {
    static PROMPT: RefCell<Option<Rc<Prompt>>> = const { RefCell::new(None) };
    static SUSPENDED: Cell<u32> = const { Cell::new(0) };
    static LAST_WRAP_ENV: RefCell<String> = const { RefCell::new(String::new()) };
}

#[rustfmt::skip]
pub fn without_live_rename<R>(f: impl FnOnce() -> R) -> R {
    SUSPENDED.with(|s| s.set(s.get() + 1));
    let r = f();
    SUSPENDED.with(|s| s.set(s.get() - 1));
    r
}
#[rustfmt::skip]
pub fn prompt_entry() -> Option<gtk::Entry> { PROMPT.with_borrow(|p| p.as_ref().map(|p| p.entry.clone())) }
#[rustfmt::skip]
fn close_prompt() { if let Some(p) = PROMPT.take() { p.popover.popdown(); p.popover.unparent(); } }

#[rustfmt::skip]
fn order_suggestions(cur: Option<&str>, allow_brk: bool, thms: &[String], extras: &[String]) -> Vec<String> {
    let has = |l: &str, b: &str| l.split_whitespace().any(|s| s.trim_end_matches('*') == b);
    let (fam, kind) = match cur {
        Some(c) if is_bracket_target(c) => (FAMILIES[1].0, 2),
        Some(c) => {
            let b = c.trim_end_matches('*');
            FAMILIES.iter().find(|&&(f, ex, k)| has(f, b) || has(ex, b) || (k == 1 && thms.iter().any(|t| t.trim_end_matches('*') == b)))
                .map_or(("", 0), |&(f, _, k)| (f, k))
        }
        None => ("", 0),
    };
    let mut out = Vec::new();
    let mut add = |n: &str| if !out.iter().any(|x: &String| x == n) { out.push(n.to_owned()); };
    fam.split_whitespace().filter(|&n| cur != Some(n)).for_each(&mut add);
    if kind == 1 { thms.iter().filter(|n| cur != Some(n.as_str()) && name_problem(n).is_none()).for_each(|n| add(n)); }
    if kind == 2 && allow_brk && cur != Some(DISPLAY_BRACKETS) { add(DISPLAY_BRACKETS); }
    if !fam.is_empty() && let Some(c) = cur { add(c); }
    COMMON_ENVS.split_whitespace().filter(|&n| !(fam.is_empty() && cur == Some(n))).for_each(&mut add);
    if allow_brk && cur != Some(DISPLAY_BRACKETS) { add(DISPLAY_BRACKETS); }
    if fam.is_empty() && let Some(c) = cur { add(c); }
    let mut added = 0;
    for n in thms.iter().chain(extras) {
        if added >= 64 { break; }
        if n != "document" && name_problem(n).is_none() && !out.iter().any(|x| x == n) {
            out.push(n.clone());
            added += 1;
        }
    }
    out
}

#[rustfmt::skip]
fn env_suggestions(st: &WindowState, cur: Option<&str>, allow_brk: bool) -> Vec<String> {
    let idx = st.workspace.index.borrow();
    let mut ex = BTreeSet::new();
    let mut put = |n: &str| { if n != "document" && name_problem(n).is_none() { ex.insert(n.to_owned()); } };
    for f in idx.files.values() {
        f.macros.iter().filter(|m| m.is_env || m.is_theorem).for_each(|m| put(&m.name));
        f.envs.iter().for_each(|e| put(&e.name));
    }
    order_suggestions(cur, allow_brk, &idx.theorem_names(), &ex.into_iter().collect::<Vec<_>>())
}

#[rustfmt::skip]
impl Prompt {
    fn check(&self, s: &str) -> Option<&'static str> { if self.wrap { name_problem(s) } else { change_name_problem(s) } }
    fn set_err(&self, prob: Option<&str>) {
        let bad = prob.is_some();
        for (w, c, on) in [(self.entry.upcast_ref::<gtk::Widget>(), "error", bad), (self.hint.upcast_ref(), "error", bad), (self.hint.upcast_ref(), "dim-label", !bad)] {
            if on { w.add_css_class(c); } else { w.remove_css_class(c); }
        }
        self.hint.set_label(prob.unwrap_or(self.default_hint));
    }
    fn on_changed(&self) {
        let t = self.entry.text();
        let tr = t.trim();
        self.set_err(self.check(tr));
        if self.nav.get() { return; }
        let (q, mut any) = (tr.to_ascii_lowercase(), false);
        for (n, r) in &self.rows {
            let v = q.is_empty() || n.to_ascii_lowercase().contains(&q) || (n == DISPLAY_BRACKETS && q.starts_with("\\["));
            r.set_visible(v);
            any |= v;
        }
        self.scroller.set_visible(any);
        self.list.unselect_all();
    }
    fn on_key(&self, kv: gdk::Key) -> glib::Propagation {
        let d = match kv {
            gdk::Key::Down => 1isize,
            gdk::Key::Up => -1,
            gdk::Key::Escape => { close_prompt(); return glib::Propagation::Stop; }
            _ => return glib::Propagation::Proceed,
        };
        let vis: Vec<_> = (0..self.rows.len()).filter(|&i| self.rows[i].1.is_visible()).collect();
        if vis.is_empty() { return glib::Propagation::Stop; }
        let cur = self.list.selected_row().and_then(|s| vis.iter().position(|&i| self.rows[i].1 == s));
        let nxt = cur.map_or(if d > 0 { 0 } else { vis.len() - 1 }, |p| (p as isize + d).rem_euclid(vis.len() as isize) as usize);
        let (name, row) = &self.rows[vis[nxt]];
        self.list.select_row(Some(row));
        self.nav.set(true); self.entry.set_text(name); self.entry.set_position(-1); self.nav.set(false);
        glib::Propagation::Stop
    }
    fn submit(&self) {
        let (Some(st), Some(ed)) = (self.state.upgrade(), self.editor.upgrade()) else { return };
        let t = self.entry.text();
        let tr = t.trim();
        if let Some(p) = self.check(tr) { self.set_err(Some(p)); return self.entry.error_bell(); }
        let res = if self.wrap { wrap_environment_in(&ed, tr) } else { change_environment_in(&ed, tr) };
        match res {
            Ok(()) => { close_prompt(); ed.view().grab_focus(); }
            Err(m) => { self.set_err(Some(&m)); self.entry.error_bell(); st.toast(&m); }
        }
    }
    fn on_row(&self, act: &gtk::ListBoxRow) {
        let Some((n, _)) = self.rows.iter().find(|(_, r)| r == act) else { return };
        self.nav.set(true); self.entry.set_text(n); self.nav.set(false); self.submit();
    }
}

#[rustfmt::skip]
fn mk_label(text: &str, cls: &[&str]) -> gtk::Label {
    let l = set!(gtk::Label::new(Some(text)); set_xalign(0.0));
    cls.iter().for_each(|c| l.add_css_class(c));
    l
}

#[rustfmt::skip]
fn open_prompt(state: &Rc<WindowState>, editor: &Rc<Editor>, wrap: bool) {
    close_prompt();
    let (init, cur, hint_txt, anc) = if wrap {
        if !completion::is_latex(editor.document().path()) { return state.toast("Wrap in Environment works in LaTeX documents"); }
        let (at, doc) = (editor.cursor_offset(), editor.document());
        let init = LAST_WRAP_ENV.with_borrow(|l| if l.is_empty() { "equation".into() } else { l.clone() });
        let h = if editor.buffer().selection_bounds().is_some_and(|(a, b)| a != b) {
            "Enter wraps selection in \\begin and \\end · Esc cancels"
        } else if doc.line_text(doc.line_index().line_of(at)).is_some_and(|l| l.trim().is_empty()) {
            "Enter inserts empty environment · Esc cancels"
        } else {
            "Enter wraps current line in \\begin and \\end · Esc cancels"
        };
        (init, None, h, at..at)
    } else {
        let t = match current_target(editor) { Ok(t) => t, Err(m) => return state.toast(&m) };
        let (i, a) = match t { Target::Env(s) => (s.name, s.begin), Target::MathBracket(b, _) => (DISPLAY_BRACKETS.into(), b) };
        (i.clone(), Some(i), "Enter renames \\begin and \\end · Esc cancels", a)
    };
    let entry = set!(gtk::Entry::new(); set_text(&init), set_width_chars(24));
    if wrap { entry.set_placeholder_text(Some("equation, align, itemize…")); }
    entry.update_property(&[gtk::accessible::Property::Label(if wrap { "Environment name" } else { "New environment name" })]);
    let hint = set!(mk_label(hint_txt, &["caption", "dim-label"]); set_wrap(true), set_max_width_chars(32));
    let list = set!(gtk::ListBox::new(); set_selection_mode(gtk::SelectionMode::Single), set_activate_on_single_click(true), add_css_class("navigation-sidebar"));
    let rows: Vec<_> = env_suggestions(state, cur.as_deref(), !wrap).into_iter().map(|n| {
        let row = set!(gtk::ListBoxRow::new(); set_child(Some(&mk_label(&n, &["monospace"]))));
        list.append(&row);
        (n, row)
    }).collect();
    let scroller = set!(gtk::ScrolledWindow::new(); set_child(Some(&list)),
        set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic), set_propagate_natural_height(true), set_max_content_height(140));
    list.set_adjustment(Some(&scroller.vadjustment()));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.append(&mk_label(if wrap { "Wrap in Environment" } else { "Change Environment" }, &["heading"]));
    content.append(&entry); content.append(&scroller); content.append(&hint);
    let popover = set!(gtk::Popover::new(); set_child(Some(&content)), set_position(gtk::PositionType::Bottom),
        set_autohide(true), add_css_class("lemma-change-env"));
    let view = editor.view();
    view.adopt_popover(&popover);
    if let Some(r) = editor.range_rect(anc.clone(), anc.start) {
        popover.set_pointing_to(Some(&clamp_rect_to_view(r, view.width(), view.height())));
    }
    let prompt = Rc::new(Prompt {
        state: Rc::downgrade(state), editor: Rc::downgrade(editor), popover: popover.clone(), entry: entry.clone(),
        list: list.clone(), hint, scroller, rows, nav: Cell::new(false), default_hint: hint_txt, wrap,
    });
    entry.connect_changed(weak_cb!(&prompt, |p, _| p.on_changed()));
    entry.connect_activate(weak_cb!(&prompt, |p, _| p.submit()));
    list.connect_row_activated(weak_cb!(&prompt, |p, _, r| p.on_row(r)));
    let (key, wp) = (gtk::EventControllerKey::new(), Rc::downgrade(&prompt));
    key.connect_key_pressed(move |_, kv, _, _| wp.upgrade().map_or(glib::Propagation::Proceed, |p| p.on_key(kv)));
    entry.add_controller(key);
    let wv = view.downgrade();
    popover.connect_closed(move |pop| {
        let (pop, wv) = (pop.clone(), wv.clone());
        glib::idle_add_local_once(move || {
            PROMPT.with_borrow_mut(|p| if p.as_ref().is_some_and(|p| p.popover == pop) { *p = None; });
            if pop.parent().is_some() { pop.unparent(); }
            if let Some(v) = wv.upgrade() { v.grab_focus(); }
        });
    });
    PROMPT.set(Some(prompt));
    popover.popup(); entry.grab_focus(); entry.select_region(0, -1);
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub struct Link { pub name: Range<usize>, pub partner: Range<usize>, pub dirty: bool }

#[derive(Default)]
#[rustfmt::skip]
struct Live {
    editor: Weak<Editor>, link: RefCell<Option<Link>>, flags: Cell<u8>,
    sync_idle: IdleCoalescer, hl_idle: IdleCoalescer,
    hl_marks: RefCell<Vec<(gtk::TextMark, gtk::TextMark)>>, observers: RefCell<Vec<ObserverId>>, signals: RefCell<SignalGroup>,
}
const F_SYNC: u8 = 1;
const F_ACT: u8 = 2;
const F_APP: u8 = 4;
const F_HL: u8 = 8;
#[rustfmt::skip]
impl Live {
    fn has(&self, f: u8) -> bool { self.flags.get() & f != 0 }
    fn set(&self, f: u8, on: bool) { self.flags.set(if on { self.flags.get() | f } else { self.flags.get() & !f }); }
}

thread_local! { static LIVE: RefCell<Vec<Rc<Live>>> = const { RefCell::new(Vec::new()) }; }

#[rustfmt::skip]
fn live_of(ed: &Editor) -> Option<Rc<Live>> {
    LIVE.with_borrow(|a| a.iter().find(|l| l.editor.upgrade().is_some_and(|e| std::ptr::eq(&*e, ed))).cloned())
}
#[rustfmt::skip]
pub fn linked(editor: &Editor) -> Option<Link> { live_of(editor).and_then(|l| l.link.borrow().clone()) }

#[rustfmt::skip]
fn style_link_tag(buf: &sourceview5::Buffer, tag: &gtk::TextTag) {
    let a = adw::StyleManager::default().accent_color_rgba();
    let alpha = if buffer_is_dark(buf) { 0.18 } else { 0.14 };
    tag.set_background_rgba(Some(&gdk::RGBA::new(a.red(), a.green(), a.blue(), alpha)));
    tag.set_underline(pango::Underline::Single);
    tag.set_underline_rgba(Some(&gdk::RGBA::new(a.red(), a.green(), a.blue(), 0.75)));
}

#[rustfmt::skip]
fn update_link_highlight(live: &Live) {
    live.hl_idle.cancel(); live.set(F_HL, false);
    let marks = live.hl_marks.take();
    let Some(ed) = live.editor.upgrade() else { return };
    let (buf, doc) = (ed.buffer(), ed.document());
    let tag = buf.tag_table().lookup(LINK_TAG);
    for (s, e) in marks {
        if !s.is_deleted() && !e.is_deleted() && let Some(t) = &tag {
            buf.remove_tag(t, &buf.iter_at_mark(&s), &buf.iter_at_mark(&e));
        }
        for m in [s, e] { if !m.is_deleted() { buf.delete_mark(&m); } }
    }
    let Some(link) = live.link.borrow().clone() else { return };
    let tag = tag.unwrap_or_else(|| {
        let t = gtk::TextTag::new(Some(LINK_TAG)); buf.tag_table().add(&t); style_link_tag(buf, &t); t
    });
    let mut next = Vec::with_capacity(2);
    for r in [link.name, link.partner] {
        if !r.is_empty() && let (Some(a), Some(b)) = (doc.iter_at_byte(r.start), doc.iter_at_byte(r.end)) {
            buf.apply_tag(&tag, &a, &b);
            next.push((buf.create_mark(None, &a, true), buf.create_mark(None, &b, false)));
        }
    }
    live.hl_marks.replace(next);
}

#[rustfmt::skip]
fn queue_highlight(live: &Rc<Live>) {
    live.set(F_HL, true);
    live.hl_idle.schedule(glib::Priority::HIGH_IDLE, weak_cb!(live, |l| update_link_highlight(&l)));
}

#[rustfmt::skip]
pub fn attach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let doc = editor.document();
    if !completion::is_latex(doc.path()) { return; }
    let live = Rc::new(Live { editor: Rc::downgrade(editor), ..Default::default() });
    live.observers.replace(vec![
        doc.connect_edit(weak_cb!(&live, |l, d, e, o| before_edit(&l, d, e, o))),
        doc.connect_changed(weak_cb!(&live, |l, _, _, _| {
            if l.link.borrow().as_ref().is_some_and(|k| k.dirty) && !l.has(F_SYNC) {
                l.sync_idle.schedule(glib::Priority::HIGH_IDLE, weak_cb!(&l, |l| sync(&l)));
            }
        })),
        doc.connect_before_apply(weak_cb!(&live, |l, _, _, _| {
            l.set(F_APP, true);
            let w = Rc::downgrade(&l);
            glib::idle_add_local_full(glib::Priority::HIGH, move || {
                if let Some(l) = w.upgrade() { l.set(F_APP, false); }
                glib::ControlFlow::Break
            });
        })),
    ]);
    let (buf, mut sg) = (editor.buffer(), SignalGroup::new());
    for id in [
        buf.connect_begin_user_action(weak_cb!(&live, |l, _| l.set(F_ACT, true))),
        buf.connect_end_user_action(weak_cb!(&live, |l, _| {
            l.set(F_ACT, false); sync(&l);
            if l.has(F_HL) { update_link_highlight(&l); }
        })),
        buf.connect_style_scheme_notify(|b| if let Some(t) = b.tag_table().lookup(LINK_TAG) { style_link_tag(b, &t); }),
    ] { sg.push(buf, id); }
    live.signals.replace(sg);
    LIVE.with_borrow_mut(|a| a.push(live));
}

#[rustfmt::skip]
pub fn detach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let close = PROMPT.with_borrow(|p| p.as_ref().is_some_and(|p| p.editor.upgrade().is_none_or(|e| Rc::ptr_eq(&e, editor))));
    if close { close_prompt(); }
    let Some(live) = live_of(editor) else { return };
    LIVE.with_borrow_mut(|a| a.retain(|l| !Rc::ptr_eq(l, &live)));
    live.observers.take().into_iter().for_each(|id| editor.document().disconnect(id));
    live.signals.borrow_mut().clear(); live.sync_idle.cancel(); live.link.replace(None);
    update_link_highlight(&live);
}

#[rustfmt::skip]
fn within(i: &Range<usize>, o: &Range<usize>) -> bool { o.start <= i.start && i.end <= o.end }
#[rustfmt::skip]
fn shift(r: &Range<usize>, e: &Range<usize>, len: usize) -> Range<usize> {
    if r.start >= e.end { r.start - e.len() + len..r.end - e.len() + len } else { r.clone() }
}
#[rustfmt::skip]
fn line_slice(doc: &Document, r: &Range<usize>) -> Option<String> {
    let (l, s) = { let i = doc.line_index(); let l = i.line_of(r.start); (l, i.line_start(l)) };
    doc.line_text(l)?.get(r.start - s..r.end - s).map(str::to_owned)
}

/// O(1) fast-path: true only if `at` is inside `{...}` immediately after `\begin` or `\end`.
#[rustfmt::skip]
fn in_env_name_fast(doc: &Document, at: usize) -> bool {
    let (l, col) = { let i = doc.line_index(); let l = i.line_of(at); (l, at - i.line_start(l)) };
    let Some(text) = doc.line_text(l) else { return false };
    let (b, c) = (text.as_bytes(), col.min(text.len()));
    let Some(o) = b[..c].iter().rposition(|&x| x == b'{' || x == b'}') else { return false };
    if b[o] != b'{' || !b[c..].contains(&b'}') { return false; }
    let pre = text[..o].trim_end_matches([' ', '\t']);
    pre.ends_with("\\begin") || pre.ends_with("\\end")
}

#[rustfmt::skip]
fn start_link(live: &Rc<Live>, doc: &Document, edit: &TextEdit) -> Option<()> {
    in_env_name_fast(doc, edit.range.start).then_some(())?;
    let ed = live.editor.upgrade()?;
    let Pair { kind: PairKind::Env, token, partner: Partner::Found(partner), .. } =
        pairs::pair_at(&ed, edit.range.start, Side::On)?
    else { return None };
    let (nr, onr) = (name_range(&line_slice(doc, &token)?)?, name_range(&line_slice(doc, &partner)?)?);
    let (name, other) = (token.start + nr.start..token.start + nr.end, partner.start + onr.start..partner.start + onr.end);
    within(&edit.range, &name).then_some(())?;
    let len = edit.text.len();
    live.link.replace(Some(Link { name: name.start..name.end - edit.range.len() + len, partner: shift(&other, &edit.range, len), dirty: true }));
    queue_highlight(live);
    Some(())
}

#[rustfmt::skip]
fn before_edit(live: &Rc<Live>, doc: &Document, edit: &TextEdit, origin: Origin) {
    let len = edit.text.len();
    if live.has(F_SYNC) {
        if let Some(l) = live.link.borrow_mut().as_mut() {
            l.name = shift(&l.name, &edit.range, len);
            l.partner = edit.range.start..edit.range.start + len;
        }
        return;
    }
    let user = origin == Origin::User && SUSPENDED.with(Cell::get) == 0 && live.has(F_ACT) && !live.has(F_APP);
    let safe = !bad_char(&edit.text);
    let (mut kept, mut cleared) = (false, false);
    if let Some(l) = live.link.borrow_mut().as_mut() {
        if user && safe && within(&edit.range, &l.name) {
            l.name.end = l.name.end - edit.range.len() + len;
            l.partner = shift(&l.partner, &edit.range, len);
            l.dirty = true;
            kept = true;
        } else { cleared = true; }
    }
    if kept { return queue_highlight(live); }
    if cleared { live.link.replace(None); queue_highlight(live); }
    if user && safe { let _ = start_link(live, doc, edit); }
}

#[rustfmt::skip]
fn sync(live: &Rc<Live>) {
    if live.has(F_SYNC) { return; }
    let (Some(link), Some(ed)) = (live.link.borrow().clone().filter(|l| l.dirty), live.editor.upgrade()) else { return };
    let doc = ed.document();
    let (Some(name), Some(partner)) = (line_slice(doc, &link.name), line_slice(doc, &link.partner)) else {
        live.link.replace(None);
        return update_link_highlight(live);
    };
    if let Some(l) = live.link.borrow_mut().as_mut() { l.dirty = false; }
    if name == partner || (!name.is_empty() && name_problem(&name).is_some()) { return update_link_highlight(live); }
    let ok = link.partner.start.checked_sub(1).and_then(|s| line_slice(doc, &(s..link.partner.end + 1)))
        .is_some_and(|s| s.starts_with('{') && s.ends_with('}'));
    if !ok { live.link.replace(None); return update_link_highlight(live); }
    live.set(F_SYNC, true);
    if doc.apply_edits(&[rep(link.partner, name)], Origin::User).is_err() { live.link.replace(None); }
    live.set(F_SYNC, false);
    update_link_highlight(live);
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    fn span(t: &str, name: &str) -> EnvSpan {
        let (bt, et) = (format!("\\begin{{{name}}}"), format!("\\end{{{name}}}"));
        let b = t.find(&bt).unwrap();
        let e = t[b..].find(&et).unwrap() + b;
        EnvSpan { name: name.into(), begin: b..b + bt.len(), end: e..e + et.len() }
    }
    fn apply_all(t: &str, ed: &[TextEdit]) -> String {
        assert!(ed.windows(2).all(|w| w[1].range.end <= w[0].range.start));
        let mut s = t.to_owned(); lemma_core::apply_all(&mut s, ed); s
    }
    #[test]
    fn names_rename_delete_wrap_and_suggestions() {
        assert_eq!((name_range("\\begin{align*}"), name_range("\\end{x}"), name_range("\\begin{}"), name_range("\\begin")), (Some(7..13), Some(5..6), Some(7..7), None));
        assert_eq!((toggle_star("align"), toggle_star("align*")), ("align*".into(), "align".into()));
        for (n, ok) in [("align", true), ("my-env:2*", true), ("", false), ("a b", false), ("a}", false), ("a\\b", false), ("a%", false)] {
            assert_eq!(name_problem(n).is_none(), ok, "{n:?}");
        }
        for (t, n, new, w) in [
            ("\\begin{align}\n  a &= b\n\\end{align}\n", "align", "gather", "\\begin{gather}\n  a &= b\n\\end{gather}\n"),
            ("x \\begin{equation} y \\end{equation} z", "equation", "equation*", "x \\begin{equation*} y \\end{equation*} z"),
            ("\\begin{theorem}[Main]\\label{t}\nText.\n\\end{theorem}", "theorem", "lemma", "\\begin{lemma}[Main]\\label{t}\nText.\n\\end{lemma}"),
            ("\\begin{align*}\nx\n\\end{align*}", "align*", "align", "\\begin{align}\nx\n\\end{align}"),
        ] { assert_eq!(apply_all(t, &rename_edits(t, &span(t, n), new).unwrap()), w); }
        for (t, n, w) in [
            ("a\n\\begin{center}\n  Text\n    more\n\n  end\n\\end{center}\nb\n", "center", "a\nText\n  more\n\nend\nb\n"),
            ("\\begin{document}\n  \\begin{proof}\n    Easy.\n  \\end{proof}\n\\end{document}\n", "proof", "\\begin{document}\n  Easy.\n\\end{document}\n"),
            ("\\begin{minipage}[t]{0.5\\textwidth}\n  Body\n\\end{minipage}\n", "minipage", "Body\n"),
            ("x \\begin{bfseries}[y] bold \\end{bfseries} z", "bfseries", "x  bold  z"),
            ("\\begin{itemize} \\item a\n\\item b\n\\end{itemize}\n", "itemize", "\\item a\n\\item b\n"),
            ("\\begin{equation}\n  x = 1 \\end{equation}\n", "equation", "  x = 1\n"),
            ("\\begin{x}\nA\n\\end{x}", "x", "A"), ("\\begin{x}\n\tA\n\t\tB\n\\end{x}\n", "x", "A\n\tB\n"),
            ("a\r\n\\begin{center}\r\n  Text\r\n\\end{center}\r\nb\r\n", "center", "a\r\nText\r\nb\r\n"),
            ("\\begin{equation}\r\n  x = 1 \\end{equation}\r\nb\r\n", "equation", "  x = 1\r\nb\r\n"),
            ("\\begin{x}\r\nA\r\n\\end{x}", "x", "A"),
        ] { assert_eq!(apply_all(t, &delete_edits(t, &span(t, n))), w, "{t:?}"); }
        for (s, b, n) in [("[t]{0.5\\textwidth} x", false, 18), ("[t]{0.5\\textwidth} x", true, 3), (" {a{b}c}", false, 8), ("{unclosed", false, 0), ("x", false, 0)] {
            assert_eq!(arguments_len(s, b), n);
        }
        let (e, c) = wrap_edits("  \n", 2, 2, "equation");
        let out = apply_all("  \n", &e);
        assert_eq!((out.as_str(), &out[c..c + 1]), ("  \\begin{equation}\n    \n  \\end{equation}\n", "\n"));
        assert_eq!(apply_all("  a = 1\n  b = 2\n", &wrap_edits("  a = 1\n  b = 2\n", 0, 16, "align").0), "  \\begin{align}\n    a = 1\n    b = 2\n  \\end{align}\n");
        assert_eq!(apply_all("x + y\n", &wrap_edits("x + y\n", 2, 2, "equation*").0), "\\begin{equation*}\n  x + y\n\\end{equation*}\n");
        let brk = "\\[\n  a^2 + b^2 = c^2\n\\]\n";
        let cl = brk.find("\\]").unwrap();
        let pro = apply_all(brk, &bracket_to_env_edits(&(0..2), &(cl..cl + 2), "equation"));
        assert_eq!(pro, "\\begin{equation}\n  a^2 + b^2 = c^2\n\\end{equation}\n");
        assert_eq!(apply_all(&pro, &env_to_bracket_edits(&span(&pro, "equation"))), brk);
        assert!(change_name_problem("\\[").is_none() && change_name_problem(DISPLAY_BRACKETS).is_none() && change_name_problem("bad name").is_some());
        let pt = vec!["mythm".into(), "fact".into()];
        let pos = |v: &[String], x: &str| v.iter().position(|s| s == x).unwrap();
        let thm = order_suggestions(Some("theorem"), true, &pt, &[]);
        assert!(thm[0] == "lemma" && pos(&thm, "mythm") < pos(&thm, "theorem") && pos(&thm, "theorem") < pos(&thm, "equation"));
        let math = order_suggestions(Some("equation"), true, &pt, &[]);
        assert!(math[0] == "equation*" && pos(&math, DISPLAY_BRACKETS) < pos(&math, "equation") && pos(&math, "equation") < pos(&math, "itemize"));
        let fb = order_suggestions(Some(DISPLAY_BRACKETS), true, &pt, &[]);
        assert!(fb[0] == "equation" && pos(&fb, DISPLAY_BRACKETS) > 0);
        let mat = order_suggestions(Some("pmatrix"), true, &pt, &[]);
        assert!(mat[0] == "bmatrix" && pos(&mat, "tikzcd") < pos(&mat, "pmatrix"));
        assert_eq!(&order_suggestions(Some("itemize"), true, &pt, &[])[..3], ["enumerate", "description", "itemize"]);
    }
}
