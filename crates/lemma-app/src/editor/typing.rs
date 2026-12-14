//! Typing helpers: autopair, smart dollar, auto `\end`, list `\item`, `...` -> `\dots`.

use super::{
    Editor, VimMode, completion, ends_with_unescaped_backslash as esc_bs, indent_of, keys, snippets,
};
use crate::{
    document::{Document, ObserverId},
    paste::strip_comment,
    ui::SignalGroup,
    weak_cb,
    window::WindowState,
};
use gtk::{gdk, prelude::*};
use lemma_config::TypingCfg;
use lemma_core::LineIndex;
use lemma_syntax::Context;
use sourceview5::prelude::*;
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::ops::{ControlFlow, Range};
use std::rc::{Rc, Weak};

const MAX_SCAN_BACK_LINES: usize = 3000;
pub const MAX_PARAGRAPH_LINES: u32 = 100;
const MAX_TRACKED_CLOSERS: usize = 16;
const DOTS: &str = "\\dots";
const DOTS_CHARS: i32 = 5;
const DOTS_BRACED: &str = "\\dots{}";
const ENV_FILL_AT: usize = 256;
#[rustfmt::skip]
const CMD_MODS: gdk::ModifierType = gdk::ModifierType::CONTROL_MASK
    .union(gdk::ModifierType::ALT_MASK).union(gdk::ModifierType::SUPER_MASK)
    .union(gdk::ModifierType::HYPER_MASK).union(gdk::ModifierType::META_MASK);

// ───────────── Pure rules ─────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Text,
    Math,
    Arg,
    Off,
}

#[rustfmt::skip]
impl Mode {
    pub fn of(ctx: &Context, at_command: impl Fn(u32) -> Context) -> Self {
        let (mut ctx, mut last) = (ctx.clone(), u32::MAX);
        while let Context::CommandName { start } = ctx {
            if start >= last { break; }
            last = start;
            ctx = at_command(start);
        }
        match ctx {
            Context::Text | Context::TextInMath | Context::CommandName { .. } => Self::Text,
            Context::Math { .. } => Self::Math,
            Context::Arg { .. } => Self::Arg,
            Context::Comment | Context::Verbatim => Self::Off,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[rustfmt::skip]
pub struct Plan { pub edits: Vec<(Range<usize>, String)>, pub cursor: usize, pub closer: bool }

#[rustfmt::skip]
impl Plan {
    fn ins(at: usize, text: impl Into<String>, cursor: usize) -> Self { Self::rep(at..at, text, cursor) }
    fn moved(cursor: usize) -> Self { Self { cursor, ..Self::default() } }
    fn rep(range: Range<usize>, text: impl Into<String>, cursor: usize) -> Self {
        Self { edits: vec![(range, text.into())], cursor, closer: false }
    }
    pub fn apply_to(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for (r, with) in self.edits.iter().rev() { out.replace_range(r.clone(), with); }
        out
    }
}

#[derive(Clone, Copy, Debug)]
#[rustfmt::skip]
pub struct Typed<'a> {
    pub before: &'a str, pub after: &'a str, pub mode: Mode,
    pub next_auto: bool, pub paragraph: &'a Paragraph<'a>,
}

pub struct Paragraph<'a> {
    read: Box<dyn Fn() -> String + 'a>,
    lines: OnceCell<String>,
}

#[rustfmt::skip]
impl<'a> Paragraph<'a> {
    pub fn new(read: impl Fn() -> String + 'a) -> Self { Self { read: Box::new(read), lines: OnceCell::new() } }
    pub fn none() -> Self { Self::new(String::new) }
    pub fn around(lines: &'a dyn TextLines, line: u32) -> Self { Self::new(move || lines.paragraph_around(line)) }
    fn count(&self, at: &Typed<'_>, f: impl Fn(&str) -> i32) -> i32 {
        let cur = if !at.before.contains('%') && !esc_bs(at.before) { f(at.before) + f(at.after) }
            else { f(&format!("{}{}", at.before, at.after)) };
        cur + self.lines.get_or_init(|| (self.read)()).split('\n').map(f).sum::<i32>()
    }
}
#[rustfmt::skip]
impl std::fmt::Debug for Paragraph<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Paragraph").field("lines", &self.lines.get()).finish_non_exhaustive()
    }
}

#[rustfmt::skip]
fn paragraph_lines<T: TextLines + ?Sized>(lines: &T, line: u32) -> String {
    let (mut out, count) = (String::new(), lines.line_count());
    for fwd in [false, true] {
        let mut l = line;
        for _ in 0..MAX_PARAGRAPH_LINES {
            let next = if fwd { (l + 1 < count).then_some(l + 1) } else { l.checked_sub(1) };
            let Some(nl) = next else { break };
            l = nl;
            match lines.line(l) {
                Some(t) if !t.trim().is_empty() => { out.push_str(&t); out.push('\n'); }
                _ => break,
            }
        }
    }
    out
}

#[rustfmt::skip]
pub fn on_char(c: char, at: &Typed<'_>, cfg: &TypingCfg, unclosed: &mut dyn FnMut(&str, usize) -> bool, nl: &str) -> Option<Plan> {
    if at.mode == Mode::Off { return None; }
    match c {
        '{' | '[' | '(' | '|' => cfg.autopair.then(|| opener(c, at)).flatten(),
        '}' | ']' | ')' => {
            let typed = cfg.autopair.then(|| closer(c, at)).flatten();
            if c == '}' && cfg.auto_end {
                let cur = at.before.len();
                let base = typed.clone().unwrap_or_else(|| Plan::ins(cur, "}", cur + 1));
                if let Some(p) = auto_end(base, at, unclosed, nl) { return Some(p); }
            }
            typed
        }
        '$' => cfg.smart_dollar.then(|| dollar(at)).flatten(),
        _ => None,
    }
}

#[rustfmt::skip]
pub fn replacement(c: char, at: &Typed<'_>, cfg: &TypingCfg) -> Option<(&'static str, &'static str)> {
    if !cfg.replacements || c != '.' || at.mode != Mode::Text { return None; }
    let head = at.before.strip_suffix("..")?;
    (!head.ends_with('.') && !esc_bs(head)).then_some(("...", DOTS))
}

#[rustfmt::skip]
pub fn dots_need_braces<'a>(after: &str, next: impl FnOnce() -> Option<Cow<'a, str>>) -> bool {
    if !(after.is_empty() || after.starts_with([' ', '\t'])) { return false; }
    let rest = after.trim_start_matches([' ', '\t']);
    (!rest.is_empty() && !rest.starts_with('%')) || next().is_some_and(|l| !l.trim().is_empty())
}

#[rustfmt::skip]
fn matching(o: char) -> char { match o { '{' => '}', '[' => ']', '(' => ')', x => x } }
#[rustfmt::skip]
fn ends_cmd(s: &str, n: &str) -> bool { s.strip_suffix(n).is_some_and(esc_bs) }
#[rustfmt::skip]
fn after_left_bs(s: &str) -> bool { s.strip_suffix('\\').is_some_and(|b| ends_cmd(b, "left")) }
#[rustfmt::skip]
fn after_right(s: &str, c: char) -> bool { s.strip_prefix("\\right").is_some_and(|r| r.starts_with(c)) }

#[rustfmt::skip]
fn opener(c: char, at: &Typed<'_>) -> Option<Plan> {
    let (cur, math, close) = (at.before.len(), at.mode == Mode::Math, matching(c));
    let blocked = at.after.chars().next().is_some_and(|n| n.is_alphanumeric() || n == '\\');
    if math && c != '{' && ends_cmd(at.before, "left") {
        return (!blocked).then(|| Plan::ins(cur, format!("{c}\\right{close}"), cur + 1));
    }
    if c == '|' {
        if math && esc_bs(at.before) {
            if after_left_bs(at.before) { return (!blocked).then(|| Plan::ins(cur, "|\\right\\|", cur + 1)); }
            return at.after.starts_with("\\right\\|").then(|| Plan::rep(cur - 1..cur, "", cur + 7));
        }
        return (math && at.after.starts_with("\\right|")).then(|| Plan::moved(cur + 7));
    }
    if esc_bs(at.before) {
        if c != '{' || !math || blocked { return None; }
        let cl = ["\\}", "\\right\\}"][usize::from(after_left_bs(at.before))];
        return Some(Plan::ins(cur, format!("{{{cl}"), cur + 1));
    }
    if blocked || at.paragraph.count(at, |l| balance(l, c, close)) < 0 { return None; }
    Some(Plan { edits: vec![(cur..cur, format!("{c}{close}"))], cursor: cur + 1, closer: true })
}

