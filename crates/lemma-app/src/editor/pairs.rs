//! Delimiter pair matching, highlighting, off-screen opener peek, and `%` / Ctrl+% jumping.

use super::{Editor, TexView, VimMode, buffer_is_dark, completion, keys, rgba_u8};
use crate::{
    document::{Document, ObserverId},
    ui::{IdleCoalescer, SignalGroup},
    weak_cb,
    window::WindowState,
};
use adw::prelude::*;
use glib::translate::IntoGlib;
use gtk::gdk;
use lemma_core::LineIndex;
use lemma_syntax::{Context, LineStates, Token, TokenKind};
use sourceview5::prelude::*;
use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const MATCH_TAG: &str = "lemma-pair-match";
pub const UNMATCHED_TAG: &str = "lemma-pair-unmatched";
pub const PRIORITY_PERCENT_KEY: i32 = 60;
pub const MAX_SCAN_LINES: u32 = 400;
const ENV_REFILL_AT: usize = 256;
const FIRST_WINDOW: u32 = 32;
const DEMO_TIMEOUT: Duration = Duration::from_secs(20);

#[rustfmt::skip]
pub const NAMED: &[(&str, &str)] = &[
    ("langle", "rangle"), ("lvert", "rvert"), ("lVert", "rVert"), ("lfloor", "rfloor"),
    ("lceil", "rceil"), ("lbrace", "rbrace"), ("lbrack", "rbrack"), ("lgroup", "rgroup"),
    ("lmoustache", "rmoustache"), ("llbracket", "rrbracket"),
];
#[rustfmt::skip]
const SIZES: &[(&str, DelimSize)] = &[
    ("Bigg", DelimSize::BiggCap), ("bigg", DelimSize::Bigg),
    ("Big", DelimSize::BigCap), ("big", DelimSize::Big),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[rustfmt::skip]
pub enum PairKind {
    Env, Brace, Bracket, Paren, EscapedBrace, Named(u8),
    LeftRight, Sized, Dollar, DoubleDollar, MathParen, MathBracket,
}
#[rustfmt::skip]
impl PairKind {
    fn stops_at_para(self) -> bool { !matches!(self, Self::Env | Self::Brace) }
    fn may_be_on(self, line: &str) -> bool {
        let n: &[u8] = match self {
            Self::Brace => b"{}", Self::Bracket => b"[]", Self::Paren => b"()",
            Self::Dollar | Self::DoubleDollar => b"$", _ => b"\\",
        };
        line.bytes().any(|b| n.contains(&b))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LineDelim(usize, usize, PairKind, bool); // (start, end, kind, open)

#[rustfmt::skip]
fn is_letter(b: u8) -> bool { b.is_ascii_alphabetic() || b == b'@' }
#[rustfmt::skip]
fn is_blank(b: u8) -> bool { matches!(b, b' ' | b'\t' | b'\r' | b'\x0c') }
#[rustfmt::skip]
fn named(n: &str) -> Option<(u8, bool)> {
    NAMED.iter().enumerate().find_map(|(i, &(o, c))| (n == o || n == c).then_some((i as u8, n == o)))
}
#[rustfmt::skip]
fn tok_at(t: &[Token], i: usize) -> Option<Token> {
    t.get(t.partition_point(|x| x.end as usize <= i)).copied().filter(|x| x.start as usize <= i)
}
#[rustfmt::skip]
fn skip_tok(t: &[Token], i: usize) -> bool {
    tok_at(t, i).is_some_and(|x| matches!(x.kind, TokenKind::Comment | TokenKind::Verbatim))
}

#[rustfmt::skip]
fn line_delims(src: &dyn Source, line: u32, text: &str, want: Option<PairKind>) -> Vec<LineDelim> {
    let (states, b, mut toks, mut out, mut i) = (src.states(), text.as_bytes(), Vec::new(), Vec::new(), 0);
    states.tokens(line, text, &mut toks);
    let mut push = |s, e, k, o| { if want.is_none_or(|w| w == k) { out.push(LineDelim(s, e, k, o)); } };
    while i < b.len() {
        if let Some(t) = tok_at(&toks, i) && matches!(t.kind, TokenKind::Comment | TokenKind::Verbatim) {
            i = t.end as usize;
            continue;
        }
        if b[i] == b'\\' {
            i = lex_bs(text, &toks, i, &mut push);
        } else if let Some(p) = b"{}[]()".iter().position(|&c| c == b[i]) {
            push(i, i + 1, [PairKind::Brace, PairKind::Bracket, PairKind::Paren][p / 2], p % 2 == 0);
            i += 1;
        } else if b[i] == b'$' {
            let mut j = i;
            while j < b.len() && b[j] == b'$' && tok_at(&toks, j).is_some_and(|t| t.kind == TokenKind::MathDelim) { j += 1; }
            if j == i { i += 1; continue; }
            if want.is_none_or(|w| matches!(w, PairKind::Dollar | PairKind::DoubleDollar)) {
                let mut p = i;
                while p < j {
                    let (math, disp) = match states.context_at(line, text, p as u32) { Context::Math { display, .. } => (true, display), _ => (false, false) };
                    let two = p + 2 <= j;
                    if math && disp && !two { p += 1; continue; }
                    let (k, w) = [(PairKind::Dollar, 1), (PairKind::DoubleDollar, 2)][usize::from(two && (disp || !math))];
                    push(p, p + w, k, !math);
                    p += w;
                }
            }
            i = j;
        } else { i += 1; }
    }
    out
}

#[rustfmt::skip]
fn lex_bs(text: &str, toks: &[Token], i: usize, push: &mut dyn FnMut(usize, usize, PairKind, bool)) -> usize {
    let (b, j) = (text.as_bytes(), i + 1);
    let Some(&c) = b.get(j) else { return b.len() };
    if !is_letter(c) {
        if let Some(p) = b"{}()[]".iter().position(|&x| x == c) {
            push(i, j + 1, [PairKind::EscapedBrace, PairKind::MathParen, PairKind::MathBracket][p / 2], p % 2 == 0);
            return j + 1;
        }
        return (j + c.leading_ones().clamp(1, 4) as usize).min(b.len());
    }
    let k = j + 1 + b[j + 1..].iter().take_while(|&&x| is_letter(x)).count();
    let name = &text[j..k];
    match name {
        "begin" | "end" => {
            let ok = tok_at(toks, i).is_some_and(|t| matches!(t.kind, TokenKind::Begin | TokenKind::End));
            let p = k + b[k..].iter().take_while(|&&x| is_blank(x)).count();
            if ok && b.get(p) == Some(&b'{') && let Some(len) = b[p + 1..].iter().position(|&x| x == b'}') {
                push(i, p + len + 2, PairKind::Env, name == "begin");
                return p + len + 2;
            }
            k
        }
        "left" | "right" => { let e = delim_end(text, toks, k); push(i, e, PairKind::LeftRight, name == "left"); e }
        "middle" => delim_end(text, toks, k),
        _ => {
            if let Some(suf) = SIZES.iter().find_map(|&(s, _)| name.strip_prefix(s).filter(|r| matches!(*r, "" | "l" | "r" | "m"))) {
                let e = delim_end(text, toks, k);
                let open = match suf {
                    "l" => Some(true), "r" => Some(false), "m" => None,
                    _ => match text[k..e].trim_start() {
                        "(" | "[" | "\\{" => Some(true), ")" | "]" | "\\}" => Some(false),
                        d => d.strip_prefix('\\').and_then(named).map(|(_, o)| o),
                    },
                };
                if let Some(o) = open { push(i, e, PairKind::Sized, o); }
                return e;
            }
            if let Some((idx, o)) = named(name) { push(i, k, PairKind::Named(idx), o); }
            k
        }
    }
}

#[rustfmt::skip]
fn delim_end(text: &str, toks: &[Token], k: usize) -> usize {
    let b = text.as_bytes();
    let p = k + b[k..].iter().take_while(|&&x| is_blank(x)).count();
    (|| {
        let c = *b.get(p)?;
        (!matches!(c, b'{' | b'}' | b'%') && !skip_tok(toks, p)).then_some(())?;
        if c != b'\\' { return Some((p + c.leading_ones().clamp(1, 4) as usize).min(b.len())); }
        let d = *b.get(p + 1)?;
        if !is_letter(d) { return Some((p + 1 + d.leading_ones().clamp(1, 4) as usize).min(b.len())); }
        Some(p + 2 + b[p + 2..].iter().take_while(|&&x| is_letter(x)).count())
    })().unwrap_or(k)
}

// ───────────── Source & fast-path ─────────────

trait Source {
    fn index(&self) -> &LineIndex;
    fn states(&self) -> &LineStates;
    fn lines(&self, lines: Range<u32>) -> Option<Cow<'_, str>>;
    fn with_text(&self, f: &mut dyn FnMut(&str));
}

struct Win<'s>(Range<u32>, usize, Cow<'s, str>); // (lines, base, text)
#[rustfmt::skip]
impl Win<'_> {
    fn read<'s>(src: &'s dyn Source, ls: Range<u32>) -> Option<Win<'s>> {
        let (idx, n) = (src.index(), src.index().line_count());
        let r = ls.start.min(n)..ls.end.min(n);
        (!r.is_empty()).then_some(())?;
        Some(Win(r.clone(), idx.line_start(r.start), src.lines(r)?))
    }
    fn line(&self, idx: &LineIndex, l: u32) -> Option<&str> {
        let r = idx.line_range(l);
        self.2.get(r.start.checked_sub(self.1)?..r.end.checked_sub(self.1)?)
    }
}

