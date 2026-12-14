//! Line access, scanner configuration and single-line lexer behind [`LineStates`](crate::LineStates).
use crate::context::{ArgKind, COMMANDS, ENVIRONMENTS, SECTIONING, Shape};
use crate::tokens::{Sink, TokenKind as K};
use lemma_core::LineIndex;
use memchr::{memchr, memchr2, memchr3, memmem::Finder};
use std::hash::{BuildHasherDefault, Hasher};
use std::{borrow::Cow, collections::HashMap};

pub trait Lines {
    fn line_count(&self) -> u32;
    fn line(&self, i: u32) -> Cow<'_, str>;
}
#[derive(Clone, Copy, Debug)]
pub struct StrLines<'a> {
    pub text: &'a str,
    pub index: &'a LineIndex,
}
impl Lines for StrLines<'_> {
    fn line_count(&self) -> u32 {
        self.index.line_count()
    }
    fn line(&self, i: u32) -> Cow<'_, str> {
        Cow::Borrowed(&self.text[self.index.line_range(i)])
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanConfig {
    pub math_envs: Vec<String>,
    pub verbatim_envs: Vec<String>,
    pub text_in_math_cmds: Vec<String>,
}
impl Default for ScanConfig {
    fn default() -> Self {
        let n = |s: &str| s.split_whitespace().map(str::to_owned).collect();
        Self {
            math_envs: n(
                "equation align alignat flalign gather multline xalignat xxalignat eqnarray math displaymath dmath",
            ),
            verbatim_envs: n("verbatim Verbatim lstlisting minted comment"),
            text_in_math_cmds: n(
                "text textnormal textrm textup texttt textsf textsc textbf textit mbox fbox intertext shortintertext tag",
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Frame {
    Dollar,
    DoubleDollar,
    Paren,
    Bracket,
    MathEnv(u16, bool),
    Ensure(u8),
    TextInMath(u8),
    Arg(u16, u8, u8, u8),
    Verbatim(u16, bool),
}
use Frame as F;
impl Frame {
    fn depth_mut(&mut self) -> Option<&mut u8> {
        match self {
            F::Ensure(d) | F::TextInMath(d) | F::Arg(_, _, _, d) => Some(d),
            _ => None,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Text,
    Math,
    Arg(ArgKind),
    Verbatim(u16, bool),
}
use Mode as M;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    Content,
    Comment,
    CommandName(usize),
    Verbatim,
    EnvName(bool, usize),
}
#[derive(Debug)]
pub(crate) struct Spec(pub(crate) Box<str>, pub(crate) Shape, u8);
impl Spec {
    fn arg(&self, idx: u8) -> Option<ArgKind> {
        let (i, a) = (usize::from(idx.checked_sub(self.2)?), self.1.args());
        a.get(i)
            .copied()
            .or_else(|| (self.1.3 & 1 != 0).then(|| a.last().copied()).flatten())
    }
    pub(crate) fn kind(&self, idx: u8, close: u8) -> Option<ArgKind> {
        let k = if close == b'}' {
            self.arg(idx)
        } else {
            self.1.0
        };
        k.filter(|&k| k != ArgKind::Other)
    }
}
// Action: 0=none 1=begin 2=end 3=ensuremath 4=verb 5=listing 6=minted 7=url 8=href
#[derive(Clone, Copy, Debug, Default)]
struct CmdInfo(Option<u16>, u8, u8); // (spec, action, flags: 1=sec 2=tim 4=star)
#[derive(Clone, Copy, Debug)]
enum EnvKind {
    Math(u16),
    Verbatim(u16),
    Spec(u16),
}
pub(crate) type EnvEntry = (Box<str>, [Finder<'static>; 2], bool, bool);
#[derive(Debug, Default)]
pub(crate) struct Tables {
    cmds: HashMap<Box<[u8]>, CmdInfo, FxBuild>,
    bloom: [u64; 32],
    envs: HashMap<Box<[u8]>, EnvKind, FxBuild>,
    pub(crate) env_entries: Vec<EnvEntry>,
    pub(crate) specs: Vec<Spec>,
    default_env_spec: u16,
}

#[inline(always)]
fn bloom_bits(n: &[u8]) -> (usize, u64, usize, u64) {
    let (len, f, m, l) = (
        n.len(),
        n.first().copied().unwrap_or(0) as usize,
        n.get(n.len() >> 1).copied().unwrap_or(0) as usize,
        n.last().copied().unwrap_or(0) as usize,
    );
    let h1 = (len * 31 + f * 7 + l) & 2047;
    let h2 = (len * 17 + m * 13 + f) & 2047;
    (h1 >> 6, 1u64 << (h1 & 63), h2 >> 6, 1u64 << (h2 & 63))
}
impl Tables {
    pub(crate) fn new(cfg: &ScanConfig) -> Self {
        let mut t = Self::default();
        for line in COMMANDS.lines() {
            let (code, names) = line.split_once(':').unwrap();
            let shape = Shape::parse(code);
            for name in names.split_whitespace() {
                let id = t.add_spec(name, shape, 0);
                let c = t.cmd_entry(name);
                (c.0, c.2) = (Some(id), c.2 | 4);
            }
        }
        for name in SECTIONING.split_whitespace() {
            t.cmd_entry(name).2 |= 5;
        }
        let acts = "begin|end|ensuremath|verb|Verb lstinline|mintinline mint|url nolinkurl|href";
        for (i, grp) in acts.split('|').enumerate() {
            let a = (i + 1) as u8;
            for name in grp.split_whitespace() {
                let c = t.cmd_entry(name);
                (c.1, c.2) = (a, c.2 | (u8::from(a == 4) * 4));
            }
        }
        for name in &cfg.text_in_math_cmds {
            t.cmd_entry(name).2 |= 6;
        }
        for line in ENVIRONMENTS.lines() {
            let (code, names) = line.split_once(':').unwrap();
            let id = t.add_spec("begin", Shape::parse(code), 1);
            for name in names.split_whitespace() {
                t.envs.insert(name.as_bytes().into(), EnvKind::Spec(id));
            }
        }
        t.default_env_spec = t.add_spec("begin", Shape::parse("X"), 1);
        for (list, is_math) in [(&cfg.verbatim_envs, false), (&cfg.math_envs, true)] {
            for name in list {
                let Ok(id) = u16::try_from(t.env_entries.len()) else {
                    continue;
                };
                let mk = |s: &str| Finder::new(&format!("\\end{{{name}{s}}}")).into_owned();
                let (inl, cmt) = (name == "math", name == "comment");
                t.env_entries
                    .push((name.as_str().into(), [mk(""), mk("*")], inl, cmt));
                let k = [EnvKind::Verbatim(id), EnvKind::Math(id)][usize::from(is_math)];
                t.envs.insert(name.as_bytes().into(), k);
            }
        }
        t
    }
    fn add_spec(&mut self, name: &str, shape: Shape, first: u8) -> u16 {
        let id = u16::try_from(self.specs.len()).expect("specs < 65536");
        self.specs.push(Spec(name.into(), shape, first));
        id
    }
    fn cmd_entry(&mut self, name: &str) -> &mut CmdInfo {
        let (w1, m1, w2, m2) = bloom_bits(name.as_bytes());
        self.bloom[w1] |= m1;
        self.bloom[w2] |= m2;
        self.cmds.entry(name.as_bytes().into()).or_default()
    }
    #[inline]
    fn cmd(&self, name: &[u8]) -> CmdInfo {
        let (w1, m1, w2, m2) = bloom_bits(name);
        if (self.bloom[w1] & m1) == 0 || (self.bloom[w2] & m2) == 0 {
            return CmdInfo::default();
        }
        self.cmds.get(name).copied().unwrap_or_default()
    }
    fn env(&self, name: &[u8]) -> (EnvKind, bool) {
        if let Some(&k) = self.envs.get(name) {
            return (k, false);
        }
        name.strip_suffix(b"*")
            .and_then(|b| self.envs.get(b).copied())
            .filter(|k| !matches!(k, EnvKind::Spec(_)))
            .map_or((EnvKind::Spec(self.default_env_spec), false), |k| (k, true))
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct FxHasher(u64);
impl FxHasher {
    #[inline(always)]
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}
impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for w in words {
            self.add(u64::from_le_bytes(*w));
        }
        if !rest.is_empty() {
            let mut w = [0; 8];
            w[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(w));
        }
    }
    #[inline(always)]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }
    #[inline(always)]
    fn write_u16(&mut self, i: u16) {
        self.add(u64::from(i));
    }
    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }
    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }
}
pub(crate) type FxBuild = BuildHasherDefault<FxHasher>;
pub(crate) const MAX_FRAMES: usize = 16;

#[derive(Clone, Copy)]
pub(crate) struct SmallStack([Frame; MAX_FRAMES], u8);
impl SmallStack {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self([F::Dollar; MAX_FRAMES], 0)
    }
    #[inline]
    pub(crate) fn reset(&mut self, f: &[Frame]) {
        let n = f.len().min(MAX_FRAMES);
        self.0[..n].copy_from_slice(&f[..n]);
        self.1 = n as u8;
    }
    #[inline]
    fn push(&mut self, f: Frame) -> bool {
        if usize::from(self.1) >= MAX_FRAMES {
            return false;
        }
        self.0[usize::from(self.1)] = f;
        self.1 += 1;
        true
    }
    #[inline]
    pub(crate) fn truncate(&mut self, len: usize) {
        self.1 = self.1.min(len as u8);
    }
    #[inline]
    fn last_mut(&mut self) -> Option<&mut Frame> {
        (self.1 > 0).then(|| &mut self.0[usize::from(self.1 - 1)])
    }
}
impl std::ops::Deref for SmallStack {
    type Target = [Frame];
    #[inline]
    fn deref(&self) -> &[Frame] {
        &self.0[..usize::from(self.1)]
    }
}

static SPECIAL: [bool; 256] = {
    let mut t = [false; 256];
    let b = b"\\%${}]),&~#^_";
    let mut i = 0;
    while i < b.len() {
        t[b[i] as usize] = true;
        i += 1;
    }
    t
};

#[inline(always)]
pub(crate) fn is_letter(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'@'
}
#[inline(always)]
fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\x0c')
}
#[inline(always)]
pub(crate) fn utf8_len(lead: u8) -> usize {
    [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 3, 4][(lead >> 4) as usize]
}

pub(crate) fn scan<S: Sink>(
    t: &Tables,
    f: &mut SmallStack,
    l: &[u8],
    end: usize,
    sink: S,
) -> (Stop, usize) {
    let mut lx = Lexer {
        t,
        f,
        l,
        end: end.min(l.len()),
        pos: 0,
        mode: M::Text,
        exp: None,
        arg: 0,
        sink,
    };
    (lx.run(), lx.arg)
}

struct Lexer<'a, S> {
    t: &'a Tables,
    f: &'a mut SmallStack,
    l: &'a [u8],
    end: usize,
    pos: usize,
    mode: Mode,
    exp: Option<(u16, u8)>,
    arg: usize,
    sink: S,
}
impl<S: Sink> Lexer<'_, S> {
    fn run(&mut self) -> Stop {
        let keep = |x: &Frame| matches!(x, F::MathEnv(..) | F::Verbatim(..));
        if !self.f.is_empty() && self.l.iter().all(|&b| is_blank(b)) {
            self.f
                .truncate(self.f.iter().rposition(keep).map_or(0, |i| i + 1));
        }
        self.refresh();
        while self.pos < self.end {
            if let M::Verbatim(env, star) = self.mode {
                let k = self.kind();
                let mk = &self.t.env_entries[usize::from(env)].1[usize::from(star)];
                let Some(off) = mk.find(&self.l[self.pos..self.end]) else {
                    self.take_to(self.end, k);
                    return Stop::Verbatim;
                };
                self.take_to(self.pos + off, k);
                let nl = mk.needle().len() - 6;
                for (n, tk) in [(4, K::End), (1, K::Brace), (nl, K::EnvName), (1, K::Brace)] {
                    self.take(n, tk);
                }
                self.close_frame(F::Verbatim(env, star));
                continue;
            }
            if !S::WANTS_TOKENS
                && self.exp.is_none()
                && !matches!(
                    self.f.last(),
                    Some(F::Ensure(_) | F::TextInMath(_) | F::Arg(..))
                )
            {
                let Some(off) = memchr3(b'\\', b'$', b'%', &self.l[self.pos..self.end]) else {
                    self.pos = self.end;
                    break;
                };
                self.pos += off;
            }
            let b = self.l[self.pos];
            if let Some((id, idx)) = self.exp
                && self.expected_arg(id, idx, b)
            {
                continue;
            }
            match b {
                b'%' => {
                    self.take_to(self.end, K::Comment);
                    return Stop::Comment;
                }
                b'\\' => {
                    if let Some(s) = self.backslash() {
                        return s;
                    }
                }
                b'$' => self.dollar(),
                b'{' => {
                    let k = [self.kind(), K::Brace][usize::from(self.mode == M::Text)];
                    if let Some(d) = self.f.last_mut().and_then(Frame::depth_mut) {
                        *d = d.saturating_add(1);
                    }
                    self.take(1, k);
                }
                b'}' | b']' | b')' => self.close_delim(b),
                b',' => {
                    let lst = matches!(self.mode, M::Arg(k) if k.is_list());
                    if lst && matches!(self.f.last(), Some(F::Arg(_, _, _, 0))) {
                        self.arg = self.pos + 1;
                    }
                    self.take(1, self.kind());
                }
                b'&' | b'~' | b'#' | b'^' | b'_' => {
                    let sp = self.mode == M::Text || (self.mode == M::Math && b == b'&');
                    self.take(1, [self.kind(), K::Special][usize::from(sp)]);
                }
                _ => {
                    let mut p = self.pos + 1;
                    while p < self.end && !SPECIAL[self.l[p] as usize] {
                        p += 1;
                    }
                    self.take_to(p, self.kind());
                }
            }
        }
        Stop::Content
    }
    fn refresh(&mut self) {
        let map = |&x: &Frame| match x {
            F::TextInMath(_) => Some(M::Text),
            F::Verbatim(e, s) => Some(M::Verbatim(e, s)),
            F::Arg(s, i, cl, _) => self.t.specs[usize::from(s)].kind(i, cl).map(M::Arg),
            _ => Some(M::Math),
        };
        self.mode = self.f.iter().rev().find_map(map).unwrap_or(M::Text);
    }
    fn push(&mut self, frame: Frame) -> bool {
        let ok = self.f.push(frame);
        if ok {
            self.refresh();
        }
        ok
    }
    fn truncate(&mut self, i: usize) {
        self.f.truncate(i);
        self.exp = None;
        self.refresh();
    }
    fn close_frame(&mut self, tgt: Frame) -> bool {
        let Some(i) = self.f.iter().rposition(|&x| x == tgt) else {
            return false;
        };
        self.truncate(i);
        true
    }
    fn kind(&self) -> K {
        match self.mode {
            M::Text => K::Text,
            M::Math => K::Math,
            M::Arg(k) => k.token_kind(),
            M::Verbatim(e, _) if self.t.env_entries[usize::from(e)].3 => K::Comment,
            M::Verbatim(..) => K::Verbatim,
        }
    }
    fn take(&mut self, n: usize, kind: K) {
        self.take_to(self.pos + n, kind);
    }
    fn take_to(&mut self, to: usize, kind: K) {
        let to = to.min(self.end);
        if to > self.pos {
            self.sink.token(self.pos, to, kind);
            self.pos = to;
        }
    }
    fn skip_while(&mut self, pred: fn(u8) -> bool) {
        let mut p = self.pos;
        while p < self.end && pred(self.l[p]) {
            p += 1;
        }
        self.take_to(p, self.kind());
    }
    fn open_brace_after_blanks(&mut self) -> bool {
        let mut p = self.pos;
        while p < self.end && is_blank(self.l[p]) {
            p += 1;
        }
        if p >= self.end || self.l[p] != b'{' {
            return false;
        }
        self.take_to(p, self.kind());
        self.take(1, K::Brace);
        true
    }
    fn expected_arg(&mut self, id: u16, idx: u8, b: u8) -> bool {
        if matches!(b, b' ' | b'\t' | b'\r') {
            self.take(1, self.kind());
            return true;
        }
        self.exp = None;
        let s = &self.t.specs[usize::from(id)];
        let has = s.arg(idx).is_some();
        let (ok, cl) = match b {
            b'{' => {
                let ok = match s.arg(idx) {
                    Some(ArgKind::Other) => {
                        let r = &s.1.args()[usize::from(idx.saturating_sub(s.2)) + 1..];
                        s.1.3 & 1 != 0 || r.iter().any(|&k| k != ArgKind::Other)
                    }
                    a => a.is_some(),
                };
                (ok, b'}')
            }
            b'[' => (s.1.0.is_some() && (has || idx == s.2), b']'),
            b'(' => (s.1.3 & 2 != 0 && has, b')'),
            _ => return false,
        };
        if !ok || !self.push(F::Arg(id, idx, cl, 0)) {
            return false;
        }
        self.take(1, [K::Bracket, K::Brace][usize::from(cl == b'}')]);
        self.arg = self.pos;
        true
    }
    fn dollar(&mut self) {
        let dbl = self.pos + 1 < self.end && self.l[self.pos + 1] == b'$';
        match self.mode {
            M::Text => {
                let (fr, n) = [(F::Dollar, 1), (F::DoubleDollar, 2)][usize::from(dbl)];
                let ok = self.push(fr);
                self.take(n, [K::Text, K::MathDelim][usize::from(ok)]);
            }
            M::Math => {
                let i = self
                    .f
                    .iter()
                    .rposition(|x| !matches!(x, F::Arg(..)))
                    .unwrap_or(0);
                let n = match self.f.get(i) {
                    Some(F::Dollar) => 1,
                    Some(F::DoubleDollar) if dbl => 2,
                    _ => return self.take(1, K::Math),
                };
                self.take(n, K::MathDelim);
                self.truncate(i);
            }
            _ => self.take(1, self.kind()),
        }
    }
    fn close_delim(&mut self, b: u8) {
        let k = [self.kind(), K::Brace][usize::from(b == b'}' && self.mode == M::Text)];
        if b == b'}'
            && let Some(d) = self.f.last_mut().and_then(Frame::depth_mut)
            && *d > 0
        {
            *d -= 1;
            return self.take(1, k);
        }
        match self.f.last().copied() {
            Some(F::TextInMath(_) | F::Ensure(_)) if b == b'}' => {
                self.take(1, K::Brace);
                self.truncate(self.f.len() - 1);
            }
            Some(F::Arg(sp, idx, cl, 0)) if cl == b => {
                self.take(1, [K::Bracket, K::Brace][usize::from(b == b'}')]);
                self.truncate(self.f.len() - 1);
                let nx = idx.saturating_add(u8::from(b == b'}'));
                self.exp = self.t.specs[usize::from(sp)]
                    .arg(nx)
                    .is_some()
                    .then_some((sp, nx));
            }
            _ => self.take(1, k),
        }
    }
    fn backslash(&mut self) -> Option<Stop> {
        let start = self.pos;
        let Some(&c) = self.l.get(start + 1).filter(|_| start + 1 < self.end) else {
            self.take(
                1,
                [K::Command, K::MathCommand][usize::from(self.mode == M::Math)],
            );
            return Some(Stop::CommandName(start));
        };
        if !is_letter(c) {
            if !S::WANTS_TOKENS && !matches!(c, b'(' | b'[' | b')' | b']') {
                self.pos = (start + 1 + utf8_len(c)).min(self.end);
                return None;
            }
            let fr = [F::Bracket, F::Paren][usize::from(matches!(c, b'(' | b')'))];
            let delim = match c {
                b'(' | b'[' if self.mode == M::Text => self.push(fr),
                b')' | b']' => self.close_frame(fr),
                _ => false,
            };
            let esc = b"$%&#_{}~^".contains(&c);
            let kind = match self.mode {
                _ if delim => K::MathDelim,
                M::Math => K::MathCommand,
                M::Text if esc => K::Special,
                M::Arg(_) if esc => self.kind(),
                _ => K::Command,
            };
            self.take((1 + utf8_len(c)).min(self.end - self.pos), kind);
            return None;
        }
        let mut e = start + 2;
        while e < self.end && is_letter(self.l[e]) {
            e += 1;
        }
        let CmdInfo(spec, act, fl) = self.t.cmd(&self.l[start + 1..e]);
        if !S::WANTS_TOKENS && e < self.end && act == 0 && spec.is_none() && (fl & 2) == 0 {
            self.pos = e;
            return None;
        }
        let kind = match (act, self.mode) {
            (1, _) => K::Begin,
            (2, _) => K::End,
            (_, M::Math) => K::MathCommand,
            _ if fl & 1 != 0 => K::Sectioning,
            _ => K::Command,
        };
        if e >= self.end {
            self.take_to(e, kind);
            return Some(Stop::CommandName(start));
        }
        e += usize::from(fl & 4 != 0 && self.l[e] == b'*');
        self.take_to(e, kind);
        match act {
            1 | 2 => return self.begin_end(act == 2),
            _ if matches!(self.mode, M::Arg(_)) => return None,
            a if a >= 4 => return self.inline_verbatim(a),
            _ => {}
        }
        let grp = match self.mode {
            M::Text if act == 3 => Some(F::Ensure(0)),
            M::Math if fl & 2 != 0 => Some(F::TextInMath(0)),
            _ => None,
        };
        if let Some(fr) = grp
            && self.f.len() < MAX_FRAMES
            && self.open_brace_after_blanks()
        {
            self.push(fr);
        } else if let Some(sp) = spec
            && !(self.mode == M::Math && self.t.specs[usize::from(sp)].1.3 & 4 != 0)
        {
            self.exp = Some((sp, 0));
        }
        None
    }
    fn begin_end(&mut self, end: bool) -> Option<Stop> {
        if !self.open_brace_after_blanks() {
            return None;
        }
        let ns = self.pos;
        let Some(len) = memchr(b'}', &self.l[ns..self.end]) else {
            self.take_to(self.end, K::EnvName);
            return Some(Stop::EnvName(end, ns));
        };
        self.take(len, K::EnvName);
        self.take(1, K::Brace);
        let (kind, star) = self.t.env(&self.l[ns..ns + len]);
        if end {
            if let EnvKind::Math(e) = kind {
                self.close_frame(F::MathEnv(e, star));
            }
        } else if !matches!(self.mode, M::Arg(_)) {
            match kind {
                EnvKind::Math(e) => _ = self.push(F::MathEnv(e, star)),
                EnvKind::Spec(sp) => self.exp = Some((sp, 1)),
                EnvKind::Verbatim(e) => {
                    let mut stop = None;
                    while self.pos < self.end
                        && matches!(self.l[self.pos], b'[' | b'{')
                        && stop.is_none()
                    {
                        if !self.key_group(self.l[self.pos]) {
                            stop = Some(Stop::Verbatim);
                        }
                    }
                    self.push(F::Verbatim(e, star));
                    return stop;
                }
            }
        }
        None
    }
    fn key_group(&mut self, open: u8) -> bool {
        let (cl, dk) = [(b'}', K::Brace), (b']', K::Bracket)][usize::from(open == b'[')];
        self.take(1, dk);
        let Some(len) = memchr(cl, &self.l[self.pos..self.end]) else {
            self.take_to(self.end, K::KeyArg);
            return false;
        };
        self.take(len, K::KeyArg);
        self.take(1, dk);
        true
    }
    fn inline_verbatim(&mut self, a: u8) -> Option<Stop> {
        let peek = |lx: &Self| (lx.pos < lx.end).then(|| lx.l[lx.pos]);
        if matches!(a, 4 | 5) {
            self.skip_while(|b| b == b' ');
        }
        if matches!(a, 5 | 6) && peek(self) == Some(b'[') && !self.key_group(b'[') {
            return Some(Stop::Verbatim);
        }
        if a >= 5 {
            self.skip_while(if a == 5 { |b| b == b' ' } else { is_blank });
        }
        if a == 6 {
            if peek(self) != Some(b'{') {
                return None;
            } else if !self.key_group(b'{') {
                return Some(Stop::Verbatim);
            }
        }
        let c = peek(self)?;
        if c == b'{' && a != 4 {
            self.take(1, K::Brace);
            let (mut d, mut p) = (0u32, self.pos);
            while let Some(o) = memchr2(b'{', b'}', &self.l[p..self.end]) {
                p += o;
                match (self.l[p], d) {
                    (b'{', _) => d += 1,
                    (_, 0) => break,
                    _ => d -= 1,
                }
                p += 1;
            }
            let ok = p < self.end && self.l[p] == b'}';
            self.take_to(if ok { p } else { self.end }, K::Verbatim);
            if ok {
                self.take(1, K::Brace);
            }
            return (!ok).then_some(Stop::Verbatim);
        }
        if a == 8 || (a == 4 && (c.is_ascii_alphabetic() || c == b'\t')) {
            return None;
        }
        let n = utf8_len(c).min(self.end - self.pos);
        let from = self.pos + n;
        let hit = memchr::memmem::find(&self.l[from..self.end], &self.l[self.pos..from]);
        self.take_to(hit.map_or(self.end, |k| from + k + n), K::Verbatim);
        hit.is_none().then_some(Stop::Verbatim)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::{Collect, Discard};
    #[test]
    fn frames_bloom_and_quick_scan() {
        let t = Tables::new(&ScanConfig::default());
        let after = |lines: &[&str]| {
            let mut f = SmallStack::new();
            for l in lines {
                scan(&t, &mut f, l.as_bytes(), l.len(), Discard);
            }
            f
        };
        assert_eq!(
            (
                &*after(&["a $x"]),
                &*after(&["a $x$ b"]),
                &*after(&["\\[ x", ""])
            ),
            (&[F::Dollar][..], &[][..], &[][..])
        );
        assert_eq!(
            (
                after(&["\\[ \\text{if $x"]).len(),
                after(&[&"$\\text{".repeat(40)]).len()
            ),
            (3, MAX_FRAMES)
        );
        assert!(matches!(
            &*after(&["\\begin{align*}"]),
            [F::MathEnv(_, true)]
        ));
        assert!(matches!(&*after(&["\\cite{a,"]), [F::Arg(_, _, b'}', _)]));
        assert!(t.cmds.keys().all(|n| {
            let (w1, m1, w2, m2) = bloom_bits(n);
            t.bloom[w1] & m1 != 0 && t.bloom[w2] & m2 != 0
        }));
        assert!(t.cmd(b"begin").1 == 1 && t.cmd(b"text").2 & 2 != 0 && t.cmd(b"alpha").0.is_none());
        let (mut q, mut full) = (SmallStack::new(), SmallStack::new());
        for line in [
            "a $b$ {c} \\cite{x,",
            " y} \\[ \\text{ $z$ } \\] % c",
            "\\begin{verbatim} $ ",
            "\\end{verbatim} \\(a\\) \\verb|$|",
        ] {
            let mut out = Vec::new();
            scan(&t, &mut q, line.as_bytes(), line.len(), Discard);
            scan(
                &t,
                &mut full,
                line.as_bytes(),
                line.len(),
                Collect::new(&mut out),
            );
            assert_eq!(&*q, &*full);
        }
    }
    const PIECES_STR: &str = "$ $$ \\( \\) \\[ \\] { } [ ] ( ) , % \\% \\$ \\ \\\\ x é & \
        \\text{ \\ensuremath{ \\begin{equation} \\end{equation} \\begin{verbatim} \\end{verbatim} \
        \\begin{comment} \\end{comment} \\begin{lstlisting}[ \\begin{theorem} \\begin{tabularx}{ \
        \\verb| | \\lstinline{ \\url{ \\href{ \\cite \\cite{ \\cites( \\cref{ \\label{ \
        \\usepackage[ \\crefrange{ \\textcolor{ \\item";
    proptest::proptest! {
        #[test]
        fn quick_scan_matches_token_scan(lines in proptest::collection::vec(proptest::collection::vec(0usize..47, 0..14), 1..8)) {
            let mut pieces: Vec<&str> = PIECES_STR.split(' ').collect();
            pieces.push(" ");
            let (t, mut q, mut full) = (Tables::new(&ScanConfig::default()), SmallStack::new(), SmallStack::new());
            for idxs in &lines {
                let (line, mut out): (String, _) = (idxs.iter().map(|&i| pieces[i]).collect(), Vec::new());
                scan(&t, &mut q, line.as_bytes(), line.len(), Discard);
                scan(&t, &mut full, line.as_bytes(), line.len(), Collect::new(&mut out));
                proptest::prop_assert_eq!(&*q, &*full, "after {:?}", line);
                proptest::prop_assert_eq!(out.iter().map(|tok| tok.end - tok.start).sum::<u32>() as usize, line.len());
            }
        }
    }
}