#[rustfmt::skip]
fn closer(c: char, at: &Typed<'_>) -> Option<Plan> {
    let (cur, math) = (at.before.len(), at.mode == Mode::Math);
    let open = match c { '}' => '{', ']' => '[', _ => '(' };
    if esc_bs(at.before) {
        let p = (c == '}' && math).then(|| ["\\right\\}", "\\}"].into_iter().find(|p| at.after.starts_with(p))).flatten()?;
        return Some(Plan::rep(cur - 1..cur, "", cur - 1 + p.len()));
    }
    if math && c == '}' && at.after.starts_with("\\right\\}") { return Some(Plan::moved(cur + 8)); }
    if math && c != '}' && after_right(at.after, c) { return Some(Plan::moved(cur + 6 + c.len_utf8())); }
    let next = at.after.chars().next()?;
    if next == c {
        let ok = at.next_auto || at.paragraph.count(at, |l| balance(l, open, c)) <= 0;
        return ok.then(|| Plan::moved(cur + 1));
    }
    let swap = math && at.next_auto && matches!((c, next), (')', ']') | (']', ')'));
    swap.then(|| Plan::rep(cur..cur + 1, c.to_string(), cur + 1))
}

#[rustfmt::skip]
fn dollar(at: &Typed<'_>) -> Option<Plan> {
    if esc_bs(at.before) { return None; }
    let (cur, next) = (at.before.len(), at.after.chars().next());
    match at.mode {
        Mode::Math => (next == Some('$')).then(|| Plan::moved(cur + 1)),
        Mode::Text => {
            let blocked = at.before.ends_with('$') || next.is_some_and(|n| n.is_alphanumeric() || n == '\\' || n == '$');
            (!blocked).then(|| Plan::ins(cur, "$$", cur + 1))
        }
        _ => None,
    }
}

#[rustfmt::skip]
fn auto_end(mut plan: Plan, at: &Typed<'_>, unclosed: &mut dyn FnMut(&str, usize) -> bool, nl: &str) -> Option<Plan> {
    let cur = at.before.len();
    let open = (plan.cursor == cur + 1).then(|| at.before.rfind("\\begin{")).flatten()?;
    let name = &at.before[open + 7..];
    if name.is_empty() || !name.bytes().all(env_name_char) || esc_bs(&at.before[..open])
        || !unclosed(name, cur + usize::from(plan.edits.is_empty()))
    { return None; }
    let end = cur + at.after.len();
    plan.edits.push((end..end, format!("{nl}{}\\end{{{name}}}", indent_of(at.before))));
    Some(plan)
}

#[rustfmt::skip]
pub fn on_backspace(at: &Typed<'_>, cfg: &TypingCfg) -> Option<Plan> {
    if at.mode == Mode::Off { return None; }
    let (before, after, cur) = (at.before, at.after, at.before.len());
    let del = |n: usize| Plan::rep(cur - 1..cur + n, "", cur - 1);
    let paired = |f: fn(&str) -> i32| at.paragraph.count(at, f) <= 0;
    if cfg.autopair {
        let last = before.chars().next_back()?;
        let head = &before[..before.len() - last.len_utf8()];
        let esc = esc_bs(head);
        match last {
            '(' | '[' | '|' if ends_cmd(head, "left") && after_right(after, matching(last)) => {
                return paired(left_right).then(|| del(6 + matching(last).len_utf8()));
            }
            '|' if esc => return (after_left_bs(head) && after.starts_with("\\right\\|") && paired(left_right)).then(|| del(8)),
            '{' if esc => {
                let left = after_left_bs(head);
                let r = ["\\}", "\\right\\}"][usize::from(left)];
                let f: fn(&str) -> i32 = if left { left_right } else { escaped_braces };
                return (after.starts_with(r) && paired(f)).then(|| del(r.len()));
            }
            '{' | '[' | '(' if !esc && after.starts_with(matching(last)) => {
                let f: fn(&str) -> i32 = match last { '{' => |l| balance(l, '{', '}'), '[' => |l| balance(l, '[', ']'), _ => |l| balance(l, '(', ')') };
                return (at.next_auto || paired(f)).then(|| del(1));
            }
            _ => {}
        }
    }
    let ok = cfg.smart_dollar && before.ends_with('$') && after.starts_with('$')
        && !esc_bs(&before[..before.len() - 1]) && at.paragraph.count(at, |l| balance(l, '$', '\0')) % 2 == 0;
    ok.then(|| del(1))
}

// ───────────── TextLines & environment scanning ─────────────

pub type EnvVisitor<'a> = dyn FnMut(u32, &str, &[EnvTok]) -> ControlFlow<()> + 'a;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvKind {
    Begin,
    End,
    Item,
}
#[derive(Clone, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub struct EnvTok { pub at: usize, pub kind: EnvKind, pub name: Rc<str>, pub first: bool }

#[rustfmt::skip]
pub trait TextLines {
    fn line_count(&self) -> u32;
    fn line_start(&self, i: u32) -> usize;
    fn line(&self, i: u32) -> Option<Cow<'_, str>>;
    fn paragraph_around(&self, line: u32) -> String { paragraph_lines(self, line) }
    fn for_env_lines(&self, mut lines: Range<u32>, rev: bool, f: &mut EnvVisitor<'_>) {
        let mut visit = |i: u32| {
            let Some(t) = self.line(i).filter(|t| has_env_word(t)) else { return ControlFlow::Continue(()) };
            let toks = env_toks(&t, &mut rc_str);
            if toks.is_empty() { ControlFlow::Continue(()) } else { f(i, indent_of(&t), &toks) }
        };
        let _ = if rev { lines.rev().try_for_each(&mut visit) } else { lines.try_for_each(&mut visit) };
    }
}

pub struct StrText<'a> {
    text: &'a str,
    index: LineIndex,
}
#[rustfmt::skip]
impl<'a> StrText<'a> {
    pub fn new(text: &'a str) -> Self { Self { text, index: LineIndex::new(text) } }
    pub fn position(&self, off: usize) -> (u32, usize) { let (l, c) = self.index.position(off.min(self.text.len())); (l, c as usize) }
}
#[rustfmt::skip]
impl TextLines for StrText<'_> {
    fn line_count(&self) -> u32 { self.index.line_count() }
    fn line_start(&self, i: u32) -> usize { if i < self.index.line_count() { self.index.line_start(i) } else { self.text.len() } }
    fn line(&self, i: u32) -> Option<Cow<'_, str>> { (i < self.index.line_count()).then(|| Cow::Borrowed(&self.text[self.index.line_range(i)])) }
}

#[rustfmt::skip]
fn has_env_word(mut s: &str) -> bool {
    while let Some(off) = s.find('\\') {
        s = &s[off + 1..];
        if s.starts_with("begin") || s.starts_with("end") || s.starts_with("item") { return true; }
    }
    false
}
#[rustfmt::skip]
fn env_name_char(b: u8) -> bool { b.is_ascii_alphanumeric() || matches!(b, b'*' | b'@' | b':' | b'.' | b'_' | b'-') }
fn rc_str(s: &str) -> Rc<str> {
    Rc::from(s)
}

#[rustfmt::skip]
fn env_toks(line: &str, intern: &mut dyn FnMut(&str) -> Rc<str>) -> Vec<EnvTok> {
    let (s, mut out, mut i) = (strip_comment(line), Vec::new(), 0);
    while let Some(off) = s[i..].find('\\') {
        let at = i + off;
        i = at + 1;
        if esc_bs(&s[..at]) { continue; }
        let rest = &s[i..];
        let w = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        let (word, first) = (&rest[..w], s[..at].trim().is_empty());
        if matches!(word, "begin" | "end")
            && let Some(arg) = rest[w..].trim_start_matches([' ', '\t']).strip_prefix('{')
            && let Some(cl) = arg.find('}') && !arg[..cl].is_empty() && arg[..cl].bytes().all(env_name_char)
        {
            out.push(EnvTok { at, kind: [EnvKind::End, EnvKind::Begin][usize::from(word == "begin")], name: intern(&arg[..cl]), first });
        } else if word == "item" {
            out.push(EnvTok { at, kind: EnvKind::Item, name: intern(""), first });
        }
        i = at + 1 + w;
    }
    out
}