#[rustfmt::skip]
fn is_math_at(src: &dyn Source, l: u32, col: u32) -> bool {
    let idx = src.index();
    Win::read(src, l..l + 1).and_then(|w| Some(src.states().context_at(l, w.line(idx, l)?, col).is_math())).unwrap_or(false)
}

/// Sound O(1) fast-path: false guarantees byte `c` cannot fall inside any delimiter token.
#[rustfmt::skip]
fn byte_may_be_delim(b: &[u8], mut c: usize) -> bool {
    if c >= b.len() { return false; }
    while c > 0 && (b[c] & 0xC0) == 0x80 { c -= 1; }
    let cmd_end = |e: usize| {
        let i = e - b[..e].iter().rev().take_while(|&&x| is_letter(x)).count();
        (i < e && i > 0 && b[i - 1] == b'\\').then(|| &b[i..e])
    };
    let p = c - b[..c].iter().rev().take_while(|&&x| is_blank(x)).count();
    let is_sz = |w: &[u8]| matches!(w, b"left" | b"right" | b"begin" | b"end") || w.starts_with(b"big") || w.starts_with(b"Big");
    if b"{}[]()$\\".contains(&b[c]) || (is_letter(b[c]) && cmd_end(c + 1).is_some()) || cmd_end(p).is_some_and(is_sz) {
        return true;
    }
    let Some(o) = b[..c].iter().rposition(|&x| x == b'{' || x == b'}').filter(|&o| b[o] == b'{') else { return false };
    let q = o - b[..o].iter().rev().take_while(|&&x| is_blank(x)).count();
    b[..q].ends_with(b"\\begin") || b[..q].ends_with(b"\\end")
}

#[rustfmt::skip]
fn may_touch_delim(line: &str, col: usize, side: Side) -> bool {
    let b = line.as_bytes();
    let here = || byte_may_be_delim(b, col) || (col > 0 && byte_may_be_delim(b, col - 1));
    match side {
        Side::On => byte_may_be_delim(b, col),
        Side::OnOrBefore => here(),
        Side::OnOrAfter | Side::Near => here() || b[col.saturating_sub(1).min(b.len())..].iter().any(|c| b"{}[]()$\\".contains(c)),
    }
}

// ───────────── Environment cache ─────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnvTok(u32, u32, u32, u32, bool); // (line, start, end, name_id, open)

#[derive(Default)]
#[rustfmt::skip]
struct EnvCache {
    built: bool, line_count: u32, toks: Vec<EnvTok>, dirty: Option<Range<u32>>,
    names: HashMap<Box<str>, u32>, names_vec: Vec<Box<str>>, in_change: bool, retagged: Option<Range<u32>>,
}

#[rustfmt::skip]
impl EnvCache {
    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.names.get(name) { return id; }
        let (id, boxed): (u32, Box<str>) = (u32::try_from(self.names_vec.len()).unwrap_or(u32::MAX), name.into());
        self.names.insert(boxed.clone(), id);
        self.names_vec.push(boxed);
        id
    }
    fn reset(&mut self) { *self = Self::default(); }
    fn line_range(&self, line: u32) -> Range<usize> {
        self.toks.partition_point(|t| t.0 < line)..self.toks.partition_point(|t| t.0 <= line)
    }
    fn lex_env(&mut self, src: &dyn Source, line: u32, lt: &str, out: &mut Vec<EnvTok>) {
        if !lt.contains("\\begin") && !lt.contains("\\end") { return; }
        for d in line_delims(src, line, lt, Some(PairKind::Env)) {
            let tok = &lt[d.0..d.1];
            if let Some(o) = tok.find('{') {
                let id = self.intern(&tok[o + 1..tok.len() - 1]);
                out.push(EnvTok(line, d.0 as u32, d.1 as u32, id, d.3));
            }
        }
    }
    fn mark_dirty(&mut self, r: Range<u32>) {
        let r = r.start.min(self.line_count)..r.end.min(self.line_count);
        if r.is_empty() { return; }
        let m = self.dirty.take().map_or(r.clone(), |d| d.start.min(r.start)..d.end.max(r.end));
        if m.len() > ENV_REFILL_AT { self.reset(); } else { self.dirty = Some(m); }
    }
    fn lines_changed(&mut self, first: u32, rem: u32, add: u32) {
        self.in_change = false;
        let ret = self.retagged.take();
        if !self.built { return; }
        let Some(end) = first.checked_add(rem).filter(|&e| e <= self.line_count) else { return self.reset() };
        self.line_count = self.line_count - rem + add;
        let (lo, hi) = (self.toks.partition_point(|t| t.0 < first), self.toks.partition_point(|t| t.0 < end));
        self.toks.drain(lo..hi);
        for t in &mut self.toks[lo..] { t.0 = t.0 - rem + add; }
        let sh = |l: u32| if l >= end { l - rem + add } else { l.min(first) };
        self.dirty = self.dirty.take().map(|d| sh(d.start)..sh(d.end)).filter(|r| !r.is_empty());
        self.mark_dirty(first..first + add);
        if let Some(r) = ret && self.built { self.mark_dirty(r); }
    }
    fn retag(&mut self, r: Range<u32>) {
        if !self.built { return; }
        if self.in_change {
            let m = self.retagged.take().map_or(r.clone(), |p| p.start.min(r.start)..p.end.max(r.end));
            self.retagged = Some(m);
        } else { self.mark_dirty(r); }
    }
    fn ensure(&mut self, src: &dyn Source) {
        let count = src.index().line_count();
        if self.built && self.line_count != count { self.reset(); }
        if !self.built {
            self.reset();
            let (idx, mut toks) = (src.index(), Vec::new());
            src.with_text(&mut |text| {
                let mut cs: Vec<u32> = text.match_indices("\\begin").chain(text.match_indices("\\end"))
                    .map(|(a, _)| idx.line_of(a)).collect();
                cs.sort_unstable(); cs.dedup();
                for l in cs { if let Some(lt) = text.get(idx.line_range(l)) { self.lex_env(src, l, lt, &mut toks); } }
            });
            (self.toks, self.line_count, self.built) = (toks, count, true);
        } else if let Some(d) = self.dirty.take() {
            let (lo, hi) = (self.toks.partition_point(|t| t.0 < d.start), self.toks.partition_point(|t| t.0 < d.end));
            let mut toks = Vec::new();
            if let Some(w) = Win::read(src, d) {
                for l in w.0.clone() { if let Some(lt) = w.line(src.index(), l) { self.lex_env(src, l, lt, &mut toks); } }
            }
            self.toks.splice(lo..hi, toks);
        }
    }
    fn partner_at(&self, at: usize) -> Option<EnvTok> {
        let (me, mut d) = (self.toks[at], 0i32);
        let mut step = |t: &EnvTok| { (t.3 == me.3).then_some(())?; d += [-1, 1][usize::from(t.4 == me.4)]; (d < 0).then_some(*t) };
        if me.4 { self.toks[at + 1..].iter().find_map(&mut step) } else { self.toks[..at].iter().rev().find_map(&mut step) }
    }
}

// ───────────── Matching ─────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Partner {
    Found(Range<usize>),
    Unmatched,
    Unknown,
}
#[derive(Clone, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub struct Pair { pub kind: PairKind, pub open: bool, pub token: Range<usize>, pub partner: Partner }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    On,
    OnOrBefore,
    OnOrAfter,
    Near,
}

