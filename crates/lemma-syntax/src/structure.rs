//! Single-pass per-file LaTeX structure indexer.
pub(crate) mod args;
mod commands;

use crate::lex::{FxBuild, is_letter, utf8_len};
use crate::{Magic, parse_magic};
use args::{
    GroupCache, LineCounter, at, clean, clean_title, control_sequence, group, line_end,
    skip_blanks, skip_space, split_list, star, strip_outer_braces,
};
use commands::{Cmd, is_default_theorem, is_primitive_conditional, is_verbatim_env};
use memchr::{memchr, memchr2, memmem};
use std::collections::{HashMap, HashSet};
use std::{borrow::Cow, ops::Range, rc::Rc};

type FxMap<K, V> = HashMap<K, V, FxBuild>;
type FxSet<T> = HashSet<T, FxBuild>;
type ArgSpec = (u8, u8, Option<String>);
type Span = Range<usize>;
type IfProfile = (usize, usize, FxMap<usize, (usize, bool)>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineItem {
    pub level: u8,
    pub title: String,
    pub line: u32,
    pub starred: bool,
    pub env: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label {
    pub name: String,
    pub line: u32,
    pub env: Option<String>,
    pub title: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub cmd: String,
    pub names: Vec<String>,
    pub line: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Citation {
    pub cmd: String,
    pub keys: Vec<String>,
    pub line: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvPair {
    pub name: String,
    pub begin_line: u32,
    pub end_line: Option<u32>,
    pub caption: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncludeKind {
    Input,
    Include,
    Subfile,
    Import,
    Graphics,
    Bibliography,
    BibResource,
    Package,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Include {
    pub kind: IncludeKind,
    pub target: String,
    pub line: u32,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MacroDef {
    pub name: String,
    pub nargs: u8,
    pub body: Option<String>,
    pub line: u32,
    pub is_env: bool,
    pub is_theorem: bool,
    pub is_math_operator: bool,
    pub optional_args: u8,
    pub optional_default: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileIndex {
    pub outline: Vec<OutlineItem>,
    pub labels: Vec<Label>,
    pub refs: Vec<Reference>,
    pub cites: Vec<Citation>,
    pub envs: Vec<EnvPair>,
    pub includes: Vec<Include>,
    pub macros: Vec<MacroDef>,
    pub packages: Vec<String>,
    pub magic: Magic,
    pub has_documentclass: bool,
    pub has_begin_document: bool,
}

pub fn index_file(text: &str) -> FileIndex {
    index_file_with_theorems(text, &[])
}
pub fn index_file_with_theorems(s: &str, theorems: &[String]) -> FileIndex {
    let (b, limit, theorems) = (s.as_bytes(), s.len(), theorems.iter().cloned().collect());
    let (lines, mut i) = (LineCounter::new(b), 0);
    let mut idx = Indexer {
        s,
        b,
        lines,
        theorems,
        limit,
        ..Default::default()
    };
    while i < idx.limit {
        let Some(off) = memchr2(b'\\', b'%', &b[i..idx.limit]) else {
            break;
        };
        let p = i + off;
        if b[p] == b'%' {
            i = line_end(b, p);
            continue;
        }
        let next = p + 1;
        if next >= b.len() {
            break;
        }
        let c = b[next];
        if !is_letter(c) {
            i = (next + utf8_len(c)).min(b.len());
            continue;
        }
        let mut after = next + 1;
        while after < b.len() && is_letter(b[after]) {
            after += 1;
        }
        let name = &s[next..after];
        i = match commands::lookup(name) {
            Some(cmd) => idx.command(cmd, name, p, after).unwrap_or(after).max(after),
            None => {
                if c == b'f' && name == "fi" {
                    idx.if_depth = idx.if_depth.saturating_sub(1);
                } else if c == b'i' && idx.is_cond(name) {
                    idx.if_depth += 1;
                }
                after
            }
        };
    }
    idx.out.magic = parse_magic(s);
    idx.out
}

#[derive(Default)]
struct Indexer<'a> {
    s: &'a str,
    b: &'a [u8],
    lines: LineCounter<'a>,
    groups: GroupCache,
    out: FileIndex,
    stack: Vec<(usize, Option<Rc<str>>)>,
    title: Option<Rc<str>>,
    theorems: FxSet<String>,
    plain_envs: FxSet<String>,
    conditionals: FxSet<String>,
    if_depth: u32,
    limit: usize,
    open_names: FxMap<String, usize>,
    verbatim_unclosed: FxMap<String, usize>,
    if_profile: Option<IfProfile>,
}

impl<'a> Indexer<'a> {
    fn is_cond(&self, n: &str) -> bool {
        n.starts_with("if") && (is_primitive_conditional(n) || self.conditionals.contains(n))
    }
    fn ln(&mut self, pos: usize) -> u32 {
        self.lines.line_at(pos)
    }
    fn clean(&self, r: Span) -> Cow<'a, str> {
        clean(&self.s[r])
    }
    fn g(&mut self, i: usize, open: u8, long: bool) -> Option<(Span, usize)> {
        let j = skip_space(self.b, i);
        (at(self.b, j) == open)
            .then(|| self.groups.scan(self.b, j, long, false))
            .flatten()
    }
    fn skip_opt(&mut self, mut i: usize, max: usize) -> usize {
        for _ in 0..max {
            i = self.g(i, b'[', false).map_or(i, |(_, e)| e);
        }
        i
    }
    fn opt_brace(&mut self, i: usize, max: usize) -> Option<(Span, usize)> {
        let j = self.skip_opt(i, max);
        self.g(j, b'{', false)
    }
    fn def_name(&mut self, i: usize) -> Option<(&'a str, usize)> {
        let j = skip_space(self.b, i);
        match at(self.b, j) {
            b'\\' => control_sequence(self.b, j).map(|(n, e)| (&self.s[n], e)),
            b'{' => {
                let (c, end) = self.groups.scan(self.b, j, false, false)?;
                let (n, a) = control_sequence(self.b, skip_space(self.b, c.start))?;
                (skip_space(self.b, a) >= c.end).then(|| (&self.s[n], end))
            }
            _ => None,
        }
    }
    fn arg_count(&mut self, i: usize) -> Option<(u8, usize)> {
        let (c, e) = self.g(i, b'[', false)?;
        Some((self.s[c].trim().parse::<u8>().ok()?.min(9), e))
    }
    fn push_m(&mut self, s: usize, n: &str, sp: ArgSpec, body: Option<String>, fl: u8) {
        let mut m = MacroDef::default();
        (m.name, m.nargs, m.body, m.line) = (n.into(), sp.0, body, self.ln(s));
        (m.is_env, m.is_theorem, m.is_math_operator) = (fl & 1 != 0, fl & 2 != 0, fl & 4 != 0);
        (m.optional_args, m.optional_default) = (sp.1, sp.2);
        self.out.macros.push(m);
    }
    fn outline(&mut self, level: u8, title: String, line: u32, starred: bool, env: Option<String>) {
        self.out.outline.push(OutlineItem {
            level,
            title,
            line,
            starred,
            env,
        });
    }
    fn push_env(&mut self, name: String, begin_line: u32, end_line: Option<u32>) -> usize {
        let idx = self.out.envs.len();
        self.out.envs.push(EnvPair {
            name,
            begin_line,
            end_line,
            caption: None,
        });
        idx
    }
    fn push_inc(&mut self, start: usize, kind: IncludeKind, target: String) {
        if !target.is_empty() {
            let line = self.ln(start);
            self.out.includes.push(Include { kind, target, line });
        }
    }
    fn add_thm(&mut self, start: usize, name: String, title: Option<String>) {
        self.plain_envs.remove(&name);
        self.theorems.insert(name.clone());
        self.push_m(start, &name, (0, 0, None), title, 3);
    }

    fn command(&mut self, cmd: Cmd, name: &str, start: usize, after: usize) -> Option<usize> {
        use Cmd::*;
        match cmd {
            Section(level, unnum) => {
                let (st, j) = star(self.b, after);
                let (c, _) = self.opt_brace(j, 1)?;
                let (title, line) = (clean_title(&self.s[c.clone()]), self.ln(start));
                self.title = Some(Rc::from(title.as_str()));
                self.outline(level, title, line, st || unnum, None);
                Some(c.start)
            }
            Label => {
                let (c, end) = self.opt_brace(after, 1)?;
                let n = self.clean(c);
                if !n.is_empty() {
                    let (line, title) = (self.ln(start), self.title.as_deref().map(str::to_owned));
                    let env = self.stack.iter().rev().find_map(|&(e, _)| {
                        (&self.out.envs[e].name != "document")
                            .then(|| self.out.envs[e].name.clone())
                    });
                    self.out.labels.push(self::Label {
                        name: n.into_owned(),
                        line,
                        env,
                        title,
                    });
                }
                Some(end)
            }
            RefCite(form) => Some(self.ref_or_cite(name, start, after, form)),
            Begin => self.begin(start, after),
            End => self.end(start, after),
            Inc(kind, list, opts) => self.include(start, after, kind, list, opts),
            Import => {
                let (d, e) = self.g(star(self.b, after).1, b'{', false)?;
                let (f, end) = self.g(e, b'{', false)?;
                let (dir, file) = (self.clean(d), self.clean(f));
                let sep = ["/", ""][usize::from(dir.is_empty() || dir.ends_with('/'))];
                self.push_inc(start, IncludeKind::Import, format!("{dir}{sep}{file}"));
                Some(end)
            }
            DocumentClass => {
                self.out.has_documentclass = true;
                Some(after)
            }
            NewItem(x, env) => self.def_item(start, after, x, env),
            Def => self.def(start, after),
            Let => self.let_(start, after),
            MathOperator => {
                let (n, j) = self.def_name(star(self.b, after).1)?;
                let (body, end) = self
                    .g(j, b'{', false)
                    .map_or((None, j), |(c, e)| (Some(self.clean(c).into_owned()), e));
                self.push_m(start, n, (0, 0, None), body, 4);
                Some(end)
            }
            PairedDelimiter => self.paired_delimiter(name, start, after),
            NewTheorem => self.new_theorem(start, after),
            DeclareTheorem => self.declare_theorem(start, after),
            NewIf => {
                let (n, e) = control_sequence(self.b, skip_space(self.b, after))?;
                if self.s[n.clone()].starts_with("if") {
                    self.conditionals.insert(self.s[n].to_owned());
                }
                Some(e)
            }
            Caption => self.caption(after),
            Verb(v) => self.verb(after, v),
            IfFalse => {
                let (r, e) = self.skip_if_false(after);
                self.if_depth += u32::from(e);
                Some(r)
            }
            EndInput => {
                if self.if_depth == 0 {
                    self.limit = line_end(self.b, after);
                }
                Some(after)
            }
        }
    }

    fn include(&mut self, s: usize, a: usize, k: IncludeKind, list: bool, o: u8) -> Option<usize> {
        use IncludeKind as I;
        let j = [a, star(self.b, a).1][usize::from(k == I::Graphics)];
        if let Some((c, end)) = self.opt_brace(j, usize::from(o)) {
            if list {
                for item in split_list(&self.s[c]) {
                    if k == I::Package && !self.out.packages.contains(&item) {
                        self.out.packages.push(item.clone());
                    }
                    self.push_inc(s, k, item);
                }
            } else {
                let r = self.clean(c);
                let t = r.strip_prefix('"').and_then(|x| x.strip_suffix('"'));
                self.push_inc(s, k, t.unwrap_or(&r).to_owned());
            }
            return Some(end);
        }
        let j = skip_blanks(self.b, a);
        if k != I::Input || o != 0 || j == a {
            return None;
        }
        let mut e = j;
        while e < self.b.len() && !b" \t\r\n{}%\\".contains(&self.b[e]) {
            e += 1;
        }
        self.push_inc(s, k, self.s[j..e].to_owned());
        Some(e)
    }
    fn verb(&mut self, after: usize, v: u8) -> Option<usize> {
        let j = match v {
            0 => {
                let mut k = after + usize::from(at(self.b, after) == b'*');
                while at(self.b, k) == b' ' {
                    k += 1;
                }
                return skip_delimited(self.b, k);
            }
            1 => skip_blanks(self.b, after),
            2 => skip_blanks(self.b, self.skip_opt(after, 1)),
            3 => skip_blanks(self.b, self.opt_brace(after, 1)?.1),
            _ => skip_space(self.b, self.skip_opt(after, 1)),
        };
        if at(self.b, j) == b'{' {
            self.groups.scan(self.b, j, false, true).map(|(_, e)| e)
        } else {
            (v < 4).then(|| skip_delimited(self.b, j)).flatten()
        }
    }
    fn ref_or_cite(&mut self, name: &str, start: usize, after: usize, form: u8) -> usize {
        let (st, mut j) = star(self.b, after);
        let (mut items, mut end) = (Vec::new(), after);
        if form == 3 {
            if let Some((c, e)) = self.g(j, b'[', false) {
                items.push(self.clean(c).into_owned());
                end = e;
            }
        } else {
            for _ in 0..2 * usize::from(form == 5) {
                j = self.g(j, b'(', false).map_or(j, |(_, e)| e);
            }
            for k in 0..[1, 1, 2, 0, 1, usize::MAX][form as usize] {
                let Some((c, e)) =
                    self.opt_brace(j, [usize::from(k == 0), 2][usize::from(form >= 4)])
                else {
                    break;
                };
                if matches!(form, 1 | 4 | 5) {
                    items.extend(split_list(&self.s[c]));
                } else {
                    items.push(self.clean(c).into_owned());
                }
                (j, end) = (e, e);
            }
        }
        items.retain(|s| !s.is_empty() && (form < 4 || s != "*"));
        if !items.is_empty() {
            let (line, cmd) = (
                self.ln(start),
                if st { format!("{name}*") } else { name.into() },
            );
            if form < 4 {
                self.out.refs.push(Reference {
                    cmd,
                    names: items,
                    line,
                });
            } else {
                self.out.cites.push(Citation {
                    cmd,
                    keys: items,
                    line,
                });
            }
        }
        end
    }
    fn caption(&mut self, after: usize) -> Option<usize> {
        let j = star(self.b, after).1;
        let sh = self.g(j, b'[', false);
        let (c, _) = self.g(sh.as_ref().map_or(j, |(_, e)| *e), b'{', false)?;
        let title = clean_title(&self.s[c.clone()]);
        let mut cap = sh.map(|(r, _)| clean_title(&self.s[r])).unwrap_or_default();
        if !title.is_empty() {
            self.title = Some(Rc::from(title.as_str()));
        }
        if cap.is_empty() {
            cap = title;
        }
        if !cap.is_empty() {
            for &(idx, _) in self.stack.iter().rev() {
                let env = &mut self.out.envs[idx];
                if env.caption.is_some() || env.name == "document" {
                    break;
                }
                env.caption = Some(cap.clone());
                if env.name.starts_with("sub") {
                    break;
                }
            }
        }
        Some(c.start)
    }
    fn begin(&mut self, start: usize, after: usize) -> Option<usize> {
        let (c, end) = self.g(after, b'{', false)?;
        let name = self.clean(c);
        if name.is_empty() {
            return Some(end);
        }
        let line = self.ln(start);
        self.out.has_begin_document |= name == "document";
        if is_verbatim_env(&name)
            && !self
                .verbatim_unclosed
                .get(name.as_ref())
                .is_some_and(|&f| end >= f)
        {
            let needle = format!("\\end{{{name}}}");
            if let Some(off) = memmem::find(&self.b[end..], needle.as_bytes()) {
                let end_line = Some(self.ln(end + off));
                self.push_env(name.into_owned(), line, end_line);
                return Some(end + off + needle.len());
            }
            self.verbatim_unclosed.insert(name.as_ref().to_owned(), end);
        }
        let has = |s: &FxSet<String>| {
            !s.is_empty()
                && (s.contains(name.as_ref())
                    || name.strip_suffix('*').is_some_and(|b| s.contains(b)))
        };
        let thm = !has(&self.plain_envs) && (has(&self.theorems) || is_default_theorem(&name));
        if let Some(n) = self.open_names.get_mut(name.as_ref()) {
            *n += 1;
        } else {
            self.open_names.insert(name.as_ref().to_owned(), 1);
        }
        let env_idx = self.push_env(name.into_owned(), line, None);
        self.stack.push((env_idx, self.title.clone()));
        if !thm {
            return Some(end);
        }
        let (title, resume) = self
            .g(end, b'[', false)
            .map_or((String::new(), end), |(r, _)| {
                (clean_title(&self.s[r.clone()]), r.start)
            });
        self.title = (!title.is_empty()).then(|| Rc::from(title.as_str()));
        let env = self.out.envs[env_idx].name.clone();
        self.outline(7, title, line, env.ends_with('*'), Some(env));
        Some(resume)
    }
    fn end(&mut self, start: usize, after: usize) -> Option<usize> {
        let (c, end) = self.g(after, b'{', false)?;
        let (name, line) = (self.clean(c), self.ln(start));
        if self.open_names.get(name.as_ref()).is_some_and(|&n| n > 0)
            && let Some(k) = self
                .stack
                .iter()
                .rposition(|&(e, _)| self.out.envs[e].name == *name)
        {
            self.out.envs[self.stack[k].0].end_line = Some(line);
            self.title = self.stack[k].1.take();
            for (e, _) in self.stack.drain(k..) {
                if let Some(n) = self.open_names.get_mut(&self.out.envs[e].name) {
                    *n = n.saturating_sub(1);
                }
            }
        }
        if name == "document" {
            self.limit = end;
        }
        Some(end)
    }
    fn def_item(&mut self, s: usize, a: usize, xparse: bool, is_env: bool) -> Option<usize> {
        let j = [star(self.b, a).1, a][usize::from(xparse && !is_env)];
        let (name, mut j) = if is_env {
            let (nr, e) = self.g(j, b'{', false)?;
            (self.clean(nr).into_owned(), e)
        } else {
            let (n, e) = self.def_name(j)?;
            (n.to_owned(), e)
        };
        let mut spec = (0, 0, None);
        if xparse {
            let Some((sp, e)) = self.g(j, b'{', false) else {
                return is_env.then_some(j);
            };
            (spec, j) = (xparse_args(&self.s[sp]), e);
        } else if let Some((n, e)) = self.arg_count(j) {
            (spec.0, j) = (n, e);
            if let Some((r, e)) = self.g(j, b'[', false) {
                if n > 0 {
                    (spec.1, spec.2) = (1, Some(self.clean(r).into_owned()));
                }
                j = e;
            }
        }
        let body = self.g(j, b'{', true).map(|(r, e)| {
            j = is_env
                .then(|| self.g(e, b'{', true))
                .flatten()
                .map_or(e, |(_, e2)| e2);
            self.clean(r).into_owned()
        });
        if is_env && !name.is_empty() {
            self.theorems.remove(&name);
            self.plain_envs.insert(name.clone());
        }
        if !is_env || !name.is_empty() {
            self.push_m(s, &name, spec, body, u8::from(is_env));
        }
        Some(j)
    }
    fn def(&mut self, start: usize, after: usize) -> Option<usize> {
        let (nr, mut k) = control_sequence(self.b, skip_space(self.b, after))?;
        let name = Some(&self.s[nr]).filter(|&n| n != "csname")?;
        let (lim, mut nargs) = ((k + 256).min(self.b.len()), 0u8);
        while k < lim && self.b[k] != b'{' {
            match self.b[k] {
                b'#' => {
                    let d = at(self.b, k + 1);
                    nargs = nargs.max(if d.is_ascii_digit() { d - b'0' } else { 0 });
                    k += 2;
                }
                b'\\' => k = control_sequence(self.b, k).map_or(k + 1, |(_, e)| e),
                b'%' => k = line_end(self.b, k) + 1,
                _ => k += 1,
            }
        }
        let (body, end) = (at(self.b, k) == b'{')
            .then(|| self.groups.scan(self.b, k, true, false))
            .flatten()?;
        self.push_m(
            start,
            name,
            (nargs, 0, None),
            Some(self.clean(body).into_owned()),
            0,
        );
        Some(end)
    }
    fn let_(&mut self, start: usize, after: usize) -> Option<usize> {
        let (name, k) = self.def_name(after)?;
        let mut k = skip_blanks(self.b, k);
        if at(self.b, k) == b'=' {
            k = skip_blanks(self.b, k + 1);
        }
        let (target, end) = match at(self.b, k) {
            b'\\' => control_sequence(self.b, k).map(|(_, e)| (self.s[k..e].to_owned(), e))?,
            b'{' => self
                .groups
                .scan(self.b, k, false, false)
                .map(|(c, e)| (self.clean(c).into_owned(), e))?,
            0 | b' ' | b'\t' | b'\r' | b'\n' => return None,
            _ => self.s[k..]
                .chars()
                .next()
                .map(|c| (c.to_string(), k + c.len_utf8()))?,
        };
        self.push_m(start, name, (0, 0, None), Some(target), 0);
        Some(end)
    }
    fn paired_delimiter(&mut self, cmd: &str, start: usize, after: usize) -> Option<usize> {
        let (name, j) = self.def_name(after)?;
        let (nargs, mut j) = self.arg_count(j).unwrap_or((1, j));
        let (mut p, n) = (Vec::with_capacity(3), 2 + usize::from(cmd.ends_with('X')));
        while p.len() < n
            && let Some((c, e)) = self.g(j, b'{', false)
        {
            p.push(self.clean(c).into_owned());
            j = e;
        }
        let body = match p.as_slice() {
            [l, r] => Some(format!("{l}#1{r}")),
            [l, r, m] => Some(format!("{l}{m}{r}")),
            _ => None,
        };
        self.push_m(start, name, (nargs, 0, None), body, 0);
        Some(j)
    }
    fn new_theorem(&mut self, start: usize, after: usize) -> Option<usize> {
        let (nr, j) = self.g(star(self.b, after).1, b'{', false)?;
        let (name, mut j) = (self.clean(nr).into_owned(), self.skip_opt(j, 1));
        let title = self.g(j, b'{', false).map(|(c, e)| {
            j = self.skip_opt(e, 1);
            self.clean(c).into_owned()
        });
        if !name.is_empty() {
            self.add_thm(start, name, title);
        }
        Some(j)
    }
    fn declare_theorem(&mut self, start: usize, after: usize) -> Option<usize> {
        let (mut opts, mut j) = (String::new(), after);
        if let Some((c, e)) = self.g(j, b'[', false) {
            opts.push_str(&self.s[c]);
            j = e;
        }
        let (names, mut end) = self.g(j, b'{', false)?;
        if let Some((c, e)) = self.g(end, b'[', false) {
            opts.push(',');
            opts.push_str(&self.s[c]);
            end = e;
        }
        let title = split_list(&opts).into_iter().find_map(|item| {
            let (k, v) = item.split_once('=')?;
            matches!(k.trim(), "name" | "title").then(|| strip_outer_braces(v.trim()).to_owned())
        });
        for name in split_list(&self.s[names]) {
            self.add_thm(start, name, title.clone());
        }
        Some(end)
    }
    fn skip_if_false(&mut self, after: usize) -> (usize, bool) {
        if let Some((from, conds, ans)) = &self.if_profile
            && after >= *from
            && *conds == self.conditionals.len()
            && let Some(&a) = ans.get(&after)
        {
            return a;
        }
        let (mut open, mut rec, mut i) = (Vec::<(usize, bool)>::new(), Vec::new(), after);
        while let Some(off) = memchr2(b'\\', b'%', &self.b[i..]) {
            let p = i + off;
            if self.b[p] == b'%' {
                i = line_end(self.b, p);
                continue;
            }
            let Some((nr, e)) = control_sequence(self.b, p) else {
                break;
            };
            match (&self.s[nr], open.last_mut()) {
                ("fi", None) => return (e, false),
                ("fi", Some(_)) => {
                    if let Some((at, false)) = open.pop() {
                        rec.push((at, (e, false)));
                    }
                }
                ("else", None) => return (e, true),
                ("else", Some((at, d @ false))) => {
                    *d = true;
                    rec.push((*at, (e, true)));
                }
                (n, _) if self.is_cond(n) => open.push((e, false)),
                _ => {}
            }
            i = e;
        }
        let tail = open
            .into_iter()
            .filter(|x| !x.1)
            .map(|(a, _)| (a, (a, false)));
        let ans = rec.into_iter().chain(tail).collect();
        self.if_profile = Some((after, self.conditionals.len(), ans));
        (after, false)
    }
}

fn skip_delimited(b: &[u8], i: usize) -> Option<usize> {
    let d = at(b, i);
    if d == 0 || !d.is_ascii() || d.is_ascii_alphabetic() || d.is_ascii_whitespace() {
        return None;
    }
    let eol = line_end(b, i + 1);
    Some(memchr(d, &b[i + 1..eol]).map_or(eol, |o| i + 2 + o))
}
fn xparse_args(spec: &str) -> ArgSpec {
    let (b, mut n, mut opt, mut def, mut i) = (spec.as_bytes(), 0usize, 0usize, None, 0);
    let tok = |k: usize| match at(b, k) {
        b'\\' => control_sequence(b, k).map_or(k + 1, |(_, e)| e),
        b'{' => group(b, k, true).map_or(b.len(), |(_, e)| e),
        c => (k + utf8_len(c)).min(b.len()),
    };
    while i < b.len() {
        let (c, first) = (b[i], n == 0);
        i += 1;
        let (add, is_o, skips) = match c {
            b'm' | b'v' | b'b' | b'l' => (1, 0, 0),
            b's' | b'o' => {
                if first && c == b'o' {
                    def = Some(String::new());
                }
                (1, 1, 0)
            }
            b'O' => {
                let k = skip_space(b, i);
                i = tok(k);
                if first {
                    let g = group(b, k, true).filter(|_| b[k] == b'{');
                    def = Some(clean(g.map_or(&spec[k..i], |(r, _)| &spec[r])).into_owned());
                }
                (1, 1, 0)
            }
            b't' | b'u' | b'>' | b'r' | b'd' | b'R' | b'D' => {
                let k = b"tu>rdRD".iter().position(|&x| x == c).unwrap();
                let v = [111usize, 101, 1, 102, 112, 103, 113][k];
                (v / 100, v / 10 % 10, v % 10)
            }
            b'e' | b'E' => {
                let k = skip_space(b, i);
                let (cnt, e) = match group(b, k, true).filter(|_| b[k] == b'{') {
                    Some((r, e)) => {
                        let (mut p, mut cnt) = (r.start, 0);
                        while p < r.end {
                            cnt += usize::from(!at(b, p).is_ascii_whitespace());
                            p = tok(p);
                        }
                        (cnt, e)
                    }
                    None => (1, tok(k)),
                };
                i = e;
                (cnt, cnt, usize::from(c == b'E'))
            }
            _ => continue,
        };
        (n, opt) = (n + add, opt + is_o);
        if skips > 0 {
            i = skip_space(b, i);
            for _ in 0..skips {
                i = tok(i);
            }
        }
    }
    let total = n.min(9) as u8;
    (total, (opt.min(9) as u8).min(total), def)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn xparse_delims_and_cleveref() {
        for (spec, exp) in [
            ("m", (1, 0, None)),
            ("s o m", (3, 2, None)),
            ("o m", (2, 1, Some(String::new()))),
            ("O{default} m", (2, 1, Some("default".into()))),
            ("m O{x}", (2, 1, None)),
            ("D(){x} r[] m", (3, 1, None)),
            ("e{^_}", (2, 2, None)),
            ("E{^_}{{a}{b}} m", (3, 2, None)),
            ("t+ >{\\SplitList{,}} +m", (2, 1, None)),
            ("", (0, 0, None)),
            ("Oé m", (2, 1, Some("é".into()))),
            ("m tσ m", (3, 1, None)),
        ] {
            assert_eq!(xparse_args(spec), exp, "{spec:?}");
        }
        assert_eq!(
            (
                skip_delimited(b"|a%b| x", 0),
                skip_delimited(b"|ab\nx|", 0),
                skip_delimited(b"a|", 0)
            ),
            (Some(5), Some(3), None)
        );
        let doc = "\\begin{theorem}[Main]\n\\label[lemma]{lem:main}\n\\end{theorem}\n\
            \\namecrefs{lem:main,lem:other} \\Vrefrange{a}{b} \\vpagerefrange[same]{c}{d}\n\\Vpagerefrange{e}{f}\n";
        let idx = index_file(doc);
        assert_eq!((idx.labels.len(), idx.refs.len()), (1, 4));
        let l = &idx.labels[0];
        assert_eq!(
            (l.name.as_str(), l.env.as_deref(), l.title.as_deref()),
            ("lem:main", Some("theorem"), Some("Main"))
        );
    }
}