#[rustfmt::skip]
pub fn is_list(env: &str) -> bool { matches!(env.trim_end_matches('*'), "itemize" | "enumerate" | "description") }
#[rustfmt::skip]
fn list_item(n: &str) -> (&'static str, usize) { if n.trim_end_matches('*') == "description" { ("\\item[] ", 2) } else { ("\\item ", 0) } }

#[rustfmt::skip]
pub fn on_enter(text: &str, cursor: usize, mode_at: &dyn Fn(usize) -> Mode, cfg: &TypingCfg, unit: &str) -> Option<Plan> {
    if !text.is_char_boundary(cursor) { return None; }
    let lines = StrText::new(text);
    let (l, c) = lines.position(cursor);
    on_enter_lines(&lines, l, c, mode_at, cfg, unit)
}

#[rustfmt::skip]
pub fn on_enter_lines(lines: &dyn TextLines, line: u32, col: usize, mode_at: &dyn Fn(usize) -> Mode, cfg: &TypingCfg, unit: &str) -> Option<Plan> {
    if !(cfg.auto_end || cfg.item_on_enter) { return None; }
    let at = LineAt::new(lines, line, col)?;
    let cursor = at.1 + col;
    if mode_at(cursor) == Mode::Off { return None; }
    let (before, after, nl) = (&at.2[..col], &at.2[col..at.3], at.nl(lines));
    let indent = indent_of(before);
    if cfg.item_on_enter && matches!((before.trim(), after.trim()), ("\\item" | "\\item[]", "") | ("\\item[", "]")) {
        let env = enclosing_env(lines, line, 0).filter(|e| is_list(&e.0))?;
        return Some(leave_list(lines, &at, &env, nl));
    }
    if after.trim().is_empty() && let Some((bs, name)) = begin_with_args(before) && mode_at(at.1 + bs) != Mode::Off {
        let (item, back) = if cfg.item_on_enter && is_list(name) { list_item(name) } else { ("", 0) };
        let add_u = (cfg.auto_end && name != "document") || !item.is_empty();
        let body_ind = if add_u { format!("{indent}{unit}") } else { indent.into() };
        let (body, rep_r) = (format!("{nl}{body_ind}{item}"), cursor..at.1 + at.3);
        if cfg.auto_end && env_unclosed_at(lines, line, col, name, true) {
            return Some(Plan::rep(rep_r, format!("{body}{nl}{indent}\\end{{{name}}}"), cursor + body.len() - back));
        }
        return (!(body_ind == indent && item.is_empty())).then(|| Plan::rep(rep_r, body.clone(), cursor + body.len() - back));
    }
    if cfg.item_on_enter && mode_at(cursor) == Mode::Text && !before.trim().is_empty()
        && !after.trim_start().starts_with("\\item")
        && let Some(env) = enclosing_env(lines, line, col).filter(|e| is_list(&e.0))
    {
        let item_ind = env.2.unwrap_or_else(|| format!("{}{unit}", env.1));
        let trail = before.len() - before.trim_end_matches([' ', '\t']).len();
        let lead = after.len() - after.trim_start_matches([' ', '\t']).len();
        let ((item, back), start) = (list_item(&env.0), cursor - trail);
        let ins = format!("{nl}{item_ind}{item}");
        return Some(Plan::rep(start..cursor + lead, ins.clone(), start + ins.len() - back));
    }
    None
}

struct Enclosing(String, String, Option<String>); // (name, indent, item_indent)
struct LineAt<'a>(u32, usize, Cow<'a, str>, usize); // (number, start, text, len)

#[rustfmt::skip]
impl<'a> LineAt<'a> {
    fn new(lines: &'a dyn TextLines, n: u32, col: usize) -> Option<Self> {
        let t = lines.line(n)?;
        if col > t.len() || !t.is_char_boundary(col) { return None; }
        let len = t.len() - usize::from(t.len() > col && t.ends_with('\r'));
        Some(Self(n, lines.line_start(n), t, len))
    }
    fn nl(&self, lines: &dyn TextLines) -> &'static str {
        let crlf = |t: &str| ["\n", "\r\n"][usize::from(t.ends_with('\r'))];
        if self.0 + 1 < lines.line_count() { crlf(&self.2) }
        else if lines.line_count() > 1 { lines.line(0).map_or("\n", |f| crlf(&f)) }
        else { "\n" }
    }
}

#[rustfmt::skip]
fn leave_list(lines: &dyn TextLines, at: &LineAt<'_>, env: &Enclosing, nl: &str) -> Plan {
    let (next, ns) = (at.0 + 1, lines.line_start(at.0 + 1));
    if let Some((el, en)) = first_unmatched_end(lines, next, 0, None)
        && *en == *env.0 && (next..el).all(|l| lines.line(l).is_some_and(|t| t.trim().is_empty()))
        && let Some(end) = LineAt::new(lines, el, 0)
    {
        let (ins, ee) = (format!("{nl}{}", indent_of(&end.2[..end.3])), end.1 + end.3);
        return Plan { cursor: ee - (ns - at.1) + ins.len(), edits: vec![(at.1..ns, String::new()), (ee..ee, ins)], closer: false };
    }
    Plan::rep(at.1..at.1 + at.3, env.1.clone(), at.1 + env.1.len())
}

#[rustfmt::skip]
fn balance(line: &str, o: char, c: char) -> i32 {
    let (mut d, mut esc) = (0, false);
    for ch in strip_comment(line).chars() {
        if esc { esc = false; } else if ch == '\\' { esc = true; } else { d += i32::from(ch == o) - i32::from(ch == c); }
    }
    d
}
#[rustfmt::skip]
fn escaped_braces(line: &str) -> i32 {
    let (b, mut n, mut i) = (strip_comment(line).as_bytes(), 0, 0);
    while i + 1 < b.len() {
        if b[i] == b'\\' { n += i32::from(b[i + 1] == b'{') - i32::from(b[i + 1] == b'}'); i += 2; } else { i += 1; }
    }
    n
}
#[rustfmt::skip]
fn left_right(line: &str) -> i32 {
    let (s, mut n, mut i) = (strip_comment(line), 0, 0);
    while let Some(off) = s[i..].find('\\') {
        let at = i + off + 1;
        let w = s.as_bytes()[at..].iter().take_while(|b| b.is_ascii_alphabetic()).count();
        n += i32::from(&s[at..at + w] == "left") - i32::from(&s[at..at + w] == "right");
        i = at + if w > 0 { w } else { s[at..].chars().next().map_or(0, char::len_utf8) };
        if i >= s.len() { break; }
    }
    n
}

#[rustfmt::skip]
fn begin_with_args(before: &str) -> Option<(usize, &str)> {
    let s = strip_comment(before);
    if s.len() != before.len() { return None; }
    let s = s.trim_end();
    let mut pos = s.len();
    while let Some(open) = s[..pos].rfind("\\begin{") {
        pos = open;
        if esc_bs(&s[..open]) { continue; }
        let rest = &s[open + 7..];
        let Some(cl) = rest.find('}') else { continue };
        let name = &rest[..cl];
        if !name.is_empty() && name.bytes().all(env_name_char) {
            return only_arguments(&rest[cl + 1..]).then_some((open, name));
        }
    }
    None
}

#[rustfmt::skip]
fn only_arguments(s: &str) -> bool {
    let (b, mut i) = (s.as_bytes(), 0);
    while i < b.len() {
        i += b[i..].iter().take_while(|c| matches!(c, b' ' | b'\t')).count();
        if i == b.len() { break; }
        let brk = match b[i] { b'[' => true, b'{' => false, _ => return false };
        let (mut br, mut j, mut ok) = (0i32, i + 1, false);
        while j < b.len() {
            if b[j] == b'\\' { j += 1; }
            else if br == 0 && b[j] == b"}]"[usize::from(brk)] { ok = true; break; }
            else { br += i32::from(b[j] == b'{') - i32::from(b[j] == b'}'); }
            j += 1;
        }
        if !ok { return false; }
        i = j + 1;
    }
    true
}

#[rustfmt::skip]
fn enclosing_env(lines: &dyn TextLines, line: u32, col: usize) -> Option<Enclosing> {
    let (mut stack, mut item_ind, mut found) = (Vec::<Rc<str>>::new(), None, None);
    let mut visit = |ind: &str, toks: &[EnvTok]| {
        for t in toks.iter().rev() {
            match t.kind {
                EnvKind::End => stack.push(t.name.clone()),
                EnvKind::Begin => match stack.iter().rposition(|n| *n == t.name) {
                    Some(i) => stack.truncate(i),
                    None => { found = Some(Enclosing(t.name.to_string(), ind.into(), item_ind.take())); return ControlFlow::Break(()); }
                },
                EnvKind::Item if stack.is_empty() && item_ind.is_none() && t.first => item_ind = Some(ind.into()),
                EnvKind::Item => {}
            }
        }
        ControlFlow::Continue(())
    };
    let text = lines.line(line)?;
    let part = text.get(..col.min(text.len()))?;
    if visit(indent_of(part), &env_toks(part, &mut rc_str)).is_continue() {
        let mut read = 1;
        lines.for_env_lines(0..line, true, &mut |_, ind, toks| {
            read += 1;
            match visit(ind, toks) { ControlFlow::Continue(()) if read >= MAX_SCAN_BACK_LINES => ControlFlow::Break(()), f => f }
        });
    }
    found
}