#[rustfmt::skip]
fn find_pair(src: &dyn Source, envs: &RefCell<EnvCache>, off: usize, side: Side) -> Option<Pair> {
    let idx = src.index();
    (off <= idx.text_len()).then_some(())?;
    let (line, col) = idx.position(off);
    let col = col as usize;
    let win = Win::read(src, line..line + 1)?;
    let text = win.line(idx, line)?;
    may_touch_delim(text, col, side).then_some(())?;
    let ds = line_delims(src, line, text, None);
    let on = |c: usize| ds.iter().position(|d| d.0 <= c && c < d.1);
    let at = match side {
        Side::On => on(col),
        Side::OnOrBefore => on(col).or_else(|| col.checked_sub(1).and_then(on)),
        Side::OnOrAfter => on(col).or_else(|| ds.iter().position(|d| d.0 >= col)),
        Side::Near => on(col).or_else(|| col.checked_sub(1).and_then(on)).or_else(|| ds.iter().position(|d| d.0 >= col)),
    }?;
    let (d, base) = (ds[at], idx.line_start(line));
    let partner = if d.2 == PairKind::Env {
        let mut c = envs.borrow_mut();
        c.ensure(src);
        let r = c.line_range(line);
        match c.toks[r.clone()].iter().position(|t| t.1 == d.0 as u32).map(|p| c.partner_at(r.start + p)) {
            Some(Some(t)) => { let s = idx.line_start(t.0); Partner::Found(s + t.1 as usize..s + t.2 as usize) }
            Some(None) => Partner::Unmatched,
            None => Partner::Unknown,
        }
    } else { search(src, line, &ds, at) };
    Some(Pair { kind: d.2, open: d.3, token: base + d.0..base + d.1, partner })
}

#[rustfmt::skip]
fn search(src: &dyn Source, line: u32, delims: &[LineDelim], at: usize) -> Partner {
    let (idx, me, mut d) = (src.index(), delims[at], 0i32);
    let mut scan = |l: u32, ds: &[LineDelim]| -> Option<Partner> {
        let mut step = |x: &LineDelim| { if x.2 != me.2 { return false; } d += [-1, 1][usize::from(x.3 == me.3)]; d < 0 };
        let hit = if me.3 { ds.iter().find(|x| step(x)) } else { ds.iter().rev().find(|x| step(x)) }?;
        let s = idx.line_start(l);
        Some(Partner::Found(s + hit.0..s + hit.1))
    };
    if let Some(p) = scan(line, if me.3 { &delims[at + 1..] } else { &delims[..at] }) { return p; }
    let (count, mut scanned, mut size, mut next) = (idx.line_count(), 0u32, FIRST_WINDOW, line);
    loop {
        let lines = if me.3 {
            if next + 1 >= count { return Partner::Unmatched; }
            next + 1..(next + 1).saturating_add(size).min(count)
        } else {
            if next == 0 { return Partner::Unmatched; }
            next.saturating_sub(size)..next
        };
        let Some(win) = Win::read(src, lines) else { return Partner::Unknown };
        let mut visit = |l: u32| -> Option<Partner> {
            let text = win.line(idx, l)?;
            if me.2.stops_at_para() && text.bytes().all(is_blank) { return Some(Partner::Unmatched); }
            me.2.may_be_on(text).then(|| scan(l, &line_delims(src, l, text, Some(me.2))))?
        };
        let hit = if me.3 { win.0.clone().find_map(&mut visit) } else { win.0.clone().rev().find_map(&mut visit) };
        if let Some(r) = hit { return r; }
        scanned += win.0.len() as u32;
        if (scanned >= MAX_SCAN_LINES && !me.2.stops_at_para()) || scanned >= MAX_SCAN_LINES * 4 { return Partner::Unknown; }
        (next, size) = (if me.3 { win.0.end - 1 } else { win.0.start }, size.saturating_mul(2));
    }
}

// ───────────── Document access & per-view state ─────────────

#[rustfmt::skip]
fn iters_at(ed: &Editor, whole: Option<&str>, offs: &[usize]) -> Vec<Option<gtk::TextIter>> {
    let Some(text) = whole else { return offs.iter().map(|&o| ed.iter_near(o)).collect(); };
    let buf = ed.buffer();
    let mut order: Vec<_> = (0..offs.len()).collect();
    order.sort_by_key(|&i| offs[i]);
    let (mut out, mut pos, mut chars) = (vec![None; offs.len()], 0, 0);
    for i in order {
        let mut at = offs[i].min(text.len());
        while !text.is_char_boundary(at) { at -= 1; }
        chars += text[pos..at].chars().count();
        pos = at;
        out[i] = i32::try_from(chars).ok().map(|c| buf.iter_at_offset(c));
    }
    out
}

#[rustfmt::skip]
struct DocSource<'a> {
    doc: &'a Document, buffer: sourceview5::Buffer, whole: Option<Rc<str>>,
    index: Ref<'a, LineIndex>, states: Ref<'a, LineStates>,
}
#[rustfmt::skip]
impl<'a> DocSource<'a> {
    fn new(doc: &'a Document, whole: Option<Rc<str>>) -> Option<Self> {
        let (buffer, index) = (doc.buffer()?, doc.line_index());
        let states = Ref::filter_map(doc.line_states.borrow(), Option::as_ref).ok()?;
        (states.line_count() == index.line_count()).then_some(Self { doc, buffer, whole, index, states })
    }
}
#[rustfmt::skip]
impl Source for DocSource<'_> {
    fn index(&self) -> &LineIndex { &self.index }
    fn states(&self) -> &LineStates { &self.states }
    fn lines(&self, ls: Range<u32>) -> Option<Cow<'_, str>> {
        let (idx, n) = (&self.index, self.index.line_count());
        let (s, e) = (idx.line_start(ls.start), if ls.end >= n { idx.text_len() } else { idx.line_start(ls.end) });
        if let Some(w) = &self.whole { return w.get(s..e).map(Cow::Borrowed); }
        let (a, b) = if self.doc.gtk_lines_match() {
            let a = self.buffer.iter_at_line(i32::try_from(ls.start).ok()?)?;
            let b = if ls.end >= n { self.buffer.end_iter() } else { self.buffer.iter_at_line(i32::try_from(ls.end).ok()?)? };
            (a, b)
        } else { (self.doc.iter_at_byte(s)?, self.doc.iter_at_byte(e)?) };
        let t = self.buffer.slice(&a, &b, true);
        (t.len() == e - s).then(|| Cow::Owned(t.into()))
    }
    fn with_text(&self, f: &mut dyn FnMut(&str)) {
        match &self.whole { Some(w) => f(w), None => self.doc.with_text(|t| f(t)) }
    }
}

struct Shown(
    u64,
    Vec<Range<usize>>,
    bool,
    bool,
    gtk::TextTag,
    Vec<(gtk::TextMark, gtk::TextMark)>,
);

#[derive(Default)]
#[rustfmt::skip]
struct ViewPairs {
    view: glib::WeakRef<TexView>, editor: Weak<Editor>, envs: RefCell<EnvCache>,
    text_cache: RefCell<Option<(u64, Rc<str>)>>, shown: RefCell<Option<Shown>>,
    peek: RefCell<Option<gtk::Label>>, peek_key: Cell<Option<(u64, u32)>>, pending: IdleCoalescer,
    observers: RefCell<Vec<ObserverId>>, signals: RefCell<SignalGroup>, key_handler: Cell<Option<keys::HandlerId>>,
    typed: RefCell<String>, brackets_were_on: Cell<bool>, applying: Cell<bool>,
    cached_tags: RefCell<(Option<gtk::TextTag>, Option<gtk::TextTag>)>,
}
#[rustfmt::skip]
impl ViewPairs {
    fn whole_text(&self, doc: &Document) -> Option<Rc<str>> {
        if doc.gtk_lines_match() { self.text_cache.replace(None); return None; }
        let v = doc.version();
        if let Some((cv, t)) = &*self.text_cache.borrow() && *cv == v { return Some(t.clone()); }
        let t: Rc<str> = doc.text().into();
        self.text_cache.replace(Some((v, t.clone())));
        Some(t)
    }
}

thread_local! { static VIEWS: RefCell<Vec<Rc<ViewPairs>>> = const { RefCell::new(Vec::new()) }; }

#[rustfmt::skip]
fn lookup(view: &TexView) -> Option<Rc<ViewPairs>> {
    VIEWS.with_borrow(|vs| vs.iter().find(|v| v.view.upgrade().is_some_and(|w| &w == view)).cloned())
}
#[rustfmt::skip]
fn cursor_side(ed: &Editor) -> Side {
    let blk = matches!(ed.vim_status().map(|s| s.mode), Some(VimMode::Normal | VimMode::Visual | VimMode::VisualLine | VimMode::VisualBlock));
    [Side::OnOrBefore, Side::On][usize::from(blk)]
}
#[rustfmt::skip]
fn with_source<R>(ed: &Editor, f: impl FnOnce(&dyn Source, &RefCell<EnvCache>) -> Option<R>) -> Option<R> {
    let doc = ed.document();
    match lookup(ed.view()) {
        Some(vp) => f(&DocSource::new(doc, vp.whole_text(doc))?, &vp.envs),
        None => f(&DocSource::new(doc, None)?, &RefCell::default()),
    }
}

pub fn pair_at(editor: &Editor, offset: usize, side: Side) -> Option<Pair> {
    with_source(editor, |s, e| find_pair(s, e, offset, side))
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub struct EnvSpan { pub name: String, pub begin: Range<usize>, pub end: Range<usize> }
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MathKind {
    Dollar,
    DoubleDollar,
    Paren,
    Bracket,
    Env(String),
}
#[derive(Clone, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub(crate) struct MathSpan { pub(crate) kind: MathKind, pub(crate) open: Range<usize>, pub(crate) close: Range<usize> }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DelimSize {
    Bare,
    LeftRight,
    Big,
    BigCap,
    Bigg,
    BiggCap,
}
#[derive(Clone, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub(crate) struct MathDelimSpan {
    pub(crate) kind: PairKind, pub(crate) size: DelimSize, pub(crate) open: Range<usize>,
    pub(crate) close: Range<usize>, pub(crate) open_delim: String, pub(crate) close_delim: String,
}

#[rustfmt::skip]
fn find_enclosing_delim(
    src: &dyn Source, off: usize, line_ok: impl Fn(&str) -> bool, tok_ok: impl Fn(u32, &str, LineDelim) -> bool,
) -> Option<(PairKind, Range<usize>, Range<usize>)> {
    let idx = src.index();
    let (sl, sc) = idx.position(off);
    let (mut scanned, mut size, mut end) = (0u32, FIRST_WINDOW, sl + 1);
    while end > 0 {
        let win = Win::read(src, end.saturating_sub(size)..end)?;
        for l in win.0.clone().rev() {
            let text = win.line(idx, l)?;
            (l == sl || !text.bytes().all(is_blank)).then_some(())?;
            if !line_ok(text) { continue; }
            let ds = line_delims(src, l, text, None);
            for (i, &d) in ds.iter().enumerate().rev() {
                if !d.3 || (l == sl && d.0 > sc as usize) || !tok_ok(l, text, d) { continue; }
                if let Partner::Found(close) = search(src, l, &ds, i) && close.end >= off {
                    let b = idx.line_start(l);
                    return Some((d.2, b + d.0..b + d.1, close));
                }
            }
        }
        scanned += win.0.len() as u32;
        (scanned < MAX_SCAN_LINES && win.0.start > 0).then_some(())?;
        (end, size) = (win.0.start, size.saturating_mul(2));
    }
    None
}

/// O(local) backward walk tracking closed-environment counts by interned id.
#[rustfmt::skip]
fn enclosing_env_in(src: &dyn Source, envs: &RefCell<EnvCache>, off: usize, math: bool) -> Option<EnvSpan> {
    let mut cache = envs.borrow_mut();
    cache.ensure(src);
    let idx = src.index();
    let span_of = |t: &EnvTok| { let b = idx.line_start(t.0); b + t.1 as usize..b + t.2 as usize };
    let first_after = cache.toks.partition_point(|t| span_of(t).start <= off);
    let mut closed: HashMap<u32, u32> = HashMap::new();
    for i in (0..first_after).rev() {
        let t = cache.toks[i];
        let tr = span_of(&t);
        if !t.4 {
            if tr.end < off { *closed.entry(t.3).or_default() += 1; }
            continue;
        }
        if let Some(c) = closed.get_mut(&t.3) && *c > 0 { *c -= 1; continue; }
        let Some(end) = cache.partner_at(i) else { continue };
        let er = span_of(&end);
        if er.end < off || (math && !is_math_at(src, t.0, t.2)) { continue; }
        return Some(EnvSpan { name: cache.names_vec.get(t.3 as usize)?.to_string(), begin: tr, end: er });
    }
    None
}

pub fn enclosing_env(editor: &Editor, offset: usize) -> Option<EnvSpan> {
    with_source(editor, |s, e| enclosing_env_in(s, e, offset, false))
}
pub(crate) fn enclosing_math(editor: &Editor, offset: usize) -> Option<MathSpan> {
    with_source(editor, |s, e| enclosing_math_in(s, e, offset))
}

#[rustfmt::skip]
fn enclosing_math_in(src: &dyn Source, envs: &RefCell<EnvCache>, off: usize) -> Option<MathSpan> {
    (off <= src.index().text_len()).then_some(())?;
    let delim = find_enclosing_delim(
        src, off, |t| t.contains('$') || t.contains("\\(") || t.contains("\\["),
        |_, _, d| matches!(d.2, PairKind::Dollar | PairKind::DoubleDollar | PairKind::MathParen | PairKind::MathBracket),
    ).map(|(k, open, close)| {
        let kind = match k { PairKind::Dollar => MathKind::Dollar, PairKind::DoubleDollar => MathKind::DoubleDollar, PairKind::MathParen => MathKind::Paren, _ => MathKind::Bracket };
        MathSpan { kind, open, close }
    });
    let env = enclosing_env_in(src, envs, off, true).map(|s| MathSpan { kind: MathKind::Env(s.name), open: s.begin, close: s.end });
    match (delim, env) { (Some(d), Some(e)) => Some(if d.open.start >= e.open.start { d } else { e }), (a, b) => a.or(b) }
}

#[rustfmt::skip]
fn is_resizable(k: PairKind) -> bool {
    matches!(k, PairKind::Paren | PairKind::Bracket | PairKind::EscapedBrace | PairKind::Named(_) | PairKind::LeftRight | PairKind::Sized)
}

#[rustfmt::skip]
fn make_math_delim_span(src: &dyn Source, kind: PairKind, open: Range<usize>, close: Range<usize>) -> Option<MathDelimSpan> {
    let idx = src.index();
    let read = |r: &Range<usize>| {
        let (l, b) = (idx.line_of(r.start), idx.line_start(idx.line_of(r.start)));
        Win::read(src, l..l + 1)?.line(idx, l)?.get(r.start - b..r.end - b).map(str::to_owned)
    };
    let split = |t: &str, o: bool| match kind {
        PairKind::LeftRight => (DelimSize::LeftRight, t.strip_prefix(["\\right", "\\left"][usize::from(o)]).unwrap_or("").trim_start().into()),
        PairKind::Sized => t.strip_prefix('\\').and_then(|a| SIZES.iter().find_map(|&(p, s)| a.strip_prefix(p).map(|r| (s, r))))
            .map_or((DelimSize::Bare, t.into()), |(s, r)| (s, r.strip_prefix(['l', 'r', 'm']).unwrap_or(r).trim_start().into())),
        _ => (DelimSize::Bare, t.into()),
    };
    let (size, open_delim) = split(&read(&open)?, true);
    let (_, close_delim) = split(&read(&close)?, false);
    Some(MathDelimSpan { kind, size, open, close, open_delim, close_delim })
}

pub(crate) fn enclosing_math_delim(editor: &Editor, offset: usize) -> Option<MathDelimSpan> {
    with_source(editor, |s, e| enclosing_math_delim_in(s, e, offset))
}

#[rustfmt::skip]
fn enclosing_math_delim_in(src: &dyn Source, envs: &RefCell<EnvCache>, off: usize) -> Option<MathDelimSpan> {
    let idx = src.index();
    (off <= idx.text_len()).then_some(())?;
    if let Some(p) = find_pair(src, envs, off, Side::OnOrBefore) && is_resizable(p.kind) && let Partner::Found(partner) = p.partner {
        let (open, close) = if p.open { (p.token, partner) } else { (partner, p.token) };
        let l = idx.line_of(open.start);
        if is_math_at(src, l, (open.start - idx.line_start(l)) as u32) {
            return make_math_delim_span(src, p.kind, open, close);
        }
    }
    let (k, o, c) = find_enclosing_delim(src, off, |_| true, |l, t, d| is_resizable(d.2) && src.states().context_at(l, t, d.0 as u32).is_math())?;
    make_math_delim_span(src, k, o, c)
}

// ───────────── Highlighting, peek & jump ─────────────