#[rustfmt::skip]
fn first_unmatched_end(lines: &dyn TextLines, line: u32, col: usize, skip: Option<&str>) -> Option<(u32, Rc<str>)> {
    let (mut stack, mut found) = (Vec::<Rc<str>>::new(), None);
    let mut visit = |l: u32, toks: &[EnvTok]| {
        for t in toks {
            match t.kind {
                EnvKind::Begin => stack.push(t.name.clone()),
                EnvKind::End => {
                    if let Some(i) = stack.iter().rposition(|s| *s == t.name) { stack.truncate(i); }
                    else if skip != Some(&*t.name) { found = Some((l, t.name.clone())); return ControlFlow::Break(()); }
                }
                EnvKind::Item => {}
            }
        }
        ControlFlow::Continue(())
    };
    let start_next = if col > 0 {
        if let Some(t) = lines.line(line) {
            let tail = t.get(col.min(t.len())..).unwrap_or_default();
            if visit(line, &env_toks(tail, &mut rc_str)).is_break() { return found; }
        }
        line + 1
    } else { line };
    lines.for_env_lines(start_next..lines.line_count(), false, &mut |l, _, toks| visit(l, toks));
    found
}

#[rustfmt::skip]
fn count_env(lines: &dyn TextLines, name: &str) -> (usize, usize) {
    let (mut b, mut e) = (0, 0);
    lines.for_env_lines(0..lines.line_count(), false, &mut |_, _, toks| {
        for t in toks.iter().filter(|t| *t.name == *name) {
            b += usize::from(t.kind == EnvKind::Begin);
            e += usize::from(t.kind == EnvKind::End);
        }
        ControlFlow::Continue(())
    });
    (b, e)
}

#[rustfmt::skip]
pub fn env_unclosed(text: &str, from: usize, name: &str, ours: bool) -> bool {
    let lines = StrText::new(text);
    let (l, c) = lines.position(from);
    env_unclosed_at(&lines, l, c, name, ours)
}

#[rustfmt::skip]
pub fn env_unclosed_at(lines: &dyn TextLines, line: u32, col: usize, name: &str, ours: bool) -> bool {
    let (b, e) = count_env(lines, name);
    if e >= b + usize::from(!ours) { return false; }
    first_unmatched_end(lines, line, col, Some(name)).is_none_or(|(_, other)| {
        let (ob, oe) = count_env(lines, &other);
        oe <= ob
    })
}

// ───────────── Per-editor GTK glue ─────────────

type PendingEnter = (u64, u32, usize, String, String, Plan);
type CursorLine = (u32, usize, usize, String, usize, Mode, bool);

#[derive(Default)]
#[rustfmt::skip]
struct Attached {
    state: Weak<WindowState>, editor: Weak<Editor>, handler: Cell<Option<keys::HandlerId>>,
    preedit: Cell<bool>, signals: RefCell<SignalGroup>, closers: RefCell<Vec<gtk::TextMark>>,
    pending_enter: RefCell<Option<PendingEnter>>, dots: Cell<Option<(u64, i32)>>,
    envs: EnvIndex, observer: Cell<Option<ObserverId>>,
}

thread_local! { static EDITORS: RefCell<Vec<Rc<Attached>>> = const { RefCell::new(Vec::new()) }; }

#[rustfmt::skip]
fn attached_of(editor: &Editor) -> Option<Rc<Attached>> {
    EDITORS.with_borrow(|es| es.iter().find(|a| std::ptr::eq(a.editor.as_ptr(), editor)).cloned())
}
#[rustfmt::skip]
fn mode_at_line(doc: &Document, l: u32, t: &str, c: u32) -> Mode {
    Mode::of(&doc.context_at_line_col(l, t, c), |p| doc.context_at_line_col(l, t, p))
}
fn cur_iter(buf: &sourceview5::Buffer) -> gtk::TextIter {
    buf.iter_at_mark(&buf.get_insert())
}

#[rustfmt::skip]
pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    if attached_of(editor).is_some() || !completion::is_latex(editor.document().path()) { return; }
    let (view, buf) = (editor.view(), editor.buffer());
    let att = Rc::new(Attached { state: Rc::downgrade(state), editor: Rc::downgrade(editor), ..Default::default() });
    let mut sg = SignalGroup::new();
    sg.push(buf, buf.connect_cursor_position_notify(weak_cb!(&att, |a, b| {
        if let Some((_, at)) = a.dots.get() && cur_iter(b).offset() != at { a.dots.set(None); }
    })));
    sg.push(view, view.connect_preedit_changed(weak_cb!(&att, |a, _, t| a.preedit.set(!t.is_empty()))));
    att.signals.replace(sg);
    att.observer.set(Some(editor.document().connect_lines_changed(weak_cb!(&att, |a, f, r, ad| a.envs.changed(f, r, ad)))));
    let w = Rc::downgrade(&att);
    att.handler.set(keys::register(view, keys::PRIORITY_TYPING, move |ev, m| {
        w.upgrade().map_or(glib::Propagation::Proceed, |a| a.on_key(ev, m))
    }));
    EDITORS.with_borrow_mut(|es| { es.retain(|a| a.editor.strong_count() > 0); es.push(att); });
}

#[rustfmt::skip]
pub(crate) fn is_env_unclosed(editor: &Editor, line: u32, col: usize, name: &str, ours: bool) -> bool {
    let doc = editor.document();
    if let Some(att) = attached_of(editor) { return env_unclosed_at(&att.lines(editor), line, col, name, ours); }
    doc.with_text(|t| {
        let idx = doc.line_index();
        let from = if line < idx.line_count() { (idx.line_start(line) + col).min(t.len()) } else { t.len() };
        env_unclosed(t, from, name, ours)
    })
}

#[rustfmt::skip]
pub fn detach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let rem = EDITORS.with_borrow_mut(|es| es.iter().position(|a| std::ptr::eq(a.editor.as_ptr(), Rc::as_ptr(editor))).map(|i| es.remove(i)));
    let Some(a) = rem else { return };
    if let Some(id) = a.handler.take() { keys::unregister(editor.view(), id); }
    a.signals.borrow_mut().clear();
    for m in a.closers.take() { if !m.is_deleted() { editor.buffer().delete_mark(&m); } }
    a.pending_enter.replace(None);
    a.dots.set(None);
    if let Some(id) = a.observer.take() { editor.document().disconnect(id); }
}