#[rustfmt::skip]
pub fn highlighted(editor: &Editor) -> Option<(Vec<Range<usize>>, bool)> {
    let vp = lookup(editor.view())?;
    let shown = vp.shown.borrow();
    let s = shown.as_ref()?;
    let (doc, buf) = (editor.document(), editor.buffer());
    if s.0 == doc.version() { return Some((s.1.clone(), s.2)); }
    let mut rs: Vec<_> = s.5.iter().map(|(a, b)| doc.byte_offset(&buf.iter_at_mark(a))..doc.byte_offset(&buf.iter_at_mark(b))).collect();
    rs.sort_by_key(|r| r.start);
    Some((rs, s.2))
}
#[rustfmt::skip]
pub fn refresh_now(editor: &Editor) { if let Some(vp) = lookup(editor.view()) { vp.pending.cancel(); update(&vp); } }
#[rustfmt::skip]
fn schedule(vp: &Rc<ViewPairs>) { vp.pending.schedule(glib::Priority::HIGH_IDLE, weak_cb!(vp, |v| update(&v))); }
#[rustfmt::skip]
fn cursor_offset(ed: &Editor, whole: Option<&str>) -> usize {
    let it = ed.buffer().iter_at_mark(&ed.buffer().get_insert());
    match whole {
        None => ed.document().byte_offset(&it),
        Some(t) => t.char_indices().nth(usize::try_from(it.offset()).unwrap_or(0)).map_or(t.len(), |(b, _)| b),
    }
}

#[rustfmt::skip]
fn update(vp: &Rc<ViewPairs>) {
    let Some(ed) = vp.editor.upgrade() else { return };
    let (doc, buf) = (ed.document(), ed.buffer());
    let whole = vp.whole_text(doc);
    let wanted = DocSource::new(doc, whole.clone())
        .and_then(|s| find_pair(&s, &vp.envs, cursor_offset(&ed, whole.as_deref()), cursor_side(&ed)))
        .and_then(|p| match p.partner {
            Partner::Found(r) => { let mut rs = vec![p.token, r]; rs.sort_by_key(|x| x.start); Some((rs, true, !p.open)) }
            Partner::Unmatched => Some((vec![p.token], false, false)),
            Partner::Unknown => None,
        });
    let ver = doc.version();
    let same = match (&*vp.shown.borrow(), &wanted) {
        (None, None) => true,
        (Some(s), Some((r, m, c))) => s.0 == ver && s.1 == *r && s.2 == *m && s.3 == *c,
        _ => false,
    };
    if same { return update_peek(vp, &ed); }
    clear(vp, &ed);
    let Some((ranges, matched, closing)) = wanted else {
        let peek = vp.peek.borrow().clone();
        if let Some(l) = peek { l.set_visible(false); }
        return;
    };
    let tbl = buf.tag_table();
    let get = |n: &str| tbl.lookup(n).unwrap_or_else(|| { let t = gtk::TextTag::new(Some(n)); tbl.add(&t); style_tag(buf, &t, n == UNMATCHED_TAG); t });
    let (mt, ut) = (get(MATCH_TAG), get(UNMATCHED_TAG));
    vp.cached_tags.replace((Some(mt.clone()), Some(ut.clone())));
    let tag = if matched { mt } else { ut };
    let offs: Vec<_> = ranges.iter().flat_map(|r| [r.start, r.end]).collect();
    let mut marks = Vec::with_capacity(ranges.len());
    for pair in iters_at(&ed, whole.as_deref(), &offs).chunks(2) {
        let [Some(a), Some(b)] = pair else { continue };
        vp.applying.set(true); buf.apply_tag(&tag, a, b); vp.applying.set(false);
        marks.push((buf.create_mark(None, a, true), buf.create_mark(None, b, false)));
    }
    vp.shown.replace(Some(Shown(ver, ranges, matched, closing, tag, marks)));
    update_peek(vp, &ed);
}

#[rustfmt::skip]
fn show_peek(vp: &ViewPairs, ed: &Editor) -> Option<()> {
    let (view, vis) = (ed.view(), ed.view().visible_rect());
    (vis.y() > 0 && vis.width() > 0 && vis.height() > 0 && view.is_mapped()).then_some(())?;
    let (off, ver, it) = vp.shown.borrow().as_ref().filter(|s| s.2 && s.3).and_then(|s| {
        let m = &s.5.first()?.0;
        (!m.is_deleted()).then(|| (s.1[0].start, s.0, ed.buffer().iter_at_mark(m)))
    })?;
    let top = view.line_at_y(vis.y()).0.line();
    (it.line() < top || (it.line() == top && view.iter_location(&it).y() < vis.y())).then_some(())?;
    let (doc, line) = (ed.document(), ed.document().line_index().line_of(off));
    let existing = vp.peek.borrow().clone();
    let label = existing.unwrap_or_else(|| {
        let l = gtk::Label::builder().can_focus(false).focusable(false).can_target(false)
            .visible(false).ellipsize(pango::EllipsizeMode::End).max_width_chars(48).xalign(0.0)
            .css_classes(["osd", "caption", "monospace", "lemma-pair-peek"]).build();
        view.add_overlay(&l, 0, 0);
        vp.peek.replace(Some(l.clone()));
        l
    });
    if vp.peek_key.get() != Some((ver, line)) {
        label.set_text(&format!("Ln {}: {}", line + 1, doc.line_text(line).unwrap_or_default().trim()));
        vp.peek_key.set(Some((ver, line)));
    }
    label.set_visible(true);
    let (_, w, _, _) = label.measure(gtk::Orientation::Horizontal, -1);
    let x = (vis.x() + vis.width() - w - view.right_margin() - 8).max(vis.x() + view.left_margin());
    view.move_overlay(&label, x, vis.y() + 6);
    Some(())
}

#[rustfmt::skip]
fn update_peek(vp: &ViewPairs, ed: &Editor) {
    if show_peek(vp, ed).is_none() {
        let peek = vp.peek.borrow().clone();
        if let Some(l) = peek && l.is_visible() { l.set_visible(false); }
    }
}

#[rustfmt::skip]
fn clear(vp: &ViewPairs, ed: &Editor) {
    let Some(shown) = vp.shown.take() else { return };
    let buf = ed.buffer();
    for (s, e) in shown.5 {
        if !s.is_deleted() && !e.is_deleted() { buf.remove_tag(&shown.4, &buf.iter_at_mark(&s), &buf.iter_at_mark(&e)); }
        for m in [&s, &e] { if !m.is_deleted() { buf.delete_mark(m); } }
    }
}

#[rustfmt::skip]
fn style_tag(buf: &sourceview5::Buffer, tag: &gtk::TextTag, unmatched: bool) {
    let dark = buffer_is_dark(buf);
    for p in ["foreground-set", "background-set", "weight-set"] { tag.set_property(p, false); }
    if unmatched {
        let (bg, fg) = if dark { (rgba_u8(0xf6, 0x61, 0x51, 0.26), rgba_u8(0xff, 0x93, 0x8c, 1.0)) }
            else { (rgba_u8(0xe0, 0x1b, 0x24, 0.14), rgba_u8(0xc0, 0x1c, 0x28, 1.0)) };
        tag.set_background_rgba(Some(&bg)); tag.set_foreground_rgba(Some(&fg));
        return;
    }
    let st = buf.style_scheme().and_then(|s| s.style("bracket-match"));
    let col = |v: Option<glib::GString>| v.and_then(|v| gdk::RGBA::parse(&v).ok());
    if let Some(s) = st.as_ref().filter(|s| s.is_background_set()) && let Some(bg) = col(s.background()) {
        tag.set_background_rgba(Some(&bg));
        if s.is_foreground_set() && let Some(fg) = col(s.foreground()) { tag.set_foreground_rgba(Some(&fg)); }
    } else {
        let a = adw::StyleManager::default().accent_color_rgba();
        tag.set_background_rgba(Some(&gdk::RGBA::new(a.red(), a.green(), a.blue(), [0.25, 0.32][usize::from(dark)])));
    }
    if st.as_ref().is_none_or(|s| s.is_bold_set() && s.is_bold()) { tag.set_weight(pango::Weight::Bold.into_glib()); }
}

#[rustfmt::skip]
fn restyle(buf: &sourceview5::Buffer) {
    for (n, u) in [(MATCH_TAG, false), (UNMATCHED_TAG, true)] {
        if let Some(t) = buf.tag_table().lookup(n) { style_tag(buf, &t, u); }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Jump {
    Moved,
    Unmatched,
    Nothing,
}

#[rustfmt::skip]
pub fn jump_in(editor: &Editor) -> Jump {
    let side = [Side::Near, Side::OnOrAfter][usize::from(cursor_side(editor) == Side::On)];
    let whole = lookup(editor.view()).and_then(|vp| vp.whole_text(editor.document()));
    let Some(pair) = pair_at(editor, cursor_offset(editor, whole.as_deref()), side) else { return Jump::Nothing };
    let target = match pair.partner {
        Partner::Found(r) => r,
        Partner::Unmatched => { editor.view().error_bell(); return Jump::Unmatched; }
        Partner::Unknown => return Jump::Nothing,
    };
    let Some(Some(it)) = iters_at(editor, whole.as_deref(), &[target.start]).pop() else { return Jump::Nothing };
    let buf = editor.buffer();
    let vis = matches!(editor.vim_status().map(|s| s.mode), Some(VimMode::Visual | VimMode::VisualLine | VimMode::VisualBlock));
    if vis { buf.move_mark(&buf.get_insert(), &it); } else { buf.place_cursor(&it); }
    editor.view().scroll_to_mark(&buf.get_insert(), 0.05, false, 0.0, 0.0);
    if let Some(vp) = lookup(editor.view()) { schedule(&vp); }
    Jump::Moved
}

#[rustfmt::skip]
pub fn jump(state: &Rc<WindowState>) {
    let Some(ed) = state.active_editor() else { return };
    match jump_in(&ed) {
        Jump::Moved => {}
        Jump::Unmatched => state.toast("Unmatched delimiter"),
        Jump::Nothing => ed.view().error_bell(),
    }
}

#[rustfmt::skip]
fn on_key(vp: &Rc<ViewPairs>, ed: &Rc<Editor>, ev: &keys::KeyEvent, mode: VimMode) -> glib::Propagation {
    if ev.vim && (mode != VimMode::Insert || ev.keyval == gdk::Key::Escape) { schedule(vp); }
    let typed = vp.typed.take();
    if !ev.vim || mode != VimMode::Normal { return glib::Propagation::Proceed; }
    let Some(name) = keys::key_name(ev.keyval, ev.state) else { vp.typed.replace(typed); return glib::Propagation::Proceed; };
    let pending = ed.vim_status().map(|s| s.command).unwrap_or_default();
    vp.typed.replace(format!("{pending}{name}"));
    if name == "%" && pending.is_empty() && !keys::waits_invisibly(&typed) && jump_in(ed) != Jump::Nothing {
        vp.typed.borrow_mut().clear();
        return glib::Propagation::Stop;
    }
    glib::Propagation::Proceed
}

#[rustfmt::skip]
pub fn attach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let view = editor.view();
    if lookup(view).is_some() || !completion::is_latex(editor.document().path()) { return; }
    let (buf, tbl) = (editor.buffer().clone(), editor.buffer().tag_table());
    let vp = Rc::new(ViewPairs {
        view: view.downgrade(), editor: Rc::downgrade(editor),
        brackets_were_on: Cell::new(buf.is_highlight_matching_brackets()),
        cached_tags: RefCell::new((tbl.lookup(MATCH_TAG), tbl.lookup(UNMATCHED_TAG))), ..Default::default()
    });
    VIEWS.with_borrow_mut(|vs| { vs.retain(|v| v.view.upgrade().is_some()); vs.push(vp.clone()); });
    buf.set_highlight_matching_brackets(false);
    let doc = editor.document();
    vp.observers.replace(vec![
        doc.connect_edit(weak_cb!(&vp, |v, _, _, _| v.envs.borrow_mut().in_change = true)),
        doc.connect_retag(weak_cb!(&vp, |v, l| { v.envs.borrow_mut().retag(l); schedule(&v); })),
        doc.connect_lines_changed(weak_cb!(&vp, |v, f, r, a| { v.envs.borrow_mut().lines_changed(f, r, a); schedule(&v); })),
    ]);
    let mut sg = SignalGroup::new();
    for id in [
        buf.connect_cursor_position_notify(weak_cb!(&vp, |v, _| schedule(&v))),
        buf.connect_style_scheme_notify(restyle),
        buf.connect_apply_tag(weak_cb!(&vp, |v, b, tag, _, _| {
            if !v.applying.get() {
                let c = v.cached_tags.borrow();
                if c.0.as_ref() == Some(tag) || c.1.as_ref() == Some(tag) { b.stop_signal_emission_by_name("apply-tag"); }
            }
        })),
    ] { sg.push(&buf, id); }
    let st = adw::StyleManager::default();
    let on_theme = || { let wb = buf.downgrade(); move |_: &adw::StyleManager| { if let Some(b) = wb.upgrade() { restyle(&b); } } };
    sg.push(&st, st.connect_accent_color_rgba_notify(on_theme()));
    sg.push(&st, st.connect_dark_notify(on_theme()));
    for adj in [view.vadjustment(), view.hadjustment()].into_iter().flatten() {
        sg.push(&adj, adj.connect_value_changed(weak_cb!(&vp, |v, _| {
            let need = v.shown.borrow().as_ref().is_some_and(|s| s.2 && s.3);
            if need && let Some(ed) = v.editor.upgrade() { update_peek(&v, &ed); }
        })));
    }
    vp.signals.replace(sg);
    let (w, ed) = (Rc::downgrade(&vp), Rc::downgrade(editor));
    vp.key_handler.set(keys::register(view, PRIORITY_PERCENT_KEY, move |ev, m| {
        match (w.upgrade(), ed.upgrade()) { (Some(v), Some(e)) => on_key(&v, &e, ev, m), _ => glib::Propagation::Proceed }
    }));
    schedule(&vp);
}

#[rustfmt::skip]
pub fn detach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let Some(vp) = lookup(editor.view()) else { return };
    VIEWS.with_borrow_mut(|vs| vs.retain(|v| !Rc::ptr_eq(v, &vp)));
    vp.pending.cancel();
    let peek = vp.peek.borrow().clone();
    if let Some(l) = peek { l.set_visible(false); }
    clear(&vp, editor);
    vp.observers.take().into_iter().for_each(|id| editor.document().disconnect(id));
    vp.signals.borrow_mut().clear();
    if let Some(id) = vp.key_handler.take() { keys::unregister(editor.view(), id); }
    editor.buffer().set_highlight_matching_brackets(vp.brackets_were_on.get());
    vp.envs.borrow_mut().reset();
    vp.text_cache.replace(None);
}

const DEMO_TEX: &str = "\\documentclass{article}\n\\usepackage{amsmath,amsthm}\n\\newtheorem{theorem}{Theorem}\n\n\
\\begin{document}\n\\section{Pairs}\n\n\\begin{theorem}\\label{thm:pairs}\nFor $f\\colon X \\to Y$ and every $x$,\n\
\\begin{equation}\n  \\left( \\sum_{i=1}^{n} \\bigl\\langle f(x_i), y \\bigr\\rangle \\right)^{2}\n  \
\\le \\Bigl\\{ \\lvert x \\rvert \\Bigr\\}\n\\end{equation}\n\\end{theorem}\n\\end{document}\n";