#[rustfmt::skip]
impl Attached {
    fn lines<'a>(&'a self, ed: &'a Editor) -> DocLines<'a> {
        DocLines { doc: ed.document(), buffer: ed.buffer(), envs: &self.envs, copy: OnceCell::new() }
    }
    fn on_key(self: &Rc<Self>, ev: &keys::KeyEvent, mode: VimMode) -> glib::Propagation {
        if mode != VimMode::Insert { return glib::Propagation::Proceed; }
        let dots = self.space_after_dots(ev);
        let handled = self.handle(ev);
        if let Some((ver, at)) = dots {
            let w = Rc::downgrade(self);
            glib::idle_add_local_full(glib::Priority::HIGH, move || {
                if let Some(a) = w.upgrade() { a.keep_space_after_dots(ver, at); }
                glib::ControlFlow::Break
            });
        }
        [glib::Propagation::Proceed, glib::Propagation::Stop][usize::from(handled)]
    }
    fn handle(self: &Rc<Self>, ev: &keys::KeyEvent) -> bool {
        let (Some(st), Some(ed)) = (self.state.upgrade(), self.editor.upgrade()) else { return false };
        let (view, doc, buf, cfg) = (ed.view(), ed.document(), ed.buffer(), &st.config.typing);
        if !view.is_editable() || view.overwrites() || self.preedit.get() || !doc.has_line_states() { return false; }
        let cmd = ev.state.intersects(CMD_MODS);
        let is_enter = matches!(ev.keyval, gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter)
            && !cmd && !ev.state.contains(gdk::ModifierType::SHIFT_MASK);
        let typed = snippets::typed_char(ev.keyval, ev.state)
            .filter(|c| matches!(c, '{' | '[' | '(' | '|' | '}' | ']' | ')' | '$' | '.'));
        if buf.has_selection() {
            return matches!(typed, Some(c @ ('(' | '[' | '{' | '$')) if self.wrap_selection(c, &st, &ed, cfg));
        }
        if ev.keyval == gdk::Key::BackSpace && !cmd { self.run_char_or_bs(None, &st, &ed, cfg) }
        else if is_enter { self.enter(&ed, cfg) }
        else if let Some(c) = typed.filter(|&c| c != '.' || cfg.replacements) { self.run_char_or_bs(Some(c), &st, &ed, cfg) }
        else { false }
    }
    fn wrap_selection(&self, c: char, st: &Rc<WindowState>, ed: &Rc<Editor>, cfg: &TypingCfg) -> bool {
        let (o, cl) = match c {
            '(' if cfg.autopair => ("(", ")"), '[' if cfg.autopair => ("[", "]"),
            '{' if cfg.autopair => ("{", "}"), '$' if cfg.smart_dollar => ("$", "$"),
            _ => return false,
        };
        let (doc, buf) = (ed.document(), ed.buffer());
        if completion::snippet_active(st, ed) { return false; }
        let Some((s, e)) = buf.selection_bounds().filter(|(a, b)| a != b) else { return false };
        let (l, col) = doc.line_index().position(doc.byte_offset(&s));
        let Some(text) = doc.line_text(l) else { return false };
        let mode = mode_at_line(doc, l, &text, col.min(text.len() as u32));
        if mode == Mode::Off || (c == '$' && mode != Mode::Text) { return false; }
        let (ms, me) = (buf.create_mark(None, &s, false), buf.create_mark(None, &e, true));
        buf.begin_user_action();
        buf.insert(&mut buf.iter_at_mark(&ms), o);
        buf.insert(&mut buf.iter_at_mark(&me), cl);
        buf.end_user_action();
        buf.select_range(&buf.iter_at_mark(&me), &buf.iter_at_mark(&ms));
        for m in [&ms, &me] { if !m.is_deleted() { buf.delete_mark(m); } }
        completion::hide(st, ed);
        ed.view().scroll_mark_onscreen(&buf.get_insert());
        true
    }
    fn cursor_line(&self, ed: &Editor) -> Option<CursorLine> {
        let doc = ed.document();
        let offset = doc.byte_offset(&cur_iter(ed.buffer()));
        let (line, col, start) = { let i = doc.line_index(); let (l, c) = i.position(offset); (l, c, i.line_start(l)) };
        let mut text = doc.line_text(line)?;
        let crlf = text.ends_with('\r');
        if crlf { text.pop(); }
        let col = (col as usize).min(text.len());
        if !text.is_char_boundary(col) { return None; }
        let mode = mode_at_line(doc, line, &text, col as u32);
        Some((line, start, offset, text, col, mode, crlf))
    }
    fn run_char_or_bs(&self, ch: Option<char>, st: &Rc<WindowState>, ed: &Rc<Editor>, cfg: &TypingCfg) -> bool {
        let Some(at) = self.cursor_line(ed) else { return false };
        let (doc, buf) = (ed.document(), ed.buffer());
        let (next_auto, lines) = (self.next_is_auto_closer(buf), self.lines(ed));
        let para = Paragraph::around(&lines, at.0);
        let typed = Typed { before: &at.3[..at.4], after: &at.3[at.4..], mode: at.5, next_auto, paragraph: &para };
        if let Some(c) = ch && let Some((trig, with)) = replacement(c, &typed, cfg) {
            let need = with == DOTS && dots_need_braces(typed.after, || lines.line(at.0 + 1));
            let with = if need { DOTS_BRACED } else { with };
            let done = completion::type_and_replace(st, ed, c, trig, with);
            if done {
                let (cur, mut s) = (cur_iter(buf), cur_iter(buf));
                s.backward_chars(DOTS_CHARS);
                let ok = with == DOTS && buf.slice(&s, &cur, true) == DOTS;
                self.dots.set(ok.then(|| (doc.version(), cur.offset())));
            }
            return done;
        }
        let plan = match ch {
            Some(c) => on_char(c, &typed, cfg, &mut |n, f| env_unclosed_at(&lines, at.0, f, n, f > typed.before.len()), ["\n", "\r\n"][usize::from(at.6)]),
            None => on_backspace(&typed, cfg),
        };
        let Some(plan) = plan else { return false };
        let moved = plan.edits.is_empty();
        if ch.is_none() || moved || (next_auto && plan.edits.iter().any(|(r, _)| r.start == at.4 && r.end > r.start)) {
            self.prune_closers(buf, Some(&cur_iter(buf)));
        }
        if !self.apply(ed, at.1, at.4, &plan) { return false; }
        if ch.is_none() || moved { completion::hide(st, ed); }
        true
    }
    fn enter(self: &Rc<Self>, ed: &Editor, cfg: &TypingCfg) -> bool {
        let Some(at) = self.cursor_line(ed).filter(|a| a.5 != Mode::Off) else { return false };
        let (view, doc) = (ed.view(), ed.document());
        let unit = if !view.is_insert_spaces_instead_of_tabs() { "\t".into() } else {
            let w = if view.indent_width() > 0 { view.indent_width() } else { i32::try_from(view.tab_width()).unwrap_or(2) };
            " ".repeat(usize::try_from(w).unwrap_or(2).clamp(1, 16))
        };
        let mode_at = |off: usize| {
            if off == at.2 { return at.5; }
            if (at.1..=at.1 + at.3.len()).contains(&off) { return mode_at_line(doc, at.0, &at.3, (off - at.1) as u32); }
            let (l, c) = doc.line_index().position(off);
            doc.line_text(l).map_or(Mode::Text, |t| mode_at_line(doc, l, &t, c))
        };
        let Some(plan) = on_enter_lines(&self.lines(ed), at.0, at.4, &mode_at, cfg, &unit) else { return false };
        if completion::popup_visible(ed) {
            self.pending_enter.replace(Some((doc.version(), at.0, at.2, at.3[..at.4].into(), at.3[at.4..].into(), plan)));
            let w = Rc::downgrade(self);
            glib::idle_add_local_full(glib::Priority::HIGH, move || {
                if let Some(a) = w.upgrade() { a.finish_enter(); }
                glib::ControlFlow::Break
            });
            return false;
        }
        self.apply(ed, 0, at.2, &plan)
    }
    fn finish_enter(&self) {
        let (Some(p), Some(ed)) = (self.pending_enter.take(), self.editor.upgrade()) else { return };
        let (doc, buf) = (ed.document(), ed.buffer());
        if doc.version() == p.0 { return; }
        let (Some(old), Some(new)) = (doc.line_text(p.1), doc.line_text(p.1 + 1)) else { return };
        let (old, new, cur) = (old.trim_end_matches('\r'), new.trim_end_matches('\r'), cur_iter(buf));
        let off = doc.byte_offset(&cur);
        let ok = {
            let i = doc.line_index();
            old == p.3 && new.ends_with(&p.4) && new[..new.len() - p.4.len()].trim().is_empty()
                && off == i.line_start(p.1 + 1) + new.len() - p.4.len()
                && i.line_start(p.1) + old.len() == p.2 && off >= p.2
        };
        let Some(mut start) = ok.then(|| doc.iter_at_byte(p.2)).flatten() else { return };
        self.end_snippets();
        buf.begin_user_action();
        buf.delete(&mut start, &mut cur.clone());
        self.apply(&ed, 0, p.2, &p.5);
        buf.end_user_action();
    }
    fn apply(&self, ed: &Editor, base: usize, cursor: usize, plan: &Plan) -> bool {
        let (doc, buf) = (ed.document(), ed.buffer());
        if !plan.edits.iter().all(|(r, _)| doc.iter_at_byte(base + r.start).is_some() && doc.iter_at_byte(base + r.end).is_some()) {
            return false;
        }
        if !plan.edits.iter().all(|(r, t)| r.end == cursor && (r.start == cursor || t.is_empty())) { self.end_snippets(); }
        buf.begin_user_action();
        for (r, text) in plan.edits.iter().rev() {
            let Some(mut s) = doc.iter_at_byte(base + r.start) else { continue };
            if r.end > r.start && let Some(mut e) = doc.iter_at_byte(base + r.end) { buf.delete(&mut s, &mut e); }
            if !text.is_empty() { buf.insert(&mut s, text); }
        }
        buf.end_user_action();
        if let Some(c) = doc.iter_at_byte(base + plan.cursor) {
            buf.place_cursor(&c);
            if plan.closer {
                self.prune_closers(buf, None);
                let mark = buf.create_mark(None, &c, false);
                let evicted = {
                    let mut cs = self.closers.borrow_mut();
                    let ev = (cs.len() >= MAX_TRACKED_CLOSERS).then(|| cs.remove(0));
                    cs.push(mark);
                    ev
                };
                if let Some(m) = evicted && !m.is_deleted() { buf.delete_mark(&m); }
            }
        }
        ed.view().scroll_mark_onscreen(&buf.get_insert());
        true
    }
    fn space_after_dots(&self, ev: &keys::KeyEvent) -> Option<(u64, i32)> {
        let (ver, at) = self.dots.get()?;
        let nl = matches!(ev.keyval, gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter) && !ev.state.intersects(CMD_MODS);
        if !nl && snippets::typed_char(ev.keyval, ev.state) != Some(' ') { return None; }
        let ed = self.editor.upgrade()?;
        let (v, doc, buf) = (ed.view(), ed.document(), ed.buffer());
        let ok = doc.version() == ver && cur_iter(buf).offset() == at && v.is_editable()
            && !v.overwrites() && !self.preedit.get() && !buf.has_selection();
        ok.then_some((ver, at))
    }
    fn keep_space_after_dots(&self, ver: u64, at: i32) {
        let (Some(st), Some(ed)) = (self.state.upgrade(), self.editor.upgrade()) else { return };
        let (doc, buf) = (ed.document(), ed.buffer());
        let (mut end, cur) = (buf.iter_at_offset(at), cur_iter(buf));
        let mut start = end;
        start.backward_chars(DOTS_CHARS);
        if doc.version() == ver || end.offset() != at || cur.offset() <= at
            || !matches!(end.char(), ' ' | '\n' | '\r') || buf.slice(&start, &end, true) != DOTS
        { return; }
        self.end_snippets();
        completion::as_undo_step(&st, &ed, || { buf.begin_user_action(); buf.insert(&mut end, "{}"); buf.end_user_action(); });
    }
    fn end_snippets(&self) {
        if let (Some(st), Some(ed)) = (self.state.upgrade(), self.editor.upgrade()) && completion::snippet_active(&st, &ed) {
            snippets::end_snippet_sessions(ed.view());
        }
    }
    fn prune_closers(&self, buf: &sourceview5::Buffer, drop_at: Option<&gtk::TextIter>) {
        let mut drop_marks = Vec::new();
        self.closers.borrow_mut().retain(|m| {
            let keep = !m.is_deleted() && drop_at.map_or_else(
                || matches!(buf.iter_at_mark(m).char(), ')' | ']' | '}'),
                |c| buf.iter_at_mark(m) != *c,
            );
            if !keep && !m.is_deleted() { drop_marks.push(m.clone()); }
            keep
        });
        for m in drop_marks { if !m.is_deleted() { buf.delete_mark(&m); } }
    }
    fn next_is_auto_closer(&self, buf: &sourceview5::Buffer) -> bool {
        let cur = cur_iter(buf);
        self.closers.borrow().iter().any(|m| !m.is_deleted() && { let it = buf.iter_at_mark(m); it == cur && matches!(it.char(), ')' | ']' | '}') })
    }
}