#[rustfmt::skip]
pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    let ed = match state.active_editor() {
        Some(ed) => ed,
        None => {
            let dir = crate::fsutil::private_temp_dir("lemma-pairs-demo-").map_err(|e| format!("temp dir: {e}"))?;
            let path = dir.join("pairs.tex");
            std::fs::write(&path, DEMO_TEX).map_err(|e| format!("{}: {e}", path.display()))?;
            state.open_file(&path).await?
        }
    };
    let doc = ed.document().clone();
    crate::testmode::wait_until(DEMO_TIMEOUT, "the scanner states", || doc.has_line_states()).await?;
    let text = doc.text();
    let offset = match std::env::var("LEMMA_DEMO_PAIR") {
        Ok(n) if !n.is_empty() => text.find(&n).ok_or_else(|| format!("LEMMA_DEMO_PAIR {n:?} not found"))?,
        _ => {
            let body = text.find("\\section").or_else(|| text.find("\\begin{document}").map(|i| i + 1)).unwrap_or(0);
            let idx = LineIndex::new(&text);
            let near = |&at: &usize| matches!(pair_at(&ed, at, Side::On), Some(Pair { partner: Partner::Found(e), .. }) if idx.line_of(e.start) - idx.line_of(at) <= 30);
            text[body..].match_indices("\\begin{").map(|(i, _)| body + i).find(near).ok_or("no environment with its end nearby")?
        }
    };
    ed.place_cursor_at(offset);
    let (buf, view) = (ed.buffer().clone(), ed.view().clone());
    view.grab_focus();
    crate::testmode::wait_until(DEMO_TIMEOUT, "the view", || { state.window.queue_draw(); view.is_mapped() && view.height() > 0 }).await?;
    view.scroll_to_mark(&buf.get_insert(), 0.0, true, 0.0, 0.3);
    refresh_now(&ed);
    crate::testmode::wait_until(DEMO_TIMEOUT, "the highlight", || highlighted(&ed).is_some()).await?;
    crate::testmode::wait_for_frames(&state.window, 1).await;
    Ok(())
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    use lemma_core::TextEdit;
    use lemma_syntax::{ScanConfig, StrLines};
    use std::sync::Arc;

    struct StrSource { text: String, index: LineIndex, states: LineStates }
    impl StrSource {
        fn new(text: &str) -> Self {
            let index = LineIndex::new(text);
            let mut states = LineStates::new(Arc::new(ScanConfig::default()));
            states.rebuild(&StrLines { text, index: &index });
            Self { text: text.into(), index, states }
        }
        fn edit(&mut self, edit: &TextEdit, cache: &mut EnvCache) {
            cache.in_change = true;
            let (f, r, a) = self.index.line_delta(edit);
            self.index.apply(edit);
            edit.apply(&mut self.text);
            cache.retag(self.states.apply_edit(&StrLines { text: &self.text, index: &self.index }, f, r, a));
            cache.lines_changed(f, r, a);
        }
    }
    impl Source for StrSource {
        fn index(&self) -> &LineIndex { &self.index }
        fn states(&self) -> &LineStates { &self.states }
        fn lines(&self, ls: Range<u32>) -> Option<Cow<'_, str>> {
            let s = self.index.line_start(ls.start);
            let e = if ls.end >= self.index.line_count() { self.text.len() } else { self.index.line_start(ls.end) };
            self.text.get(s..e).map(Cow::Borrowed)
        }
        fn with_text(&self, f: &mut dyn FnMut(&str)) { f(&self.text); }
    }

    const CURSOR: char = '‸';
    fn pair_side(marked: &str, side: Side) -> Option<(PairKind, String, String, Option<usize>)> {
        let (off, text) = (marked.find(CURSOR).unwrap(), marked.replacen(CURSOR, "", 1));
        let p = find_pair(&StrSource::new(&text), &RefCell::default(), off, side)?;
        let (ps, po) = match &p.partner { Partner::Found(r) => (text[r.clone()].into(), Some(r.start)), Partner::Unmatched => ("UNMATCHED".into(), None), Partner::Unknown => ("UNKNOWN".into(), None) };
        Some((p.kind, text[p.token.clone()].into(), ps, po))
    }

    #[test]
    fn pairs_cache_fixtures_and_enclosing() {
        use PairKind::*;
        for &(m, side, want) in &[
            ("‸\\begin{a}\n  \\begin{a}\n  \\end{a}\n\\end{a}\n", Side::On, Some((Env, "\\begin{a}", "\\end{a}", Some(32)))),
            ("\\begin{a}\n  \\begin{a}\n  \\end{a}\n\\end{a‸}\n", Side::On, Some((Env, "\\end{a}", "\\begin{a}", Some(0)))),
            ("‸\\begin{x}\n\\begin{y}\n\\end{z}\n\\end{y}\n\\end{x}\n", Side::On, Some((Env, "\\begin{x}", "\\end{x}", Some(36)))),
            ("\\begin{x}\n‸\\end{z}\n\\end{x}\n", Side::On, Some((Env, "\\end{z}", "UNMATCHED", None))),
            ("‸\\begin{x}\n\\begin{x}\n\\end{x}\n", Side::On, Some((Env, "\\begin{x}", "UNMATCHED", None))),
            ("\\begin {align*}[t] x \\end{align*}‸", Side::On, None),
            ("\\begin {align*}[t] x ‸\\end{align*}", Side::On, Some((Env, "\\end{align*}", "\\begin {align*}", Some(0)))),
            ("‸\\begin{proof}\n\nA \\begin{x}\\end{x}.\n\n\\end{proof}", Side::On, Some((Env, "\\begin{proof}", "\\end{proof}", Some(36)))),
            ("\\begin{x}\\begin{x}\\end{x}‸\\end{x}", Side::On, Some((Env, "\\end{x}", "\\begin{x}", Some(0)))),
            ("‸\\begin{equ\n\\end{equ}", Side::On, None), ("‸\\begin{x}\n% \\end{x}\n\\end{x}", Side::On, Some((Env, "\\begin{x}", "\\end{x}", Some(20)))),
            ("% ‸\\begin{x}\n\\end{x}", Side::On, None), ("‸\\begin{verbatim}\n\\end{x} { $\n\\end{verbatim}\n", Side::On, Some((Env, "\\begin{verbatim}", "\\end{verbatim}", Some(29)))),
            ("\\begin{verbatim}\n\\end{x} ‸{ $\n\\end{verbatim}\n", Side::On, None), ("‸{ \\verb|}| %}\n}", Side::On, Some((Brace, "{", "}", Some(14)))),
            ("‸\\begin{comment}\n{\n\\end{comment}", Side::On, Some((Env, "\\begin{comment}", "\\end{comment}", Some(18)))),
            ("\\begin{comment}\n‸{\n\\end{comment}", Side::On, None), ("\\url‸{http://x/{a}\n}", Side::On, Some((Brace, "{", "}", Some(18)))),
            ("‸{a{b}c}", Side::On, Some((Brace, "{", "}", Some(6)))), ("{a‸{b}c}", Side::On, Some((Brace, "{", "}", Some(4)))),
            ("{a{b}c‸}", Side::On, Some((Brace, "}", "{", Some(0)))), ("‸{ \\} }", Side::On, Some((Brace, "{", "}", Some(5)))),
            ("$‸\\{ x \\}$", Side::On, Some((EscapedBrace, "\\{", "\\}", Some(6)))), ("‸[a[b]c]", Side::On, Some((Bracket, "[", "]", Some(6)))),
            ("(a(b)c‸)", Side::On, Some((Paren, ")", "(", Some(0)))), ("a \\\\‸[2pt] b", Side::On, Some((Bracket, "[", "]", Some(8)))),
            ("‸\\$ x", Side::On, None), ("‸{\n\na\n}", Side::On, Some((Brace, "{", "}", Some(5)))),
            ("‸(\n\na\n)", Side::On, Some((Paren, "(", "UNMATCHED", None))), ("a ‸]", Side::On, Some((Bracket, "]", "UNMATCHED", None))),
            ("‸[0,1) ]", Side::On, Some((Bracket, "[", "]", Some(6)))), ("$‸\\left. x \\right|$", Side::On, Some((LeftRight, "\\left.", "\\right|", Some(10)))),
            ("$\\left( \\left[ x \\right] ‸\\right)$", Side::On, Some((LeftRight, "\\right)", "\\left(", Some(1)))),
            ("$\\left‸( x \\right)$", Side::On, Some((LeftRight, "\\left(", "\\right)", Some(10)))),
            ("$‸\\left\\langle x \\right\\rangle$", Side::On, Some((LeftRight, "\\left\\langle", "\\right\\rangle", Some(16)))),
            ("$‸\\left \\{ x \\right\\}$", Side::On, Some((LeftRight, "\\left \\{", "\\right\\}", Some(12)))),
            ("$‸\\bigl( x \\bigr)$", Side::On, Some((Sized, "\\bigl(", "\\bigr)", Some(10)))),
            ("$‸\\Bigl\\{ \\bigl( x \\bigr) \\Biggr\\}$", Side::On, Some((Sized, "\\Bigl\\{", "\\Biggr\\}", Some(25)))),
            ("$‸\\big( x \\big)$", Side::On, Some((Sized, "\\big(", "\\big)", Some(9)))),
            ("$‸\\big| x \\big|$", Side::On, None), ("$\\bigm‸| x$", Side::On, None),
            ("$‸\\langle x, \\langle y \\rangle \\rangle$", Side::On, Some((Named(0), "\\langle", "\\rangle", Some(30)))),
            ("$\\lvert x ‸\\rvert$", Side::On, Some((Named(1), "\\rvert", "\\lvert", Some(1)))),
            ("$‸\\left\nx \\right)$", Side::On, Some((LeftRight, "\\left", "\\right)", Some(9)))),
            ("$‸\\left( x$\n\n$\\right)$", Side::On, Some((LeftRight, "\\left(", "UNMATCHED", None))),
            ("‸$a$ and $b$", Side::On, Some((Dollar, "$", "$", Some(2)))), ("$a$ and $b‸$", Side::On, Some((Dollar, "$", "$", Some(8)))),
            ("‸$a \\text{$b$} c$", Side::On, Some((Dollar, "$", "$", Some(15)))), ("$a \\text{‸$b$} c$", Side::On, Some((Dollar, "$", "$", Some(11)))),
            ("‸$$ x $$", Side::On, Some((DoubleDollar, "$$", "$$", Some(5)))), ("$x‸$$y$", Side::On, Some((Dollar, "$", "$", Some(0)))),
            ("$x$‸$y$", Side::On, Some((Dollar, "$", "$", Some(5)))), ("‸\\(a\\)", Side::On, Some((MathParen, "\\(", "\\)", Some(3)))),
            ("‸\\[\n a \n\\]", Side::On, Some((MathBracket, "\\[", "\\]", Some(7)))), ("\\( a ‸$ b \\)", Side::On, None),
            ("‸$a\n\nb$", Side::On, Some((Dollar, "$", "UNMATCHED", None))), ("x ‸$a\nb$ y", Side::On, Some((Dollar, "$", "$", Some(6)))),
            ("a}‸ b", Side::On, None), ("{a}‸ b", Side::OnOrBefore, Some((Brace, "}", "{", Some(0)))),
            ("{a}‸[b]", Side::OnOrBefore, Some((Bracket, "[", "]", Some(5)))),
            ("‸ab \\left( x \\right)", Side::OnOrAfter, Some((LeftRight, "\\left(", "\\right)", Some(12)))),
            ("‸ab\n{}", Side::OnOrAfter, None), ("{}‸ ab", Side::Near, Some((Brace, "}", "{", Some(0)))),
        ] { assert_eq!(pair_side(m, side), want.map(|(k, t, p, o)| (k, t.into(), p.into(), o)), "{m:?} {side:?}"); }
        let (near, far, env) = (format!("‸{{\n{}}}", "a\n".repeat(MAX_SCAN_LINES as usize - 50)), format!("‸{{\n{}}}", "a\n".repeat(MAX_SCAN_LINES as usize + 100)), format!("‸\\begin{{x}}\n{}\\end{{x}}", "a\n".repeat(5000)));
        assert_eq!((pair_side(&near, Side::On).unwrap().2.as_str(), pair_side(&far, Side::On).unwrap().2.as_str(), pair_side(&env, Side::On).unwrap().2.as_str()), ("}", "UNKNOWN", "\\end{x}"));
        let toks = |c: &EnvCache| c.toks.iter().map(|t| (t.0, t.1, t.2, c.names_vec[t.3 as usize].to_string(), t.4)).collect::<Vec<_>>();
        let fresh = |s: &StrSource| { let mut c = EnvCache::default(); c.ensure(s); c };
        let mut src = StrSource::new("\\begin{document}\n\\begin{a}\nx\n\\end{a}\n\\begin{b}\\end{b}\n\\end{document}\n");
        let mut cache = fresh(&src);
        let at = src.text.find("x\n").unwrap();
        src.edit(&TextEdit::insert(at, "\\begin{c}\n\\end{c}\n"), &mut cache);
        cache.ensure(&src); assert_eq!(toks(&cache), toks(&fresh(&src)));
        let s = src.text.find("\\end{a}").unwrap();
        src.edit(&TextEdit::delete(s..s + 8), &mut cache);
        src.edit(&TextEdit::insert(src.index.line_start(1), "\\begin{verbatim}\n"), &mut cache);
        cache.ensure(&src); assert_eq!(toks(&cache), toks(&fresh(&src)));
        src.edit(&TextEdit::insert(src.index.line_start(2), "\\end{verbatim}\n"), &mut cache);
        cache.ensure(&src); assert_eq!(toks(&cache), toks(&fresh(&src)));
        let pieces = ["\\begin{a}", "\\end{a}", "\\begin{b}", "\\end{b}", "\n", "\n\n", "x ", "% ", "\\begin{verbatim}", "\\end{verbatim}", "{", "}", "$", "\\verb|", "|"];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || { seed ^= seed >> 12; seed ^= seed << 25; seed ^= seed >> 27; seed.wrapping_mul(0x2545_f491_4f6c_dd1d) };
        for _ in 0..40 {
            let text: String = (0..30).map(|_| pieces[(next() as usize) % pieces.len()]).collect();
            let (mut src, mut cache) = (StrSource::new(&text), EnvCache::default());
            cache.ensure(&src);
            for _ in 0..25 {
                let len = src.text.len();
                let a = (next() as usize) % (len + 1);
                let b = (a + (next() as usize) % 12).min(len);
                let e = if next() % 2 == 0 { TextEdit::insert(a, pieces[(next() as usize) % pieces.len()]) } else { TextEdit::delete(a..b) };
                src.edit(&e, &mut cache);
                if next() % 3 == 0 { cache.ensure(&src); assert_eq!(toks(&cache), toks(&fresh(&src))); }
            }
            cache.ensure(&src); assert_eq!(toks(&cache), toks(&fresh(&src)));
        }
        let (mut big, mut bc) = (StrSource::new("\\begin{a}\n\\end{a}\n"), EnvCache::default());
        bc.ensure(&big);
        big.edit(&TextEdit::insert(0, "\\begin{b}\n\\end{b}\n".repeat(ENV_REFILL_AT)), &mut bc);
        assert!(!bc.built);
        bc.ensure(&big); assert_eq!(bc.toks.len(), 2 * ENV_REFILL_AT + 2);
        let fix = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        for file in ["proj/main.tex", "proj/chapters/yoneda.tex", "large.tex"] {
            let text = std::fs::read_to_string(fix.join(file)).unwrap();
            let (src, cache, index) = (StrSource::new(&text), RefCell::default(), lemma_syntax::index_file(&text));
            let mut checked = 0;
            for env in &index.envs {
                let Some(el) = env.end_line else { continue };
                let (b, e) = (format!("\\begin{{{}}}", env.name), format!("\\end{{{}}}", env.name));
                let (bl, ell) = (&text[src.index.line_range(env.begin_line)], &text[src.index.line_range(el)]);
                if bl.matches(&b).count() != 1 || ell.matches(&e).count() != 1 { continue; }
                let (at, want) = (src.index.line_start(env.begin_line) + bl.find(&b).unwrap(), src.index.line_start(el) + ell.find(&e).unwrap());
                assert_eq!(find_pair(&src, &cache, at, Side::On).unwrap().partner, Partner::Found(want..want + e.len()));
                assert_eq!(find_pair(&src, &cache, want, Side::On).unwrap().partner, Partner::Found(at..at + b.len()));
                checked += 1;
            }
            assert!(checked * 10 >= index.envs.len() * 9);
        }
        let env_at = |m: &str| { let (o, t) = (m.find(CURSOR).unwrap(), m.replacen(CURSOR, "", 1)); enclosing_env_in(&StrSource::new(&t), &RefCell::default(), o, false).map(|s| s.name) };
        assert_eq!((env_at("\\begin{doc}\\begin{a}\\end{a}\\begin{b}‸\\end{b}\\end{doc}"), env_at("\\begin{doc}\\begin{a}\\end{a} ‸ \\end{doc}"), env_at("\\begin{a}\\begin{a}\\end{a} ‸ \\end{a}"), env_at("\\begin{a} x \\end{‸a}")),
            (Some("b".into()), Some("doc".into()), Some("a".into()), Some("a".into())));
        let math_at = |m: &str| { let (o, t) = (m.find(CURSOR).unwrap(), m.replacen(CURSOR, "", 1)); enclosing_math_in(&StrSource::new(&t), &RefCell::default(), o).map(|s| (s.kind, t[s.open].to_owned(), t[s.close].to_owned())) };
        for (m, w) in [
            ("prose ‸word", None), ("prose $a + ‸b$ tail", Some((MathKind::Dollar, "$".into(), "$".into()))),
            ("prose \\(a + ‸b\\) tail", Some((MathKind::Paren, "\\(".into(), "\\)".into()))),
            ("prose \\[\n  a + ‸b\n\\]\n", Some((MathKind::Bracket, "\\[".into(), "\\]".into()))),
            ("prose $$\n  a + ‸b\n$$\n", Some((MathKind::DoubleDollar, "$$".into(), "$$".into()))),
            ("\\begin{align*}\n  x &= ‸1\n\\end{align*}\n", Some((MathKind::Env("align*".into()), "\\begin{align*}".into(), "\\end{align*}".into()))),
            ("\\begin{equation}\n  x \\text{ for $‸y$} = 1\n\\end{equation}\n", Some((MathKind::Dollar, "$".into(), "$".into()))),
        ] { assert_eq!(math_at(m), w); }
        let delim_at = |m: &str| { let (o, t) = (m.find(CURSOR).unwrap(), m.replacen(CURSOR, "", 1)); enclosing_math_delim_in(&StrSource::new(&t), &RefCell::default(), o).map(|s| (s.size, s.open_delim, s.close_delim)) };
        for (m, w) in [
            ("see (Section ‸2)", None), ("$f(a + [b + ‸c])$", Some((DelimSize::Bare, "[".into(), "]".into()))),
            ("$f(a + [b] + ‸c)$", Some((DelimSize::Bare, "(".into(), ")".into()))),
            ("$\\left( x + ‸y \\right)$", Some((DelimSize::LeftRight, "(".into(), ")".into()))),
            ("$\\Bigl\\langle x, ‸y \\Bigr\\rangle$", Some((DelimSize::BigCap, "\\langle".into(), "\\rangle".into()))),
            ("$\\biggl\\{ x \\mid ‸x > 0 \\biggr\\}$", Some((DelimSize::Bigg, "\\{".into(), "\\}".into()))),
        ] { assert_eq!(delim_at(m), w); }
    }
}