// ───────────── Sparse EnvIndex & DocLines ─────────────

#[derive(Default)]
#[rustfmt::skip]
struct EnvState {
    built: bool, count: u32, lines: Vec<(u32, Box<str>, Box<[EnvTok]>)>,
    dirty: Option<Range<u32>>, names: HashSet<Rc<str>>,
}

#[derive(Default)]
struct EnvIndex(RefCell<EnvState>);

#[rustfmt::skip]
impl EnvState {
    fn reset(&mut self) { *self = Self::default(); }
    fn read(&mut self, text: &str) -> Option<(Box<str>, Box<[EnvTok]>)> {
        if !has_env_word(text) { return None; }
        let names = &mut self.names;
        let toks = env_toks(text, &mut |n| names.get(n).cloned().unwrap_or_else(|| { let s: Rc<str> = Rc::from(n); names.insert(s.clone()); s }));
        (!toks.is_empty()).then(|| (indent_of(text).into(), toks.into_boxed_slice()))
    }
    fn fill(&mut self, text: &str, idx: &LineIndex) {
        self.reset();
        let mut cs: Vec<u32> = text.match_indices("\\begin").chain(text.match_indices("\\end"))
            .chain(text.match_indices("\\item")).map(|(a, _)| idx.line_of(a)).collect();
        cs.sort_unstable(); cs.dedup();
        self.lines = cs.into_iter().filter_map(|l| self.read(&text[idx.line_range(l)]).map(|(i, t)| (l, i, t))).collect();
        (self.count, self.built) = (idx.line_count(), true);
    }
}

#[rustfmt::skip]
impl EnvIndex {
    fn changed(&self, first: u32, rem: u32, add: u32) {
        let mut st = self.0.borrow_mut();
        if !st.built { return; }
        let Some(end) = first.checked_add(rem).filter(|&e| e <= st.count) else { return st.reset() };
        st.count = st.count - rem + add;
        let (lo, hi) = (st.lines.partition_point(|x| x.0 < first), st.lines.partition_point(|x| x.0 < end));
        st.lines.drain(lo..hi);
        for x in &mut st.lines[lo..] { x.0 = x.0 - rem + add; }
        let sh = |l: u32| if l >= end { l - rem + add } else { l.min(first) };
        let prev = st.dirty.take().map(|d| sh(d.start)..sh(d.end)).filter(|r| !r.is_empty());
        let nr = first..first + add;
        let merged = match (prev, !nr.is_empty()) {
            (Some(p), true) => Some(p.start.min(nr.start)..p.end.max(nr.end)),
            (Some(p), false) => Some(p),
            (None, true) => Some(nr),
            (None, false) => None,
        };
        if merged.as_ref().is_some_and(|r| r.len() > ENV_FILL_AT) { st.reset(); } else { st.dirty = merged; }
    }
    fn ensure(&self, doc: &Document, line_fn: impl Fn(u32) -> Option<String>, with_text: impl FnOnce(&mut dyn FnMut(&str))) {
        let (count, mut st) = (doc.line_index().line_count(), self.0.borrow_mut());
        if st.built && st.count != count { st.reset(); }
        if !st.built { return with_text(&mut |t| st.fill(t, &doc.line_index())); }
        if let Some(d) = st.dirty.take() {
            let (lo, hi) = (st.lines.partition_point(|x| x.0 < d.start), st.lines.partition_point(|x| x.0 < d.end));
            let add: Vec<_> = d.filter_map(|l| line_fn(l).and_then(|t| st.read(&t)).map(|(i, t)| (l, i, t))).collect();
            st.lines.splice(lo..hi, add);
        }
    }
    fn visit(&self, range: Range<u32>, rev: bool, f: &mut EnvVisitor<'_>) {
        let st = self.0.borrow();
        let s = &st.lines[st.lines.partition_point(|x| x.0 < range.start)..st.lines.partition_point(|x| x.0 < range.end)];
        let _ = if rev { s.iter().rev().try_for_each(|(l, i, t)| f(*l, i, t)) } else { s.iter().try_for_each(|(l, i, t)| f(*l, i, t)) };
    }
}

#[rustfmt::skip]
struct DocLines<'a> { doc: &'a Document, buffer: &'a sourceview5::Buffer, envs: &'a EnvIndex, copy: OnceCell<glib::GString> }

#[rustfmt::skip]
impl TextLines for DocLines<'_> {
    fn line_count(&self) -> u32 { self.doc.line_index().line_count() }
    fn line_start(&self, i: u32) -> usize {
        let idx = self.doc.line_index();
        if i < idx.line_count() { idx.line_start(i) } else { idx.text_len() }
    }
    fn line(&self, i: u32) -> Option<Cow<'_, str>> {
        if self.doc.gtk_lines_match() { return self.doc.line_text(i).map(Cow::Owned); }
        let r = { let idx = self.doc.line_index(); (i < idx.line_count()).then(|| idx.line_range(i))? };
        self.copy.get_or_init(|| crate::document::buffer_text(self.buffer)).get(r).map(Cow::Borrowed)
    }
    fn for_env_lines(&self, lines: Range<u32>, rev: bool, f: &mut EnvVisitor<'_>) {
        self.envs.ensure(self.doc, |l| self.line(l).map(Cow::into_owned), |cb| {
            if self.doc.gtk_lines_match() { self.doc.with_text(|t| cb(t)); }
            else { cb(self.copy.get_or_init(|| crate::document::buffer_text(self.buffer))); }
        });
        let count = self.line_count();
        self.envs.visit(lines.start.min(count)..lines.end.min(count), rev, f);
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    use lemma_syntax::{LineStates, ScanConfig, StrLines};
    use std::sync::Arc;

    fn cfg() -> TypingCfg { TypingCfg::default() }
    fn modes(text: &str) -> impl Fn(usize) -> Mode + '_ {
        let index = LineIndex::new(text);
        let mut states = LineStates::new(Arc::new(ScanConfig::default()));
        states.rebuild(&StrLines { text, index: &index });
        move |off| { let (l, c) = index.position(off); let lt = &text[index.line_range(l)]; Mode::of(&states.context_at(l, lt, c), |p| states.context_at(l, lt, p)) }
    }
    fn render(text: &str, base: usize, plan: &Plan, m: char) -> String {
        let sh = Plan { edits: plan.edits.iter().map(|(r, t)| (base + r.start..base + r.end, t.clone())).collect(), cursor: base + plan.cursor, closer: plan.closer };
        let mut out = sh.apply_to(text); out.insert(sh.cursor, m); out
    }
    fn wt<R>(doc: &str, na: bool, f: impl FnOnce(&str, usize, &Typed<'_>, char) -> R) -> R {
        let m = if doc.contains('‸') { '‸' } else { '|' };
        let (cur, text) = (doc.find(m).unwrap(), doc.replacen(m, "", 1));
        let (mode_at, lines) = (modes(&text), StrText::new(&text));
        let (l, c) = lines.position(cur);
        let at_l = LineAt::new(&lines, l, c).unwrap();
        let para = Paragraph::around(&lines, l);
        let typed = Typed { before: &at_l.2[..c], after: &at_l.2[c..at_l.3], mode: mode_at(cur), next_auto: na, paragraph: &para };
        f(&text, at_l.1, &typed, m)
    }
    fn tc(doc: &str, c: char, cfg: &TypingCfg, na: bool) -> Option<String> {
        wt(doc, na, |t, s, at, m| Some(render(t, s, &on_char(c, at, cfg, &mut |n, f| env_unclosed(t, s + f, n, f > at.before.len()), "\n")?, m)))
    }
    fn bs(doc: &str, na: bool) -> Option<String> { wt(doc, na, |t, s, at, m| Some(render(t, s, &on_backspace(at, &cfg())?, m))) }
    fn ent(doc: &str, cfg: &TypingCfg) -> Option<String> {
        let (cur, text) = (doc.find('|').unwrap(), doc.replacen('|', "", 1));
        Some(render(&text, 0, &on_enter(&text, cur, &modes(&text), cfg, "  ")?, '|'))
    }

    #[test]
    fn chars_bs_replacements_enter_and_env_index() {
        let d = cfg();
        for &(doc, c, na, want) in &[
            ("a |", '{', false, Some("a {|}")), ("a |", '[', false, Some("a [|]")), ("a |", '(', false, Some("a (|)")),
            ("$x |$", '(', false, Some("$x (|)$")), ("\\ref|", '{', false, Some("\\ref{|}")), ("\\frac{a}|", '{', false, Some("\\frac{a}{|}")),
            ("a |word", '(', false, None), ("$|\\alpha$", '{', false, None), ("a | b)", '(', false, None),
            ("% a |", '{', false, None), ("\\verb!x |", '{', false, None), ("$\\|$", '{', false, Some("$\\{|\\}$")),
            ("text \\|", '{', false, None), ("text \\|", '[', false, None), ("text \\|", '(', false, None),
            ("a \\\\|", '{', false, Some("a \\\\{|}")), ("$\\left|$", '(', false, Some("$\\left(|\\right)$")),
            ("$\\left|$", '[', false, Some("$\\left[|\\right]$")), ("$\\left|$", '|', false, Some("$\\left||\\right|$")),
            ("$\\left\\|$", '{', false, Some("$\\left\\{|\\right\\}$")), ("$\\left\\|$", '|', false, Some("$\\left\\||\\right\\|$")),
            ("\\left|", '|', false, None), ("$\\upleft|$", '(', false, Some("$\\upleft(|)$")),
            ("$\\left(x|\\right)$", ')', false, Some("$\\left(x\\right)|$")), ("$\\left\\{x|\\right\\}$", '}', false, Some("$\\left\\{x\\right\\}|$")),
            ("$\\left\\{x\\|\\right\\}$", '}', false, Some("$\\left\\{x\\right\\}|$")), ("$\\left\\|x\\‸\\right\\|$", '|', false, Some("$\\left\\|x\\right\\|‸$")),
            ("a {x|}", '}', false, Some("a {x}|")), ("a (x|)", ')', false, Some("a (x)|")), ("a [x|]", ']', false, Some("a [x]|")),
            ("$\\frac{a|}{b}$", '}', false, Some("$\\frac{a}|{b}$")), ("{{x|}", '}', false, None), ("a (x|]", ')', false, None),
            ("$\\{x\\|\\}$", '}', false, Some("$\\{x\\}|$")), ("\\footnote{note \\cite{a|}\n}\n", '}', false, Some("\\footnote{note \\cite{a}|\n}\n")),
            ("\\footnote{As shown\nin \\cite{X|}\nNext.\n", '}', false, None), ("\\footnote{a\n\nb {x|}\n", '}', false, Some("\\footnote{a\n\nb {x}|\n")),
            ("a {x|} % {\n", '}', false, Some("a {x}| % {\n")), ("a | b\nc)\n", '(', false, None), ("a |\n\nc)\n", '(', false, Some("a (|)\n\nc)\n")),
            ("\\section{A long title\non |}\n", '{', false, Some("\\section{A long title\non {|}}\n")),
            ("{{x|}", '}', true, Some("{{x}|")), ("$$\\bigl( a + f(y|)\n b \\bigr)$$", ')', true, Some("$$\\bigl( a + f(y)|\n b \\bigr)$$")),
            ("$[0,1|]$", ')', true, Some("$[0,1)|$")), ("$(0,1|)$", ']', true, Some("$(0,1]|$")),
            ("$[0,1|]$", ')', false, None), ("[0,1|]", ')', true, None), ("a |", '$', false, Some("a $|$")),
            ("a $x|$ b", '$', false, Some("a $x$| b")), ("a $x|", '$', false, None), ("costs \\|", '$', false, None),
            ("a |x", '$', false, None), ("a |\\alpha", '$', false, None), ("% a |", '$', false, None),
            ("$x \\text{if |}$", '$', false, Some("$x \\text{if $|$}$")), ("  \\begin{proof|\n", '}', false, Some("  \\begin{proof}|\n  \\end{proof}\n")),
            ("\\begin{theorem|}\n", '}', false, Some("\\begin{theorem}|\n\\end{theorem}\n")),
            ("\\begin{proof|}\nx\n\\end{proof}\n", '}', false, Some("\\begin{proof}|\nx\n\\end{proof}\n")),
            ("\\begin{itemize}\n\\begin{itemize|\n\\end{itemize}\n", '}', false, Some("\\begin{itemize}\n\\begin{itemize}|\n\\end{itemize}\n\\end{itemize}\n")),
            ("\\begin{enumerate|\n\\item a\n\\end{itemize}\n", '}', false, None),
            ("\\begin{proof}\n\\begin{align|\n\\end{proof}\n", '}', false, Some("\\begin{proof}\n\\begin{align}|\n\\end{align}\n\\end{proof}\n")),
            ("\\\\begin{x|\n", '}', false, None), ("% \\begin{x|\n", '}', false, None),
        ] { assert_eq!(tc(doc, c, &d, na).as_deref(), want, "{doc:?} {c:?}"); }
        assert_eq!((tc("a |", '{', &TypingCfg { autopair: false, ..d }, false), tc("a |", '$', &TypingCfg { smart_dollar: false, ..d }, false), tc("\\begin{x|\n", '}', &TypingCfg { auto_end: false, ..d }, false)), (None, None, None));
        for &(doc, na, want) in &[
            ("a {|}", false, Some("a |")), ("a (|)", false, Some("a |")), ("a [|]", false, Some("a |")), ("a $|$", false, Some("a |")),
            ("$\\{|\\}$", false, Some("$\\|$")), ("$\\left(|\\right)$", false, Some("$\\left|$")),
            ("$\\left\\{|\\right\\}$", false, Some("$\\left\\|$")), ("$\\left\\|‸\\right\\|$", false, Some("$\\left\\‸$")),
            ("a {x|}", false, None), ("a \\{|}", false, None), ("a \\$|$", false, None), ("% {|}", false, None),
            ("Let $|$x$ be.", false, None), ("\\footnote{As shown\nin {|}\nNext.", false, None),
            ("\\footnote{As shown\nin {|}}\nNext.", true, Some("\\footnote{As shown\nin |}\nNext.")),
            ("$\\frac{|}{}$", false, Some("$\\frac|{}$")), ("a $|$\nb $x$", false, Some("a |\nb $x$")),
            ("$\\left( a \\left(|\\right)$", false, None), ("$\\{ a \\{|\\}$", false, None),
        ] { assert_eq!(bs(doc, na).as_deref(), want, "{doc:?}"); }
        let on = TypingCfg { replacements: true, ..d };
        let rep = |doc, c, cfg: &TypingCfg| wt(doc, false, |_, _, at, _| replacement(c, at, cfg));
        let dots = Some(("...", "\\dots"));
        for (doc, c, cfg, w) in [
            ("Wait..|", '.', &on, dots), ("..|", '.', &on, dots), ("a\\\\..|", '.', &on, dots), ("$\\text{and so on..|}$", '.', &on, dots),
            ("Wait..|", '.', &d, None), ("Wait.|", '.', &on, None), ("Wait..|", ',', &on, None), ("$x_1, ..|$", '.', &on, None),
            ("\\input{..|}", '.', &on, None), ("% and so on..|", '.', &on, None), ("\\begin{verbatim}\n..|\n\\end{verbatim}", '.', &on, None),
            ("\\..|", '.', &on, None), ("Wait...|", '.', &on, None),
        ] { assert_eq!(rep(doc, c, cfg), w, "{doc:?}"); }
        let br = |a: &str, n: Option<&str>| dots_need_braces(a, || n.map(|s| Cow::Owned(s.into())));
        for (a, n, y) in [
            (" and", None, true), ("\tand", None, true), ("", Some("and"), true), ("  ", Some("  and"), true),
            (" % a note", Some("and"), true), ("", Some(""), false), ("", Some("  \r"), false), (" ", None, false),
            (" % a note", None, false), (", and", Some("and"), false), ("}", Some("and"), false), ("% a note", Some("and"), false),
        ] { assert_eq!(br(a, n), y); }
        for &(doc, want) in &[
            ("\\begin{theorem}[Main]|\n", Some("\\begin{theorem}[Main]\n  |\n\\end{theorem}\n")),
            ("  \\begin{tabular}{cc}|\n", Some("  \\begin{tabular}{cc}\n    |\n  \\end{tabular}\n")),
            ("\\begin{proof}|\n\\end{proof}\n", Some("\\begin{proof}\n  |\n\\end{proof}\n")),
            ("\\begin{itemize}|\n", Some("\\begin{itemize}\n  \\item |\n\\end{itemize}\n")),
            ("\\begin{document}|\n", Some("\\begin{document}\n|\n\\end{document}\n")),
            ("\\begin{document}|\n\\end{document}", None), ("\\begin{proof} text|\n\\end{proof}\n", None), ("% \\begin{proof}|\n", None),
            ("é\n\\begin{proof}|", Some("é\n\\begin{proof}\n  |\n\\end{proof}")),
            ("\\begin{proof}|\r\n", Some("\\begin{proof}\r\n  |\r\n\\end{proof}\r\n")),
            ("\\begin{itemize}\n  \\item first|\n\\end{itemize}\n", Some("\\begin{itemize}\n  \\item first\n  \\item |\n\\end{itemize}\n")),
            ("\\begin{enumerate}\n  \\item one| two\n\\end{enumerate}\n", Some("\\begin{enumerate}\n  \\item one\n  \\item |two\n\\end{enumerate}\n")),
            ("\\begin{itemize}\n  \\item first\n    more|\n\\end{itemize}\n", Some("\\begin{itemize}\n  \\item first\n    more\n  \\item |\n\\end{itemize}\n")),
            ("\\begin{description}|\n", Some("\\begin{description}\n  \\item[|] \n\\end{description}\n")),
            ("\\begin{description}\n  \\item[A] x\n  \\item[|] \n\\end{description}\nNext", Some("\\begin{description}\n  \\item[A] x\n\\end{description}\n|\nNext")),
            ("\\begin{proof}\n  text|\n\\end{proof}\n", None), ("\\begin{itemize}\n  \\item $x|$\n\\end{itemize}\n", None),
            ("\\begin{itemize}\n  \\item x % note|\n\\end{itemize}\n", None), ("\\begin{itemize}\n  |\\item x\n\\end{itemize}\n", None),
            ("\\begin{itemize}\n\\end{itemize}\n\\begin{proof}\nx|\n\\end{proof}", None),
            ("\\begin{itemize}\n  \\item a\n  \\item |\n\\end{itemize}\nNext", Some("\\begin{itemize}\n  \\item a\n\\end{itemize}\n|\nNext")),
            ("\\begin{itemize}\n  \\item a\n  \\begin{enumerate}\n    \\item b\n    \\item |\n  \\end{enumerate}\n\\end{itemize}\n",
             Some("\\begin{itemize}\n  \\item a\n  \\begin{enumerate}\n    \\item b\n  \\end{enumerate}\n  |\n\\end{itemize}\n")),
            ("\\begin{itemize}\n  \\item |\n  \\item b\n\\end{itemize}\n", Some("\\begin{itemize}\n|\n  \\item b\n\\end{itemize}\n")),
            ("\\item |\n", None),
        ] { assert_eq!(ent(doc, &d).as_deref(), want, "{doc:?}"); }
        assert!(ent("\\begin{description}\n  \\item[A] x\n  \\begin{proof}\n  \\end{proof}\n  done|\n\\end{description}\n", &d).unwrap().contains("done\n  \\item[|] \n"));
        assert_eq!(ent("\\begin{itemize}\n  \\item a|\n\\end{itemize}\n", &TypingCfg { item_on_enter: false, ..d }), None);
        assert_eq!((balance("a $x$ \\$ $$ % $", '$', '\0'), escaped_braces("\\{ \\{ \\} \\\\{ % \\{"), left_right("\\left( \\right) \\left[ \\leftarrow \\\\left \\é"), left_right("\\right"), balance("{a}\\{ }", '{', '}')), (4, 1, 1, -1, -1));
        let st = StrText::new("a\nb\n\nc\nd\ne\n\nf");
        assert_eq!((paragraph_lines(&st, 4), paragraph_lines(&st, 7), paragraph_lines(&st, 0)), ("c\ne\n".into(), "".into(), "b\n".into()));
        assert!(env_unclosed("\n", 0, "x", false) && !env_unclosed("a\n\\end{x}", 0, "x", false) && env_unclosed("a\n% \\end{x}\n", 0, "x", false)
            && env_unclosed("\\begin{x}\\end{x}", 0, "x", false) && !env_unclosed("\\begin{x}\\end{x}", 9, "x", true)
            && env_unclosed("\\begin{proof}\nX\n\\end{proof}\n", 15, "align", false) && !env_unclosed("X\n\\end{proof}\n", 1, "align", false));
        assert_eq!((enclosing_env(&StrText::new("\\begin{a}\n\\begin{b}\\end{b}\nx"), 2, 1).map(|e| e.0), enclosing_env(&StrText::new("x"), 0, 1).map(|e| e.0)), (Some("a".into()), None));
        assert_eq!((begin_with_args("  \\begin{a}[t]{c}  "), begin_with_args("\\begin{a} b"), begin_with_args("\\begin{a}[x={1}]"), begin_with_args("\\begin{a}{")), (Some((2, "a")), None, Some((0, "a")), None));
        let text = "a\n\\begin{x}\nb\n  \\item c % \\end{y}\nd \\end{x}";
        let envs = EnvIndex::default();
        envs.0.borrow_mut().fill(text, &LineIndex::new(text));
        let lines_of = |e: &EnvIndex, r: Range<u32>| { let mut o = Vec::new(); e.visit(r, false, &mut |l, _, _| { o.push(l); ControlFlow::Continue(()) }); o };
        assert_eq!(lines_of(&envs, 0..5), [1, 3, 4]);
        envs.changed(2, 1, 3);
        assert_eq!((lines_of(&envs, 0..7), envs.0.borrow().dirty.clone()), (vec![1, 5, 6], Some(2..5)));
        envs.changed(0, 4, 1);
        assert_eq!(lines_of(&envs, 0..4), [2, 3]);
        let shared = EnvIndex::default();
        shared.0.borrow_mut().fill("\\begin{proof}\n\\end{proof}", &LineIndex::new("\\begin{proof}\n\\end{proof}"));
        let mut names = Vec::new();
        shared.visit(0..2, false, &mut |_, _, ts| { names.push(ts[0].name.clone()); ControlFlow::Continue(()) });
        assert!(Rc::ptr_eq(&names[0], &names[1]));
    }
}
