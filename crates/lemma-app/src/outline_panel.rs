//! Project outline sidebar (`PAGE_OUTLINE`): live heading/theorem/float/file tree, `.aux`
//! numbering, fuzzy filter, cursor following, and incremental line-shift tracking.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib, pango};
use lemma_syntax::{FileIndex, Include, IncludeKind, ProjectIndex, parse_aux};

use crate::document::{DocRef, Document, ObserverId};
use crate::editor::{completion, goto, goto::GotoTarget};
use crate::ui::{
    Debouncer, IdleCoalescer, SignalGroup, add_action, highlight_markup, install_css_once,
};
use crate::weak_cb;
use crate::window::{PAGE_OUTLINE, WindowState};

pub const LEVEL_THEOREM: u8 = 7;
pub const LEVEL_FLOAT: u8 = 8;
pub const LEVEL_FILE: u8 = 9;

const WATCH_INTERVAL: Duration = Duration::from_millis(100);
const QUIET_TICKS: u8 = 2;
const FOLLOW_SCROLL_DELAY: Duration = Duration::from_millis(180);
const MAX_RESULTS: usize = 300;
const HEADING_CMDS: [&str; 7] = [
    r"\part",
    r"\chapter",
    r"\section",
    r"\subsection",
    r"\subsubsection",
    r"\paragraph",
    r"\subparagraph",
];
const CSS: &str = "\
.lemma-outline-header{padding:6px 6px 4px;}.lemma-outline listview{padding:0 4px 8px;}\
.lemma-outline listview>row{padding:1px 4px;min-height:26px;}.lemma-outline-row{padding:2px;}\
.lemma-outline-row .number{color:alpha(currentColor,.58);font-variant-numeric:tabular-nums;}\
.lemma-outline-row.kind-heading.top .title{font-weight:600;}\
.lemma-outline-row.kind-heading.level-4 .title,.lemma-outline-row.kind-heading.level-5 .title,\
.lemma-outline-row.kind-heading.level-6 .title{color:alpha(currentColor,.78);}\
.lemma-outline-row.kind-theorem .number{font-style:italic;}\
.lemma-outline-row.kind-theorem.theorem-major .number{font-weight:600;color:alpha(currentColor,.78);}\
.lemma-outline-row.kind-float .number,.lemma-outline-row.kind-float .title,\
.lemma-outline-row.kind-float image,.lemma-outline-row.kind-file .title,\
.lemma-outline-row.kind-file image{color:alpha(currentColor,.72);}\
.lemma-outline-row.kind-file.unread .title,\
.lemma-outline-row.kind-file.unread image{color:alpha(currentColor,.45);font-style:italic;}";

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}
macro_rules! some_or {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return,
        }
    };
    ($e:expr, $r:expr) => {
        match $e {
            Some(v) => v,
            None => return $r,
        }
    };
}
macro_rules! compact {
    ($($item:item)*) => { $($item)* };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    Heading,
    Theorem,
    Float,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: EntryKind,
    pub level: u8,
    pub number: Option<String>,
    pub name: Option<String>,
    pub title: String,
    pub starred: bool,
    pub path: PathBuf,
    pub line: u32,
    pub end_line: Option<u32>,
    pub find: Option<String>,
    pub indexed: bool,
    pub children: Vec<Entry>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AuxData {
    pub toc: Vec<ContentsLine>,
    pub lof: Vec<ContentsLine>,
    pub lot: Vec<ContentsLine>,
    pub labels: HashMap<String, (String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentsLine {
    pub kind: String,
    pub number: Option<String>,
    pub title: String,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct OutlineStats {
    pub syncs: u64,
    pub nodes_created: u64,
    pub nodes_updated: u64,
    pub line_shifts: u64,
    pub aux_reads: u64,
    pub last_sync: Duration,
    pub last_build: Duration,
    pub max_sync: Duration,
    pub key_calls: u64,
    pub key_time: Duration,
    pub max_key_call: Duration,
    pub scrolls: u64,
    pub max_scroll: Duration,
}

impl Entry {
    pub fn number_text(&self) -> String {
        match self.kind {
            EntryKind::Heading if self.starred => "∗".to_owned(),
            EntryKind::Heading if self.level == 0 => match self.number.as_deref() {
                Some(n) => format!("Part {n}"),
                None => "Part".to_owned(),
            },
            EntryKind::Heading => self.number.clone().unwrap_or_default(),
            EntryKind::Theorem | EntryKind::Float => {
                let k = self.name.as_deref().unwrap_or("");
                match self.number.as_deref().filter(|_| !self.starred) {
                    Some(n) => format!("{k} {n}"),
                    None => k.into(),
                }
            }
            EntryKind::File => String::new(),
        }
    }
    pub fn title_text(&self) -> String {
        match self.kind {
            EntryKind::Theorem if !self.title.is_empty() => format!("({})", self.title),
            _ => self.title.clone(),
        }
    }
    pub fn text(&self) -> String {
        let (n, t) = (self.number_text(), self.title_text());
        match self.kind {
            EntryKind::File => format!("[{t}]"),
            _ if n.is_empty() => t,
            _ if t.is_empty() => n,
            _ => format!("{n} {t}"),
        }
    }
}

pub fn tree_text_of(entries: &[Entry]) -> String {
    fn walk(es: &[Entry], d: usize, out: &mut String) {
        for e in es {
            out.push_str(&format!("{}{}\n", "  ".repeat(d), e.text()));
            walk(&e.children, d + 1, out);
        }
    }
    let mut out = String::new();
    walk(entries, 0, &mut out);
    out
}

fn entry(kind: EntryKind, level: u8, title: String, path: &Path, line: u32) -> Entry {
    Entry {
        kind,
        level,
        number: None,
        name: None,
        title,
        starred: false,
        path: path.to_path_buf(),
        line,
        end_line: None,
        find: None,
        indexed: true,
        children: Vec::new(),
    }
}

// ----- .aux reader & LaTeX-to-Unicode title cleanup -----

const SYMBOLS: &str = "alpha α beta β gamma γ delta δ epsilon ε varepsilon ε zeta ζ eta η \
theta θ vartheta ϑ iota ι kappa κ lambda λ mu μ nu ν xi ξ pi π rho ρ sigma σ tau τ \
upsilon υ phi φ varphi φ chi χ psi ψ omega ω Gamma Γ Delta Δ Theta Θ Lambda Λ Xi Ξ \
Pi Π Sigma Σ Phi Φ Psi Ψ Omega Ω infty ∞ pm ± mp ∓ times × cdot · div ÷ le ≤ leq ≤ \
ge ≥ geq ≥ ne ≠ neq ≠ approx ≈ equiv ≡ sim ∼ simeq ≃ cong ≅ subset ⊂ subseteq ⊆ \
supset ⊃ supseteq ⊇ in ∈ notin ∉ cup ∪ cap ∩ empty ∅ emptyset ∅ forall ∀ exists ∃ \
nabla ∇ partial ∂ to → rightarrow → leftarrow ← leftrightarrow ↔ Rightarrow ⇒ \
Leftarrow ⇐ Leftrightarrow ⇔ mapsto ↦ ldots … cdots ⋯ dots … textendash – textemdash — \
textquotedblleft “ textquotedblright ” textquoteleft ‘ textquoteright ’ \
textbackslash \\ textasciitilde ~ textasciicircum ^ LaTeX LaTeX TeX TeX \
ss ß ae æ AE Æ oe œ OE Œ aa å AA Å o ø O Ø l ł L Ł";
const ACCENTS: &str = "' \u{0301} ` \u{0300} ^ \u{0302} \" \u{0308} ~ \u{0303} = \u{0304} \
. \u{0307} u \u{0306} v \u{030C} H \u{030B} c \u{0327} k \u{0328} r \u{030A} d \u{0323}";
const DROP_CMDS: &str = "textbf textit emph textrm textsf texttt textsc textup textsl textmd \
textnormal text mathrm mathbf mathit mathsf mathtt mathcal mathbb mathfrak mathscr boldsymbol \
bm operatorname underline overline widehat widetilde hat tilde bar vec dot ddot mbox hbox \
MakeUppercase MakeLowercase foreignlanguage";
const DEFAULT_THEOREMS: &str = "theorem Theorem thm Theorem lemma Lemma lem Lemma \
proposition Proposition prop Proposition corollary Corollary cor Corollary \
definition Definition defn Definition def Definition remark Remark rem Remark \
example Example ex Example conjecture Conjecture conj Conjecture claim Claim \
fact Fact assumption Assumption axiom Axiom problem Problem exercise Exercise \
notation Notation observation Observation";

compact! {
    fn pair_lookup(table: &'static str, key: &str) -> Option<&'static str> {
        let mut it = table.split_ascii_whitespace();
        while let (Some(k), Some(v)) = (it.next(), it.next()) { if k == key { return Some(v); } }
        None
    }
    fn non_empty_pretty(s: &str) -> Option<String> { let p = pretty_title(s); (!p.is_empty()).then_some(p) }
    fn read_braced(s: &str, mut i: usize) -> Option<(&str, usize)> {
        let b = s.as_bytes();
        while b.get(i).is_some_and(u8::is_ascii_whitespace) { i += 1; }
        if b.get(i) != Some(&b'{') { return None; }
        let (start, mut d, mut p) = (i + 1, 1usize, i + 1);
        while p < b.len() {
            match b[p] { b'\\' => p += 2, b'{' => { d += 1; p += 1; } b'}' => { d -= 1; if d == 0 { return Some((&s[start..p], p + 1)); } p += 1; } _ => p += 1 }
        }
        None
    }
    fn split_contents_entry(raw: &str) -> (Option<String>, String) {
        let s = raw.trim().strip_prefix(r"\protect").map_or(raw.trim(), str::trim_start);
        for cmd in [r"\numberline", r"\partnumberline", r"\chapternumberline"] {
            if let Some(r) = s.strip_prefix(cmd) && !r.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && let Some((n, e)) = read_braced(r, 0) {
                return (non_empty_pretty(n), pretty_title(&r[e..]));
            }
        }
        if let Some(r) = s.strip_prefix(r"\nonumberline") && !r.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) { return (None, pretty_title(r)); }
        if let Some(r) = s.strip_prefix(r"\toc") {
            let name = r.bytes().take_while(u8::is_ascii_alphabetic).count();
            if name > 0 && let Some((_, e1)) = read_braced(r, name) && let Some((n, e2)) = read_braced(r, e1) && let Some((t, _)) = read_braced(r, e2) {
                return (non_empty_pretty(n), pretty_title(t));
            }
        }
        for sep in [r"\hspace", r"\enspace", r"\quad"] {
            if let Some(sp) = s.find(sep) {
                let n = s[..sp].split_whitespace().last().map(|x| x.trim_end_matches('.')).and_then(non_empty_pretty);
                let mut rest = &s[sp + sep.len()..];
                if sep == r"\hspace" {
                    rest = rest.trim_start().strip_prefix('*').unwrap_or(rest);
                    if let Some((_, e)) = read_braced(rest, 0) { rest = &rest[e..]; }
                }
                if n.as_deref().is_some_and(|x| x.len() <= 16) { return (n, pretty_title(rest)); }
            }
        }
        (None, pretty_title(s))
    }
    pub fn parse_aux_text(text: &str, out: &mut AuxData, read_inc: &mut dyn FnMut(&str) -> Option<String>) {
        fn go(text: &str, out: &mut AuxData, read_inc: &mut dyn FnMut(&str) -> Option<String>, seen: &mut HashSet<String>, d: usize) {
            if d >= 32 { return; }
            out.labels.extend(parse_aux(text).labels);
            for l in text.lines().map(str::trim) {
                if let Some(r) = l.strip_prefix(r"\@writefile")
                    && let Some((st, p)) = read_braced(r, 0) && let Some((body, _)) = read_braced(r, p)
                    && let Some(cl) = body.trim().strip_prefix(r"\contentsline")
                    && let Some((kind, p)) = read_braced(cl, 0) && let Some((ent, _)) = read_braced(cl, p)
                {
                    let (number, title) = split_contents_entry(ent);
                    let item = ContentsLine { kind: kind.trim().into(), number, title };
                    match st.trim() { "toc" => out.toc.push(item), "lof" => out.lof.push(item), "lot" => out.lot.push(item), _ => {} }
                } else if let Some(r) = l.strip_prefix(r"\@input")
                    && let Some((inc, _)) = read_braced(r, 0) && seen.insert(inc.trim().into()) && let Some(sub) = read_inc(inc.trim())
                { go(&sub, out, read_inc, seen, d + 1); }
            }
        }
        go(text, out, read_inc, &mut HashSet::new(), 0);
    }
    pub fn read_aux(candidates: &[PathBuf], fallback_dir: &Path) -> Option<(PathBuf, AuxData)> {
        let path = candidates.iter().find(|p| p.is_file())?;
        let text = std::fs::read_to_string(path).ok()?;
        let dir = path.parent().unwrap_or(fallback_dir);
        let mut out = AuxData::default();
        parse_aux_text(&text, &mut out, &mut |rel| [dir.join(rel), fallback_dir.join(rel)].into_iter().find_map(|p| std::fs::read_to_string(p).ok()));
        Some((path.clone(), out))
    }
    pub fn aux_candidates(root: &Path, outdir: &str, build_aux: Option<&Path>) -> Vec<PathBuf> {
        let (mut out, dir) = (Vec::new(), root.parent().unwrap_or(Path::new(".")));
        let name = format!("{}.aux", root.file_stem().and_then(|s| s.to_str()).unwrap_or("main"));
        let od = outdir.trim();
        for p in [
            build_aux.map(Path::to_path_buf),
            (!od.is_empty() && od != ".").then(|| if Path::new(od).is_absolute() { PathBuf::from(od).join(&name) } else { dir.join(od).join(&name) }),
            Some(dir.join(&name)),
        ].into_iter().flatten() { if !out.contains(&p) { out.push(p); } }
        out
    }
    pub fn pretty_title(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        pretty_into(raw, &mut out);
        out.split_whitespace().collect::<Vec<_>>().join(" ")
    }
    fn pretty_into(s: &str, out: &mut String) {
        let (b, mut i) = (s.as_bytes(), 0);
        let ws = |mut p: usize| { while b.get(p).is_some_and(u8::is_ascii_whitespace) { p += 1; } p };
        while i < b.len() {
            match b[i] {
                b'$' => {
                    let d = if b.get(i + 1) == Some(&b'$') { 2 } else { 1 };
                    let mut e = i + d;
                    while e < b.len() {
                        if b[e] == b'\\' { e += 2; }
                        else if b[e] == b'$' && (d == 1 || b.get(e + 1) == Some(&b'$')) { e += d; break; }
                        else { e += 1; }
                    }
                    let e = e.min(b.len());
                    out.push_str(&s[i..e]); i = e;
                }
                b'\\' => {
                    let p0 = i + 1;
                    if p0 >= b.len() { break; }
                    let mut end = p0;
                    if b[p0].is_ascii_alphabetic() || b[p0] == b'@' { while b.get(end).is_some_and(|c| c.is_ascii_alphabetic() || *c == b'@') { end += 1; } }
                    else { end += s[p0..].chars().next().map_or(1, char::len_utf8); }
                    let cmd = &s[p0..end];
                    i = if cmd == "texorpdfstring" && let Some((_, e1)) = read_braced(s, end) && let Some((pdf, e2)) = read_braced(s, e1) { pretty_into(pdf, out); e2 }
                    else if matches!(cmd, "label" | "index" | "footnote" | "hspace" | "vspace" | "phantom") && let Some((_, e)) = read_braced(s, end) { e }
                    else if matches!(cmd, "protect" | "ignorespaces" | "relax" | "unhbox" | "voidb@x") { ws(end) }
                    else if matches!(cmd, " " | "," | ";" | ":" | "!" | "\\" | "quad" | "qquad" | "nobreakspace") { out.push(' '); ws(end) }
                    else if matches!(cmd, "&" | "%" | "$" | "#" | "_" | "{" | "}") { out.push_str(cmd); end }
                    else if let Some(mark) = pair_lookup(ACCENTS, cmd) {
                        let p = ws(end);
                        if let Some((arg, next)) = read_braced(s, p) {
                            let mut base = String::new();
                            pretty_into(arg, &mut base);
                            if let Some(ch) = base.chars().next() { out.push(ch); out.push_str(mark); out.push_str(&base[ch.len_utf8()..]); }
                            next
                        } else if let Some(ch) = s[p..].chars().next() { out.push(ch); out.push_str(mark); p + ch.len_utf8() } else { p }
                    } else if let Some(sym) = pair_lookup(SYMBOLS, cmd) {
                        out.push_str(sym);
                        if b.get(end..end + 2) == Some(b"{}") { end + 2 } else { ws(end) }
                    } else if DROP_CMDS.split_ascii_whitespace().any(|c| c == cmd) {
                        let p = if cmd == "foreignlanguage" { read_braced(s, end).map_or(end, |(_, e)| e) } else { end };
                        if let Some((arg, next)) = read_braced(s, p) { pretty_into(arg, out); next } else { end }
                    } else if matches!(cmd, "i" | "j") { out.push_str(cmd); ws(end) } else { end };
                }
                b'{' | b'}' => i += 1,
                b'~' => { out.push(' '); i += 1; }
                b'`' if b.get(i + 1) == Some(&b'`') => { out.push('“'); i += 2; }
                b'\'' if b.get(i + 1) == Some(&b'\'') => { out.push('”'); i += 2; }
                b'-' if b.get(i + 1) == Some(&b'-') => { let em = b.get(i + 2) == Some(&b'-'); out.push(if em { '—' } else { '–' }); i += if em { 3 } else { 2 }; }
                _ => { let ch = s[i..].chars().next().unwrap(); out.push(ch); i += ch.len_utf8(); }
            }
        }
    }
    fn norm_words(title: &str) -> String {
        let (mut out, mut sp) = (String::with_capacity(title.len()), true);
        for ch in title.chars() { if ch.is_alphanumeric() { out.extend(ch.to_lowercase()); sp = false; } else if !sp { out.push(' '); sp = true; } }
        out.trim().into()
    }
    fn align(rows: &[(u8, &str, bool)], lines: &[(u8, &str, bool)]) -> Vec<Option<usize>> {
        let (mut out, mut t) = (vec![None; rows.len()], 0);
        for (i, &(lv, w, un)) in rows.iter().enumerate() {
            if let Some(k) = (t..lines.len().min(t + 8)).find(|&k| lines[k].0 == lv && lines[k].1 == w) { out[i] = Some(k); t = k + 1; }
            else if !un && let Some(&(llv, lw, lun)) = lines.get(t) && llv == lv && !lun && !rows[i + 1..rows.len().min(i + 9)].iter().any(|r| r.0 == llv && r.1 == lw) { out[i] = Some(t); t += 1; }
        }
        out
    }
}

// ----- Outline builder -----

type LabelMap = HashMap<(PathBuf, EntryKind, u32), String>;

pub fn build_outline(index: &ProjectIndex, root: &Path, aux: &AuxData) -> Vec<Entry> {
    build_outline_full(index, root, aux).0
}

struct WalkCtx<'a> {
    index: &'a ProjectIndex,
    aux: &'a AuxData,
    names: HashMap<String, String>,
    root_dir: PathBuf,
    seen: HashSet<PathBuf>,
    labels: LabelMap,
}

compact! {
    fn theorem_name(custom: &HashMap<String, String>, env: &str) -> String {
        let base = env.strip_suffix('*').unwrap_or(env);
        if let Some(n) = custom.get(env).or_else(|| custom.get(base)) { return n.clone(); }
        if let Some(v) = pair_lookup(DEFAULT_THEOREMS, base) { return v.into(); }
        let mut cs = base.chars();
        cs.next().map_or_else(String::new, |c| format!("{}{}", c.to_uppercase(), cs.as_str()))
    }
    fn float_kind(env: &str) -> Option<&'static str> {
        match env.strip_suffix('*').unwrap_or(env) {
            "figure" | "wrapfigure" | "sidewaysfigure" | "SCfigure" | "figwindow" => Some("Figure"),
            "table" | "wraptable" | "sidewaystable" | "SCtable" | "longtable" | "tabwindow" => Some("Table"),
            "algorithm" | "algorithm2e" => Some("Algorithm"),
            "lstlisting" | "listing" => Some("Listing"),
            _ => None,
        }
    }
    fn build_outline_full(index: &ProjectIndex, root: &Path, aux: &AuxData) -> (Vec<Entry>, u8, LabelMap) {
        let mut names = HashMap::new();
        for idx in index.files.values() {
            for m in idx.macros.iter().filter(|m| m.is_theorem) {
                let t = m.body.as_deref().and_then(non_empty_pretty).unwrap_or_else(|| theorem_name(&HashMap::new(), &m.name));
                names.insert(m.name.clone(), t);
            }
        }
        let root_dir = root.parent().map(crate::fsutil::clean_path).unwrap_or_default();
        let mut ctx = WalkCtx { index, aux, names, root_dir: root_dir.clone(), seen: HashSet::from([root.to_path_buf(), crate::fsutil::clean_path(root)]), labels: LabelMap::new() };
        let Some(idx) = index.files.get(root) else { return (Vec::new(), 2, ctx.labels); };
        let (mut entries, min_lv) = walk_file(&mut ctx, root, idx, &root_dir, true, true, 0);
        apply_aux_contents(&mut entries, aux);
        (entries, if min_lv == u8::MAX { 2 } else { min_lv }, ctx.labels)
    }
    fn walk_file(ctx: &mut WalkCtx<'_>, path: &Path, idx: &FileIndex, base: &Path, in_body: bool, is_root: bool, depth: usize) -> (Vec<Entry>, u8) {
        let body_from = is_root.then(|| idx.envs.iter().find(|e| e.name == "document").map(|e| e.begin_line)).flatten();
        let in_pre = |l: u32| body_from.is_some_and(|b| l < b);
        let lnum = |aux: &AuxData, l: Option<&str>| aux.labels.get(l?).map(|(n, _)| n.trim()).filter(|n| !n.is_empty()).map(str::to_owned);
        enum Raw { Entry(Entry), Inc(PathBuf, bool, bool, IncludeKind) }
        let (mut events, mut min_lv) = (Vec::new(), u8::MAX);
        for (k, item) in idx.outline.iter().enumerate() {
            if in_pre(item.line) { continue; }
            let from = idx.labels.partition_point(|l| l.line < item.line);
            let (mut e, lbl) = if item.level <= 6 {
                min_lv = min_lv.min(item.level);
                let next_l = idx.outline.get(k + 1).map_or(u32::MAX, |n| n.line);
                let last = (item.line + 1).min(next_l.saturating_sub(1).max(item.line));
                let lbl = (!item.starred).then(|| idx.labels[from..].iter().take_while(|l| l.line <= last).find(|l| l.env.is_none() && l.title.as_deref() == Some(item.title.as_str())).map(|l| l.name.clone())).flatten();
                let mut e = entry(EntryKind::Heading, item.level, pretty_title(&item.title), path, item.line);
                e.find = Some(HEADING_CMDS[usize::from(item.level.min(6))].into());
                (e, lbl)
            } else {
                let env = item.env.as_deref().unwrap_or_default();
                let end_line = idx.envs[idx.envs.partition_point(|e| e.begin_line < item.line)..].iter().take_while(|e| e.begin_line == item.line).find(|e| e.name == env).and_then(|e| e.end_line);
                let lbl = (!item.starred).then(|| idx.labels[from..].iter().take_while(|l| end_line.is_none_or(|e| l.line <= e)).find(|l| l.env.as_deref() == Some(env)).map(|l| l.name.clone())).flatten();
                let mut e = entry(EntryKind::Theorem, LEVEL_THEOREM, pretty_title(&item.title), path, item.line);
                e.name = Some(theorem_name(&ctx.names, env)); e.end_line = end_line; e.find = Some(format!("\\begin{{{env}}}"));
                (e, lbl)
            };
            e.starred = item.starred; e.number = lnum(ctx.aux, lbl.as_deref());
            if let Some(l) = lbl { ctx.labels.insert((path.to_path_buf(), e.kind, e.line), l); }
            events.push((item.line, 0u8, Raw::Entry(e)));
        }
        let fspans: Vec<_> = idx.envs.iter().filter(|e| float_kind(&e.name).is_some()).map(|e| (e.begin_line, e.end_line)).collect();
        for env in &idx.envs {
            let Some(fname) = float_kind(&env.name) else { continue };
            if in_pre(env.begin_line) { continue; }
            let from = idx.labels.partition_point(|l| l.line < env.begin_line);
            let lbl = idx.labels[from..].iter().take_while(|l| env.end_line.is_none_or(|e| l.line <= e))
                .find(|l| l.env.as_deref().is_some_and(|e| e == env.name || matches!(e, "center" | "centering" | "flushleft" | "flushright" | "minipage")));
            let title = env.caption.as_deref().and_then(non_empty_pretty)
                .or_else(|| { let t = lbl?.title.as_deref()?; (!idx.outline.iter().any(|o| o.title == t)).then(|| pretty_title(t)) }).unwrap_or_default();
            let lname = lbl.map(|l| l.name.clone());
            let mut e = entry(EntryKind::Float, LEVEL_FLOAT, title, path, env.begin_line);
            e.number = lnum(ctx.aux, lname.as_deref()); e.name = Some(fname.into()); e.end_line = env.end_line; e.find = Some(format!("\\begin{{{}}}", env.name));
            if let Some(l) = lname { ctx.labels.insert((path.to_path_buf(), EntryKind::Float, e.line), l); }
            events.push((env.begin_line, 1, Raw::Entry(e)));
        }
        for inc in idx.includes.iter().filter(|i| matches!(i.kind, IncludeKind::Input | IncludeKind::Include | IncludeKind::Subfile | IncludeKind::Import)) {
            let in_fl = fspans.iter().any(|&(b, e)| inc.line >= b && e.is_none_or(|e| inc.line <= e));
            let child = resolve_inc(ctx.index, inc, &[base, &ctx.root_dir]);
            let indexed = ctx.index.files.contains_key(&child);
            events.push((inc.line, 2, Raw::Inc(child, in_body && !in_pre(inc.line) && !in_fl, indexed, inc.kind)));
        }
        events.sort_by_key(|(l, o, _)| (*l, *o));
        let (mut roots, mut stack): (Vec<Entry>, Vec<Entry>) = (Vec::new(), Vec::new());
        let pop = |st: &mut Vec<Entry>, r: &mut Vec<Entry>| if let Some(e) = st.pop() { match st.last_mut() { Some(p) => p.children.push(e), None => r.push(e) } };
        for (_, _, ev) in events {
            let e = match ev {
                Raw::Entry(e) if e.kind == EntryKind::Heading => { while stack.last().is_some_and(|h| h.level >= e.level) { pop(&mut stack, &mut roots); } stack.push(e); continue; }
                Raw::Entry(e) => e,
                Raw::Inc(child, child_body, indexed, kind) => {
                    if depth >= 64 || !ctx.seen.insert(child.clone()) { continue; }
                    let cbase = if matches!(kind, IncludeKind::Subfile | IncludeKind::Import) { child.parent().map(Path::to_path_buf).unwrap_or_default() } else { base.to_path_buf() };
                    let (children, clv) = match ctx.index.files.get(&child) { Some(cidx) => walk_file(ctx, &child, cidx, &cbase, child_body, false, depth + 1), None => (Vec::new(), u8::MAX) };
                    if children.is_empty() && !child_body { continue; }
                    min_lv = min_lv.min(clv);
                    while stack.last().is_some_and(|h| h.level >= clv) { pop(&mut stack, &mut roots); }
                    let title = child.strip_prefix(&ctx.root_dir).unwrap_or(&child).display().to_string();
                    let mut e = entry(EntryKind::File, LEVEL_FILE, title, &child, 0);
                    e.indexed = indexed; e.children = children; e
                }
            };
            match stack.last_mut() { Some(p) => p.children.push(e), None => roots.push(e) }
        }
        while !stack.is_empty() { pop(&mut stack, &mut roots); }
        (roots, min_lv)
    }
    fn resolve_inc(index: &ProjectIndex, inc: &Include, bases: &[&Path]) -> PathBuf {
        let t = inc.target.as_str();
        let ext = Path::new(t).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
        let names = match (inc.kind, ext.as_deref()) {
            (_, Some("tex")) => vec![t.to_owned()],
            (_, None) | (IncludeKind::Include, _) => vec![format!("{t}.tex")],
            (_, Some(_)) => vec![t.to_owned(), format!("{t}.tex")],
        };
        let mut first = None;
        for b in bases {
            for n in &names {
                let p = crate::fsutil::clean_path(&b.join(n));
                if index.files.contains_key(&p) { return p; }
                first.get_or_insert(p);
            }
        }
        first.unwrap_or_default()
    }
    fn apply_aux_contents(entries: &mut [Entry], aux: &AuxData) {
        fn walk(es: &[Entry], cur: &mut Vec<usize>, k: EntryKind, fnm: Option<&str>, out: &mut Vec<(Vec<usize>, u8, String, bool)>) {
            for (i, e) in es.iter().enumerate() {
                cur.push(i);
                if e.kind == k && (fnm.is_none() || e.name.as_deref() == fnm) { out.push((cur.clone(), e.level, norm_words(&e.title), e.starred)); }
                walk(&e.children, cur, k, fnm, out);
                cur.pop();
            }
        }
        for (stream, kind, fnm) in [(&aux.toc, EntryKind::Heading, None), (&aux.lof, EntryKind::Float, Some("Figure")), (&aux.lot, EntryKind::Float, Some("Table"))] {
            if stream.is_empty() { continue; }
            let mut rows = Vec::new();
            walk(entries, &mut Vec::new(), kind, fnm, &mut rows);
            let s_items: Vec<_> = stream.iter().filter_map(|c| {
                let lv = if kind == EntryKind::Heading { HEADING_CMDS.iter().position(|h| h[1..] == c.kind)? as u8 } else { LEVEL_FLOAT };
                Some((lv, norm_words(&c.title), c.number.is_none(), c.number.as_deref(), c.title.as_str()))
            }).collect();
            let rk: Vec<_> = rows.iter().map(|(_, l, t, s)| (*l, t.as_str(), *s)).collect();
            let sk: Vec<_> = s_items.iter().map(|(l, t, s, _, _)| (*l, t.as_str(), *s)).collect();
            for ((p, _, _, _), m) in rows.iter().zip(align(&rk, &sk)) {
                if let Some(j) = m {
                    let mut cur = &mut entries[p[0]];
                    for &idx in &p[1..] { cur = &mut cur.children[idx]; }
                    if cur.number.is_none() && let Some(num) = s_items[j].3 { cur.number = Some(num.into()); }
                    if cur.kind == EntryKind::Float && cur.title.is_empty() && !s_items[j].4.is_empty() { cur.title = s_items[j].4.into(); }
                }
            }
        }
    }
    fn reaches_file(index: &ProjectIndex, root: &Path, target: &Path) -> bool {
        let rdir = root.parent().map(crate::fsutil::clean_path).unwrap_or_default();
        let (mut seen, mut stack) = (HashSet::from([root.to_path_buf(), crate::fsutil::clean_path(root)]), vec![(root.to_path_buf(), rdir.clone())]);
        while let Some((p, base)) = stack.pop() {
            let Some(idx) = index.files.get(&p) else { continue };
            for inc in idx.includes.iter().filter(|i| matches!(i.kind, IncludeKind::Input | IncludeKind::Include | IncludeKind::Subfile | IncludeKind::Import)) {
                let c = resolve_inc(index, inc, &[&base, &rdir]);
                if c == target { return true; }
                if seen.insert(c.clone()) {
                    let cb = if matches!(inc.kind, IncludeKind::Subfile | IncludeKind::Import) { c.parent().map(Path::to_path_buf).unwrap_or_default() } else { base.clone() };
                    stack.push((c, cb));
                }
            }
        }
        false
    }
    fn find_root(index: &ProjectIndex, active: Option<&Path>, br: Option<&Path>, cur: Option<&Path>) -> Option<PathBuf> {
        let has_doc = |p: &Path| index.files.get(p).is_some_and(|f| f.envs.iter().any(|e| e.name == "document"));
        let known = |p: Option<&Path>| p.filter(|p| index.files.contains_key(*p)).map(Path::to_path_buf);
        if let Some(a) = active && has_doc(a) { return Some(a.to_path_buf()); }
        if let Some(a) = active {
            let mut roots: Vec<_> = index.files.keys().filter(|p| has_doc(p) && reaches_file(index, p, a)).cloned().collect();
            roots.sort();
            if let Some(r) = br.filter(|x| roots.iter().any(|r| r == *x)).or_else(|| cur.filter(|x| roots.iter().any(|r| r == *x))) { return Some(r.to_path_buf()); }
            if let Some(r) = roots.into_iter().next() { return Some(r); }
        }
        known(br).filter(|p| has_doc(p)).or_else(|| known(cur).filter(|p| has_doc(p))).or_else(|| {
            let mut docs: Vec<_> = index.files.keys().filter(|p| has_doc(p)).cloned().collect();
            docs.sort(); docs.into_iter().next()
        }).or_else(|| known(active)).or_else(|| known(br)).or_else(|| known(cur))
    }
}

// ----- Live GTK tree model & rows -----

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NodeKey(PathBuf, EntryKind, u8, String);

struct Node {
    entry: RefCell<Entry>,
    label: RefCell<Option<String>>,
    line: Cell<u32>,
    end_line: Cell<Option<u32>>,
    children: Option<gio::ListStore>,
    child_nodes: RefCell<Vec<Rc<Node>>>,
    parent: RefCell<Weak<Node>>,
    rows: RefCell<Vec<Weak<RowWidgets>>>,
}

compact! {
    impl Node {
        fn new(e: &Entry, labels: &LabelMap, parent: Weak<Node>, created: &mut Vec<Rc<Node>>) -> Rc<Node> {
            let mut flat = e.clone();
            flat.children = Vec::new();
            let node = Rc::new(Node {
                entry: RefCell::new(flat), label: RefCell::new(labels.get(&(e.path.clone(), e.kind, e.line)).cloned()),
                line: Cell::new(e.line), end_line: Cell::new(e.end_line),
                children: matches!(e.kind, EntryKind::Heading | EntryKind::File).then(gio::ListStore::new::<glib::BoxedAnyObject>),
                child_nodes: RefCell::new(Vec::new()), parent: RefCell::new(parent), rows: RefCell::new(Vec::new()),
            });
            created.push(node.clone());
            if let Some(store) = &node.children {
                let kids: Vec<_> = e.children.iter().map(|c| Node::new(c, labels, Rc::downgrade(&node), created)).collect();
                let objs: Vec<_> = kids.iter().map(|n| glib::BoxedAnyObject::new(n.clone())).collect();
                store.splice(0, 0, &objs);
                node.child_nodes.replace(kids);
            }
            node
        }
        fn key(&self) -> NodeKey { let e = self.entry.borrow(); NodeKey(e.path.clone(), e.kind, e.level, e.title.clone()) }
        fn same_shape(&self, o: &Entry) -> bool { let e = self.entry.borrow(); e.kind == o.kind && e.level == o.level && e.path == o.path }
        fn same(&self, o: &Entry) -> bool { self.same_shape(o) && self.entry.borrow().title == o.title }
        fn data_matches(&self, o: &Entry, labels: &LabelMap) -> bool {
            let e = self.entry.borrow();
            e.number == o.number && e.name == o.name && e.title == o.title && e.starred == o.starred
                && e.find == o.find && e.indexed == o.indexed && *self.label.borrow() == labels.get(&(o.path.clone(), o.kind, o.line)).cloned()
        }
        fn refresh_rows(&self) {
            let rs: Vec<_> = { let mut r = self.rows.borrow_mut(); r.retain(|w| w.strong_count() > 0); r.iter().filter_map(Weak::upgrade).collect() };
            rs.iter().for_each(|r| r.render());
        }
        fn descendants(self: &Rc<Self>, out: &mut Vec<Rc<Node>>) { out.push(self.clone()); self.child_nodes.borrow().iter().for_each(|c| c.descendants(out)); }
    }
    fn node_of(o: &glib::Object) -> Option<Rc<Node>> { o.downcast_ref::<glib::BoxedAnyObject>()?.try_borrow::<Rc<Node>>().ok().map(|n| n.clone()) }
    fn trees_match(nodes: &[Rc<Node>], entries: &[Entry], labels: &LabelMap) -> bool {
        nodes.len() == entries.len() && nodes.iter().zip(entries).all(|(n, e)| {
            n.same_shape(e) && n.line.get() == e.line && n.end_line.get() == e.end_line && n.data_matches(e, labels) && trees_match(&n.child_nodes.borrow(), &e.children, labels)
        })
    }
    fn highlight(text: &str, offset: usize, marks: &[usize], color: &str) -> String {
        let local: Vec<usize> = marks.iter().filter_map(|&m| m.checked_sub(offset).filter(|&i| i < text.len())).collect();
        let m = highlight_markup(text, &local);
        if color.is_empty() || local.is_empty() { m } else { m.replace("<b>", &format!("<span weight=\"bold\" foreground=\"{color}\">")).replace("</b>", "</span>") }
    }
    fn mk_label(cls: &[&str], ellip: bool) -> gtk::Label {
        let l = set!(gtk::Label::new(None); set_xalign(0.0), set_css_classes(cls));
        if ellip { l.set_hexpand(true); l.set_ellipsize(pango::EllipsizeMode::End); }
        l
    }
    fn on_key(w: &impl IsA<gtk::Widget>, f: impl Fn(gtk::gdk::Key, gtk::gdk::ModifierType) -> glib::Propagation + 'static) {
        let k = gtk::EventControllerKey::new();
        k.connect_key_pressed(move |_, key, _, mods| f(key, mods));
        w.add_controller(k);
    }
}

struct RowWidgets {
    expander: gtk::TreeExpander,
    content: gtk::Box,
    icon: gtk::Image,
    number: gtk::Label,
    title: gtk::Label,
    subtitle: gtk::Label,
    results: bool,
    panel: Weak<Panel>,
    node: RefCell<Option<Rc<Node>>>,
    signals: RefCell<SignalGroup>,
}

compact! {
    impl RowWidgets {
        fn new(panel: Weak<Panel>, results: bool) -> Rc<Self> {
            let icon = set!(gtk::Image::new(); set_pixel_size(16), set_visible(false));
            let (number, title, subtitle) = (mk_label(&["number", "numeric"], false), mk_label(&["title"], true), set!(mk_label(&["caption", "dim-label"], true); set_visible(false)));
            let line = set!(gtk::Box::new(gtk::Orientation::Horizontal, 6); append(&icon), append(&number), append(&title));
            let content = if results { set!(gtk::Box::new(gtk::Orientation::Vertical, 1); append(&line), append(&subtitle)) } else { line };
            content.add_css_class("lemma-outline-row");
            let expander = set!(gtk::TreeExpander::new(); set_child(Some(&content)), set_indent_for_icon(!results), set_indent_for_depth(!results));
            let row = Rc::new(Self { expander, content, icon, number, title, subtitle, results, panel, node: RefCell::new(None), signals: RefCell::new(SignalGroup::new()) });
            let click = set!(gtk::GestureClick::new(); set_button(1));
            let (pressed, w) = (Rc::new(Cell::new(false)), Rc::downgrade(&row));
            let (p1, p2) = (pressed.clone(), pressed.clone());
            click.connect_pressed(move |_, n, _, _| p1.set(n == 1));
            click.connect_stopped(move |_| p2.set(false));
            click.connect_released(move |g, n, x, y| {
                if n == 1 && pressed.replace(false) && g.widget().is_some_and(|w| x >= 0.0 && y >= 0.0 && x < w.width().into() && y < w.height().into())
                    && let Some(r) = w.upgrade() && let (Some(node), Some(p)) = (r.node.borrow().clone(), r.panel.upgrade()) { p.activate_node(&node); }
            });
            row.content.add_controller(click);
            row.content.set_has_tooltip(true);
            let w = Rc::downgrade(&row);
            row.content.connect_query_tooltip(move |_, _, _, _, tip| {
                let r = some_or!(w.upgrade(), false);
                let (n, p) = (some_or!(r.node.borrow().clone(), false), some_or!(r.panel.upgrade(), false));
                tip.set_text(Some(&p.describe_location(&n)));
                true
            });
            row
        }
        fn bind(self: &Rc<Self>, item: Option<glib::Object>) {
            self.signals.borrow_mut().clear();
            if let Some(old) = self.node.take() { let me = Rc::downgrade(self); old.rows.borrow_mut().retain(|r| !r.ptr_eq(&me)); }
            self.expander.set_list_row(None);
            let item = some_or!(item);
            let (node, trow) = match item.downcast::<gtk::TreeListRow>() { Ok(r) => (r.item().as_ref().and_then(node_of), Some(r)), Err(o) => (node_of(&o), None) };
            let node = some_or!(node);
            self.expander.set_list_row(trow.as_ref());
            let mut sigs = self.signals.borrow_mut();
            if let Some(r) = trow {
                let w = Rc::downgrade(self);
                sigs.push(&r, r.connect_expanded_notify(move |r| {
                    if let Some(me) = w.upgrade() && let Some(n) = me.node.borrow().as_ref() && let Some(p) = me.panel.upgrade() { p.expansion_notified(r, n); }
                }));
            }
            if !self.results && let Some(store) = &node.children {
                let exp = self.expander.downgrade();
                sigs.push(store, store.connect_items_changed(move |s, _, _, _| if let Some(e) = exp.upgrade() { e.set_hide_expander(s.n_items() == 0); }));
            }
            drop(sigs);
            node.rows.borrow_mut().push(Rc::downgrade(self));
            self.node.replace(Some(node));
            self.render();
        }
        fn render(&self) {
            let node = some_or!(self.node.borrow().clone());
            let e = node.entry.borrow();
            let (num, title, panel) = (e.number_text(), e.title_text(), self.panel.upgrade());
            if let Some(ms) = self.results.then(|| panel.as_ref()?.st.borrow().marks.get(&Rc::as_ptr(&node)).cloned()).flatten() {
                let (off, col) = (if num.is_empty() { 0 } else { num.len() + 1 }, panel.as_ref().map(|p| p.st.borrow().match_color.clone()).unwrap_or_default());
                self.number.set_markup(&highlight(&num, 0, &ms, &col));
                self.title.set_markup(&highlight(&title, off, &ms, &col));
            } else { self.number.set_text(&num); self.title.set_text(&title); }
            self.number.set_visible(!num.is_empty());
            let icon = match e.kind {
                EntryKind::File => Some("text-x-generic-symbolic"),
                EntryKind::Float => Some(match e.name.as_deref() { Some("Table") => "x-office-spreadsheet-symbolic", Some("Figure") => "image-x-generic-symbolic", _ => "view-list-ordered-symbolic" }),
                _ => None,
            };
            self.icon.set_visible(icon.is_some());
            if let Some(ic) = icon { self.icon.set_icon_name(Some(ic)); }
            let lv = format!("level-{}", e.level);
            let mut cls = vec!["lemma-outline-row"];
            match e.kind {
                EntryKind::Heading => { cls.extend(["kind-heading", &lv]); if e.level <= 1 || e.level == panel.as_ref().map_or(2, |p| p.top_level()) { cls.push("top"); } }
                EntryKind::Theorem => { cls.push("kind-theorem"); if matches!(e.name.as_deref(), Some("Theorem" | "Proposition" | "Corollary" | "Conjecture")) { cls.push("theorem-major"); } }
                EntryKind::Float => cls.push("kind-float"),
                EntryKind::File => { cls.push("kind-file"); if !e.indexed { cls.push("unread"); } }
            }
            if e.starred { cls.push("starred"); }
            self.content.set_css_classes(&cls);
            drop(e);
            if self.results {
                let ctx = panel.as_ref().map(|p| p.describe_context(&node)).unwrap_or_default();
                self.subtitle.set_text(&ctx); self.subtitle.set_visible(!ctx.is_empty());
            } else { self.expander.set_hide_expander(node.children.as_ref().is_none_or(|s| s.n_items() == 0)); }
        }
    }
    fn row_factory(panel: Weak<Panel>, results: bool) -> gtk::SignalListItemFactory {
        let f = gtk::SignalListItemFactory::new();
        f.connect_setup(move |_, o| if let Some(li) = o.downcast_ref::<gtk::ListItem>() {
            let r = RowWidgets::new(panel.clone(), results);
            li.set_child(Some(&r.expander));
            let r2 = r.clone();
            li.connect_item_notify(move |li| r2.bind(li.item()));
            r.bind(li.item());
        });
        f.connect_teardown(|_, o| if let Some(li) = o.downcast_ref::<gtk::ListItem>() { li.set_child(None::<&gtk::Widget>); });
        f
    }
}

// ----- Panel state & lazy UI -----

struct PanelUi {
    page: gtk::Box,
    entry: gtk::SearchEntry,
    stack: gtk::Stack,
    tree_view: gtk::ListView,
    tree_model: gtk::TreeListModel,
    tree_selection: gtk::SingleSelection,
    root_store: gio::ListStore,
    results_view: gtk::ListView,
    results_store: gio::ListStore,
    results_selection: gtk::SingleSelection,
    follow_action: gio::SimpleAction,
}

type Inputs = (
    Vec<(PathBuf, std::sync::Weak<FileIndex>)>,
    Option<PathBuf>,
    Option<PathBuf>,
    u64,
);

#[derive(Default)]
struct PanelState {
    root_nodes: Vec<Rc<Node>>,
    hide_theorems: bool,
    hide_floats: bool,
    hide_files: bool,
    top_level: u8,
    marks: HashMap<*const Node, Vec<usize>>,
    match_color: String,
    filter_cache: Option<(Vec<Rc<Node>>, Vec<String>)>,
    signals: SignalGroup,
    root: Option<PathBuf>,
    inputs: Option<Inputs>,
    aux: Rc<AuxData>,
    aux_root: Option<PathBuf>,
    aux_gen: u64,
    aux_reading: bool,
    aux_stale: bool,
    aux_hint: Option<(PathBuf, PathBuf)>,
    by_file: HashMap<PathBuf, Vec<Rc<Node>>>,
    drifted: HashSet<PathBuf>,
    file_nodes: HashMap<PathBuf, Rc<Node>>,
    collapsed: HashSet<NodeKey>,
    dirty: bool,
    follow_pending: bool,
    expansion_pending: bool,
    expansions: Vec<(gtk::TreeListRow, Weak<Node>)>,
    observed: Vec<(Weak<Document>, Vec<ObserverId>)>,
    cursor: SignalGroup,
    stats: OutlineStats,
}

struct Panel {
    state: Weak<WindowState>,
    host: adw::Bin,
    ui: OnceCell<PanelUi>,
    st: RefCell<PanelState>,
    watch: RefCell<Option<glib::SourceId>>,
    quiet: Cell<u8>,
    scroll_debouncer: Debouncer,
    follow_coalescer: IdleCoalescer,
    expansion_coalescer: IdleCoalescer,
}

thread_local! { static PANELS: RefCell<Vec<Rc<Panel>>> = const { RefCell::new(Vec::new()) }; }

const MENU_SECTIONS: &[&[(&str, &str)]] = &[
    &[
        ("_Focus Active Chapter", "outline.focus-active-chapter"),
        ("_Expand All", "outline.expand-all"),
        ("_Collapse All", "outline.collapse-all"),
    ],
    &[
        ("Show _Theorems", "outline.show-theorems"),
        ("Show _Figures & Tables", "outline.show-floats"),
        ("Show _Included Files", "outline.show-files"),
    ],
    &[("_Follow Cursor", "outline.follow-cursor")],
];

compact! {
    fn panel_of(state: &WindowState) -> Option<Rc<Panel>> {
        PANELS.with_borrow(|ps| ps.iter().find(|p| p.state.upgrade().is_some_and(|s| std::ptr::eq(s.as_ref(), state))).cloned())
    }
    fn inputs_same(inp: &Inputs, idx: &ProjectIndex, active: Option<&Path>, br: Option<&Path>, ag: u64) -> bool {
        inp.3 == ag && inp.1.as_deref() == active && inp.2.as_deref() == br && inp.0.len() == idx.files.len()
            && inp.0.iter().zip(&idx.files).all(|((p, a), (q, b))| p == q && std::ptr::eq(a.as_ptr(), Arc::as_ptr(b)))
    }
    fn list_pane(model: &impl IsA<gio::ListModel>, auto: bool, factory: &gtk::SignalListItemFactory, a11y: &str) -> (gtk::SingleSelection, gtk::ListView, gtk::ScrolledWindow) {
        let sel = set!(gtk::SingleSelection::new(Some(model.upcast_ref::<gio::ListModel>().clone())); set_autoselect(auto), set_can_unselect(!auto));
        let view = set!(gtk::ListView::new(Some(sel.clone()), Some(factory.clone())); set_css_classes(&["navigation-sidebar"]));
        view.update_property(&[gtk::accessible::Property::Label(a11y)]);
        let sc = set!(gtk::ScrolledWindow::new(); set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true), set_child(Some(&view)));
        (sel, view, sc)
    }

    impl Panel {
        fn new(state: &Rc<WindowState>) -> Rc<Self> {
            let host = adw::Bin::new();
            let p = Rc::new(Self {
                state: Rc::downgrade(state), host: host.clone(), ui: OnceCell::new(),
                st: RefCell::new(PanelState { dirty: true, ..Default::default() }),
                watch: RefCell::new(None), quiet: Cell::new(0), scroll_debouncer: Debouncer::new(),
                follow_coalescer: IdleCoalescer::new(), expansion_coalescer: IdleCoalescer::new(),
            });
            host.connect_map(weak_cb!(&p, |p, _w| { p.ensure_ui(); p.on_mapped(); }));
            if let Some(build) = state.build.get() {
                build.connect_finished(weak_cb!(&p, |p, out| {
                    let root = p.state().and_then(|s| s.build.get()?.last_root());
                    { let mut st = p.st.borrow_mut(); st.aux_stale = true; st.aux_hint = root.zip(out.pdf.as_ref().map(|x| x.with_extension("aux"))); }
                    p.poke();
                }));
            }
            state.window.connect_destroy(weak_cb!(&p, |p, _w| p.teardown()));
            p
        }
        fn state(&self) -> Option<Rc<WindowState>> { self.state.upgrade() }
        fn shown(&self) -> bool {
            self.host.is_mapped() || self.state().is_some_and(|s| s.window.is_mapped() && s.sidebar.split.shows_sidebar() && s.sidebar.stack.visible_child_name().as_deref() == Some(PAGE_OUTLINE))
        }
        fn top_level(&self) -> u8 { match self.st.borrow().top_level { 0 => 2, t => t } }
        fn all_nodes(&self) -> Vec<Rc<Node>> { let mut all = Vec::new(); self.st.borrow().root_nodes.iter().for_each(|n| n.descendants(&mut all)); all }
        fn key_work(&self, started: Instant) { let d = started.elapsed(); let s = &mut self.st.borrow_mut().stats; s.key_calls += 1; s.key_time += d; s.max_key_call = s.max_key_call.max(d); }

        fn ensure_ui(self: &Rc<Self>) -> &PanelUi {
            if let Some(ui) = self.ui.get() { return ui; }
            install_css_once("outline", CSS);
            let root_store = gio::ListStore::new::<glib::BoxedAnyObject>();
            let tree_model = gtk::TreeListModel::new(root_store.clone(), false, true, |o| node_of(o).and_then(|n| n.children.clone()).map(|s| s.upcast()));
            let (tree_selection, tree_view, tree_sc) = list_pane(&tree_model, false, &row_factory(Rc::downgrade(self), false), "Outline");
            let results_store = gio::ListStore::new::<glib::BoxedAnyObject>();
            let (results_selection, results_view, res_sc) = list_pane(&results_store, true, &row_factory(Rc::downgrade(self), true), "Matching Rows");

            let stack = gtk::Stack::new();
            for (n, ic, t, d) in [
                ("empty", "view-list-bullet-symbolic", "No Outline", "Sections, theorems and figures of the project appear here."),
                ("none", "edit-find-symbolic", "No Matches", "No section, theorem, figure or file matches the filter."),
            ] { stack.add_named(&set!(adw::StatusPage::new(); set_icon_name(Some(ic)), set_title(t), set_description(Some(d)), set_css_classes(&["compact"]), set_vexpand(true)), Some(n)); }
            stack.add_named(&tree_sc, Some("tree")); stack.add_named(&res_sc, Some("results")); stack.set_visible_child_name("empty");

            let entry = set!(gtk::SearchEntry::new(); set_placeholder_text(Some("Filter Outline")), set_search_delay(60), set_hexpand(true), set_key_capture_widget(Some(&tree_view)));
            entry.update_property(&[gtk::accessible::Property::Label("Filter the outline")]);
            let menu = gio::Menu::new();
            for items in MENU_SECTIONS { let sec = gio::Menu::new(); items.iter().for_each(|(l, a)| sec.append(Some(l), Some(a))); menu.append_section(None, &sec); }
            let mbtn = set!(gtk::MenuButton::new(); set_icon_name("view-more-symbolic"), set_menu_model(Some(&menu)), set_tooltip_text(Some("Outline Options")), set_css_classes(&["flat"]), set_valign(gtk::Align::Center));
            mbtn.update_property(&[gtk::accessible::Property::Label("Outline options")]);
            let header = set!(gtk::Box::new(gtk::Orientation::Horizontal, 4); add_css_class("lemma-outline-header"), append(&entry), append(&mbtn));
            let page = set!(gtk::Box::new(gtk::Orientation::Vertical, 0); add_css_class("lemma-outline"), append(&header), append(&stack));
            let follow_action = gio::SimpleAction::new_stateful("follow-cursor", None, &self.state().is_none_or(|s| s.config.outline.follow_cursor).to_variant());
            let grp = gio::SimpleActionGroup::new();
            for (n, f) in [("focus-active-chapter", Panel::focus_active_chapter as fn(&Panel)), ("expand-all", Panel::expand_all), ("collapse-all", Panel::collapse_all)] {
                add_action(&grp, n, weak_cb!(self, |p| f(&p)));
            }
            follow_action.connect_activate(weak_cb!(self, |p, a, _param| {
                let on = !a.state().and_then(|s| s.get::<bool>()).unwrap_or(true);
                a.set_state(&on.to_variant());
                if let Some(s) = p.state()
                    && let Err(e) = s.edit_config_file(|t| lemma_config::set_value(t, "outline", "follow_cursor", lemma_config::ConfigValue::Bool(on)))
                {
                    tracing::info!("outline.follow_cursor not saved: {e}");
                    let mut cfg = (*s.config.get()).clone();
                    cfg.outline.follow_cursor = on;
                    s.set_config(Rc::new(cfg));
                }
                p.follow_soon();
            }));
            grp.add_action(&follow_action);
            for (n, set) in [("show-theorems", (|s: &mut PanelState, on| s.hide_theorems = !on) as fn(&mut PanelState, bool)), ("show-floats", |s, on| s.hide_floats = !on), ("show-files", |s, on| s.hide_files = !on)] {
                let a = gio::SimpleAction::new_stateful(n, None, &true.to_variant());
                a.connect_activate(weak_cb!(self, |p, a, _param| { let on = !a.state().and_then(|s| s.get::<bool>()).unwrap_or(true); a.set_state(&on.to_variant()); set(&mut p.st.borrow_mut(), on); p.sync(true); }));
                grp.add_action(&a);
            }
            page.insert_action_group("outline", Some(&grp));
            self.host.set_child(Some(&page));

            let _ = self.ui.set(PanelUi { page, entry, stack, tree_view, tree_model, tree_selection, root_store, results_view, results_store, results_selection, follow_action });
            let ui = self.ui.get().unwrap();

            if let Some(state) = self.state() {
                state.tab_view.connect_selected_page_notify(weak_cb!(self, |p, _tv| { if !p.shown() { p.st.borrow_mut().dirty = true; return; } p.track_active(); p.poke(); }));
                state.tab_view.connect_page_attached(weak_cb!(self, |p, _tv, _pg, _i| { if !p.shown() { p.st.borrow_mut().dirty = true; return; } p.observe_documents(); p.poke(); }));
                state.tab_view.connect_page_detached(weak_cb!(self, |p, _tv, _pg, _i| { if !p.shown() { p.st.borrow_mut().dirty = true; return; } p.observe_documents(); p.poke(); }));
                state.connect_root_changed(weak_cb!(self, |p, _s| p.poke()));
                state.connect_config_changed(weak_cb!(self, |p, s, _c| { if let Some(u) = p.ui.get() { u.follow_action.set_state(&s.config.outline.follow_cursor.to_variant()); } p.follow_soon(); }));
                self.track_active(); self.observe_documents();
            }
            ui.tree_view.connect_activate(weak_cb!(self, |p, _v, pos| if let Some(n) = p.tree_node_at(pos) { p.activate_node(&n); }));
            ui.results_view.connect_activate(weak_cb!(self, |p, _v, pos| if let Some(n) = p.ui.get().and_then(|u| u.results_store.item(pos)).as_ref().and_then(node_of) { p.activate_node(&n); }));
            let w = Rc::downgrade(self);
            on_key(&ui.tree_view, move |k, m| match w.upgrade() { Some(p) if !m.intersects(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::ALT_MASK) => p.tree_key(k), _ => glib::Propagation::Proceed });
            let ent = ui.entry.downgrade();
            on_key(&ui.results_view, move |k, m| if k == gtk::gdk::Key::Escape && m.is_empty() && let Some(e) = ent.upgrade() { e.grab_focus(); glib::Propagation::Stop } else { glib::Propagation::Proceed });
            ui.entry.connect_search_changed(weak_cb!(self, |p, _e| p.refilter()));
            ui.entry.connect_activate(weak_cb!(self, |p, _e| if let Some(n) = p.ui.get().and_then(|u| u.results_selection.selected_item()).as_ref().and_then(node_of) { p.activate_node(&n); }));
            ui.entry.connect_stop_search(weak_cb!(self, |p, e| if e.text().is_empty() { if let Some(ed) = p.state().and_then(|s| s.active_editor()) { ed.view().grab_focus(); } } else { e.set_text(""); }));
            let w = Rc::downgrade(self);
            on_key(&ui.entry, move |key, _| {
                let step = match key { gtk::gdk::Key::Down | gtk::gdk::Key::KP_Down => 1, gtk::gdk::Key::Up | gtk::gdk::Key::KP_Up => -1, _ => return glib::Propagation::Proceed };
                let p = some_or!(w.upgrade(), glib::Propagation::Proceed);
                let u = some_or!(p.ui.get(), glib::Propagation::Proceed);
                if u.entry.text().trim().is_empty() {
                    if step > 0 && u.tree_model.n_items() > 0 {
                        let sel = u.tree_selection.selected();
                        u.tree_view.scroll_to(if sel < u.tree_model.n_items() { sel } else { 0 }, gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT, None);
                        return glib::Propagation::Stop;
                    }
                    return glib::Propagation::Proceed;
                }
                p.move_result(step); glib::Propagation::Stop
            });

            let style = adw::StyleManager::default();
            {
                let mut st = self.st.borrow_mut();
                st.signals.push(&style, style.connect_dark_notify(weak_cb!(self, |p, _sm| p.restyle_filter_results())));
                st.signals.push(&style, style.connect_accent_color_notify(weak_cb!(self, |p, _sm| p.restyle_filter_results())));
            }
            ui
        }

        fn on_mapped(self: &Rc<Self>) {
            self.track_active(); self.observe_documents();
            self.st.borrow_mut().dirty = false;
            self.sync(false);
            self.poke();
            self.follow_soon();
        }
        fn teardown(&self) {
            if let Some(id) = self.watch.take() { id.remove(); }
            self.scroll_debouncer.cancel(); self.follow_coalescer.cancel(); self.expansion_coalescer.cancel();
            let mut st = self.st.borrow_mut();
            st.signals.clear(); st.cursor.clear();
            for (d, ids) in std::mem::take(&mut st.observed) { if let Some(d) = d.upgrade() { ids.into_iter().for_each(|id| d.disconnect(id)); } }
            drop(st);
            PANELS.with_borrow_mut(|ps| ps.retain(|p| !std::ptr::eq(p.as_ref(), self)));
        }
        fn track_active(self: &Rc<Self>) {
            self.st.borrow_mut().cursor.clear();
            if let Some(ed) = self.state().and_then(|s| s.active_editor()) {
                let buf = ed.buffer().clone();
                let id = buf.connect_cursor_position_notify(weak_cb!(self, |p, _b| if p.shown() { let t = Instant::now(); p.follow_soon(); p.key_work(t); }));
                self.st.borrow_mut().cursor.push(&buf, id);
            }
            self.follow_soon();
        }
        fn observe_documents(self: &Rc<Self>) {
            let state = some_or!(self.state());
            let open: Vec<DocRef> = state.editors().iter().map(|e| e.document().clone()).collect();
            let mut st = self.st.borrow_mut();
            st.observed.retain(|(d, ids)| match d.upgrade() {
                Some(d) if open.iter().any(|o| Rc::ptr_eq(o, &d)) => true,
                Some(d) => { ids.iter().for_each(|id| d.disconnect(*id)); false }
                None => false,
            });
            for doc in open {
                if st.observed.iter().any(|(d, _)| d.upgrade().is_some_and(|d| Rc::ptr_eq(&d, &doc))) { continue; }
                let key = doc.path().to_path_buf();
                let c = doc.connect_changed(weak_cb!(self, |p, _d, _e, _o| {
                    if !p.shown() { p.st.borrow_mut().dirty = true; return; }
                    let t = Instant::now(); p.poke(); p.key_work(t);
                }));
                let l = doc.connect_lines_changed(weak_cb!(self, |p, first, rem, add| {
                    if rem == add { return; }
                    let t = Instant::now(); p.shift_lines(&key, first, rem, add); p.key_work(t);
                }));
                st.observed.push((Rc::downgrade(&doc), vec![c, l]));
            }
        }
        fn shift_lines(&self, path: &Path, first: u32, rem: u32, add: u32) {
            let mut st = self.st.borrow_mut();
            let nodes = some_or!(st.by_file.get(path));
            let shift = |l: u32| if l < first { l } else if l >= first + rem { l + add - rem } else { l.min(first + add.saturating_sub(1)) };
            let mut drifted = false;
            for n in nodes {
                let (l, el) = (n.line.get(), n.end_line.get());
                n.line.set(shift(l)); n.end_line.set(el.map(shift));
                drifted |= (l >= first && l < first + rem) || el.is_some_and(|e| e >= first && e < first + rem);
            }
            if drifted { st.drifted.insert(path.to_path_buf()); }
        }
        fn poke(self: &Rc<Self>) {
            self.quiet.set(0);
            if !self.shown() { self.st.borrow_mut().dirty = true; return; }
            if self.watch.borrow().is_some() { return; }
            let w = Rc::downgrade(self);
            let id = glib::timeout_add_local(WATCH_INTERVAL, move || {
                let Some(p) = w.upgrade() else { return glib::ControlFlow::Break };
                if p.tick() { glib::ControlFlow::Continue } else { p.watch.replace(None); glib::ControlFlow::Break }
            });
            self.watch.replace(Some(id));
        }
        fn tick(self: &Rc<Self>) -> bool {
            let state = some_or!(self.state(), false);
            if !self.shown() { self.st.borrow_mut().dirty = true; return false; }
            if self.sync(false) { self.quiet.set(0); }
            if completion::index_busy(&state) || self.st.borrow().aux_reading { self.quiet.set(0); return true; }
            let q = self.quiet.get() + 1;
            self.quiet.set(q);
            q < QUIET_TICKS
        }
        fn sync(self: &Rc<Self>, force: bool) -> bool {
            let state = some_or!(self.state(), false);
            if !force && !self.shown() { self.st.borrow_mut().dirty = true; return false; }
            let ui = self.ensure_ui();
            if self.st.borrow().aux_stale { self.read_aux_now(); }
            let (active, br) = (state.active_editor().map(|e| e.document().path().to_path_buf()), state.build.get().and_then(|b| b.root()));
            let index = state.workspace.index.borrow();
            let busy = completion::index_busy(&state);
            let (ag, unchanged, drifted, cur_root, aux_root, aux_rc) = {
                let st = self.st.borrow();
                let u = st.inputs.as_ref().is_some_and(|i| inputs_same(i, &index, active.as_deref(), br.as_deref(), st.aux_gen));
                (st.aux_gen, u, !st.drifted.is_empty() && !busy, st.root.clone(), st.aux_root.clone(), st.aux.clone())
            };
            if !force && unchanged && !drifted { return false; }
            let root = if force { cur_root } else { find_root(&index, active.as_deref(), br.as_deref(), cur_root.as_deref()) };
            let root_changed = !force && root != aux_root;
            let started = Instant::now();
            let (entries, top, labels) = match &root {
                Some(r) => { let empty = AuxData::default(); let (es, t, ls) = build_outline_full(&index, r, if root_changed { &empty } else { &aux_rc }); (self.filter_entries(es), t, ls) }
                None => (Vec::new(), 2, LabelMap::new()),
            };
            let built = started.elapsed();
            let can_skip = !force && !root_changed && { let st = self.st.borrow(); st.inputs.is_some() && trees_match(&st.root_nodes, &entries, &labels) };
            let snap: Inputs = (index.files.iter().map(|(p, f)| (p.clone(), Arc::downgrade(f))).collect(), active, br, ag);
            drop(index);
            if can_skip {
                let mut st = self.st.borrow_mut();
                st.inputs = Some(snap);
                if !busy { st.drifted.clear(); }
                if !unchanged { st.stats.line_shifts += 1; }
                return false;
            }
            let (top_changed, mut roots) = {
                let mut st = self.st.borrow_mut();
                st.inputs = Some(snap); st.root = root.clone();
                if root_changed { st.aux_root = root; st.aux = Rc::new(AuxData::default()); }
                if !busy { st.drifted.clear(); }
                st.filter_cache = None;
                let prev = if st.top_level == 0 { 2 } else { st.top_level };
                st.top_level = top;
                (top != prev, std::mem::take(&mut st.root_nodes))
            };
            if root_changed { self.read_aux_now(); }
            let mut diff = (&labels, Vec::new(), 0u64);
            self.sync_children(None, &ui.root_store, &mut roots, &entries, &mut diff);
            let empty = roots.is_empty();
            self.st.borrow_mut().root_nodes = roots;
            self.index_nodes();
            if top_changed { self.all_nodes().iter().for_each(|n| n.refresh_rows()); }
            self.collapse_remembered(&diff.1);
            if ui.entry.text().trim().is_empty() { ui.stack.set_visible_child_name(if empty { "empty" } else { "tree" }); } else { self.refilter(); }
            let spent = started.elapsed();
            { let s = &mut self.st.borrow_mut().stats; s.syncs += 1; s.nodes_created += diff.1.len() as u64; s.nodes_updated += diff.2; s.last_sync = spent; s.last_build = built; s.max_sync = s.max_sync.max(spent); }
            self.follow_soon();
            true
        }
        fn read_aux_now(self: &Rc<Self>) {
            let state = some_or!(self.state());
            let (root, hint) = {
                let mut st = self.st.borrow_mut();
                if st.aux_reading { st.aux_stale = true; return; }
                st.aux_stale = false;
                let root = some_or!(st.aux_root.clone());
                let hint = st.aux_hint.clone().filter(|(b, _)| *b == root).map(|(_, a)| a);
                st.aux_reading = true;
                (root, hint)
            };
            let (cands, fb, w) = (aux_candidates(&root, &state.config.build.outdir, hint.as_deref()), root.parent().unwrap_or(Path::new("/")).to_path_buf(), Rc::downgrade(self));
            glib::spawn_future_local(async move {
                let read = gio::spawn_blocking(move || read_aux(&cands, &fb)).await;
                let p = some_or!(w.upgrade());
                let stale = {
                    let mut st = p.st.borrow_mut();
                    st.aux_reading = false;
                    if st.aux_root.as_ref() == Some(&root) {
                        let aux = read.ok().flatten().map(|(_, a)| a).unwrap_or_default();
                        if *st.aux != aux || st.aux_gen == 0 { st.aux = Rc::new(aux); st.aux_gen += 1; }
                        st.stats.aux_reads += 1;
                    }
                    st.aux_stale
                };
                if stale { p.read_aux_now(); }
                if p.shown() { p.sync(false); }
                p.poke();
            });
        }
        fn filter_entries(&self, es: Vec<Entry>) -> Vec<Entry> {
            let (ht, hfl, hfi) = { let s = self.st.borrow(); (s.hide_theorems, s.hide_floats, s.hide_files) };
            if !ht && !hfl && !hfi { return es; }
            fn go(es: Vec<Entry>, ht: bool, hfl: bool, hfi: bool) -> Vec<Entry> {
                let mut out = Vec::with_capacity(es.len());
                for mut e in es {
                    match e.kind {
                        EntryKind::Theorem if ht => {}
                        EntryKind::Float if hfl => {}
                        EntryKind::File if hfi => out.extend(go(e.children, ht, hfl, hfi)),
                        _ => { e.children = go(e.children, ht, hfl, hfi); out.push(e); }
                    }
                }
                out
            }
            go(es, ht, hfl, hfi)
        }
        fn sync_children(&self, parent: Option<&Rc<Node>>, store: &gio::ListStore, nodes: &mut Vec<Rc<Node>>, new: &[Entry], diff: &mut (&LabelMap, Vec<Rc<Node>>, u64)) {
            let (old, mut pre, mut suf) = (nodes.clone(), 0, 0);
            while pre < old.len() && pre < new.len() && old[pre].same(&new[pre]) { pre += 1; }
            while suf < old.len() - pre && suf < new.len() - pre && old[old.len() - 1 - suf].same(&new[new.len() - 1 - suf]) { suf += 1; }
            let (om, nm) = (pre..old.len() - suf, pre..new.len() - suf);
            let mut kept: Vec<_> = old[..pre].iter().cloned().zip(&new[..pre]).collect();
            if om.len() == nm.len() && old[om.clone()].iter().zip(&new[nm.clone()]).all(|(o, n)| o.same_shape(n)) {
                kept.extend(old[om].iter().cloned().zip(&new[nm]));
            } else {
                let wp = parent.map_or_else(Weak::new, Rc::downgrade);
                let fresh: Vec<_> = new[nm].iter().map(|e| Node::new(e, diff.0, wp.clone(), &mut diff.1)).collect();
                *nodes = old[..pre].iter().chain(&fresh).chain(&old[old.len() - suf..]).cloned().collect();
                let objs: Vec<_> = fresh.iter().map(|n| glib::BoxedAnyObject::new(n.clone())).collect();
                store.splice(u32::try_from(pre).unwrap_or(u32::MAX), u32::try_from(om.len()).unwrap_or(u32::MAX), &objs);
            }
            kept.extend(old[old.len() - suf..].iter().cloned().zip(&new[new.len() - suf..]));
            for (node, entry) in kept {
                node.line.set(entry.line); node.end_line.set(entry.end_line);
                if !node.data_matches(entry, diff.0) {
                    let old_k = node.key();
                    let mut flat = entry.clone(); flat.children = Vec::new();
                    node.entry.replace(flat);
                    node.label.replace(diff.0.get(&(entry.path.clone(), entry.kind, entry.line)).cloned());
                    diff.2 += 1;
                    let new_k = node.key();
                    { let mut st = self.st.borrow_mut(); if old_k != new_k && st.collapsed.remove(&old_k) { st.collapsed.insert(new_k); } st.marks.remove(&Rc::as_ptr(&node)); }
                    node.refresh_rows();
                }
                if let Some(st) = &node.children { let mut kids = node.child_nodes.take(); self.sync_children(Some(&node), st, &mut kids, &entry.children, diff); node.child_nodes.replace(kids); }
            }
        }
        fn index_nodes(&self) {
            let (mut by_file, mut files) = (HashMap::<PathBuf, Vec<Rc<Node>>>::new(), HashMap::new());
            for n in self.all_nodes() {
                let (k, p) = { let e = n.entry.borrow(); (e.kind, e.path.clone()) };
                if k == EntryKind::File { files.insert(p, n); } else { by_file.entry(p).or_default().push(n); }
            }
            by_file.values_mut().for_each(|v| v.sort_by_key(|n| n.line.get()));
            let mut st = self.st.borrow_mut(); st.by_file = by_file; st.file_nodes = files;
        }
        fn visible_row(&self, node: &Rc<Node>) -> Option<(gtk::TreeListRow, Rc<Node>)> {
            let ui = self.ui.get()?;
            let mut chain = vec![node.clone()];
            while let Some(p) = chain.last().and_then(|n| n.parent.borrow().upgrade()) { chain.push(p); }
            chain.reverse();
            let (mut row, mut shown): (Option<gtk::TreeListRow>, Option<Rc<Node>>) = (None, None);
            for (d, n) in chain.iter().enumerate() {
                let idx = if d == 0 { self.st.borrow().root_nodes.iter().position(|s| Rc::ptr_eq(s, n))? } else { chain[d - 1].child_nodes.borrow().iter().position(|s| Rc::ptr_eq(s, n))? };
                let next = match &row { None => ui.tree_model.child_row(u32::try_from(idx).ok()?), Some(p) if p.is_expanded() => p.child_row(u32::try_from(idx).ok()?), Some(_) => break };
                let Some(next) = next else { break };
                row = Some(next); shown = Some(n.clone());
            }
            Some((row?, shown?))
        }
        fn row_of(&self, node: &Rc<Node>) -> Option<gtk::TreeListRow> { self.visible_row(node).filter(|(_, s)| Rc::ptr_eq(s, node)).map(|(r, _)| r) }
        fn tree_node_at(&self, pos: u32) -> Option<Rc<Node>> { node_of(&self.ui.get()?.tree_model.row(pos)?.item()?) }
        fn expansion_notified(self: &Rc<Self>, row: &gtk::TreeListRow, node: &Rc<Node>) {
            { let mut st = self.st.borrow_mut(); st.expansions.push((row.clone(), Rc::downgrade(node))); st.expansion_pending = true; }
            self.expansion_coalescer.schedule(glib::Priority::HIGH, weak_cb!(self, |p| {
                let items = { let mut st = p.st.borrow_mut(); st.expansion_pending = false; std::mem::take(&mut st.expansions) };
                let ui = some_or!(p.ui.get());
                for (r, n) in items { if ui.tree_model.row(r.position()).is_some_and(|x| x == r) && let Some(n) = n.upgrade() { p.record_expansion(&n, r.is_expanded()); } }
            }));
        }
        fn record_expansion(&self, node: &Rc<Node>, expanded: bool) {
            let key = node.key();
            if expanded {
                self.st.borrow_mut().collapsed.remove(&key);
                let mut below = Vec::new();
                node.child_nodes.borrow().iter().for_each(|c| c.descendants(&mut below));
                self.collapse_remembered(&below);
            } else { self.st.borrow_mut().collapsed.insert(key); }
        }
        fn collapse_remembered(&self, nodes: &[Rc<Node>]) {
            let col = self.st.borrow().collapsed.clone();
            if col.is_empty() { return; }
            for n in nodes { if col.contains(&n.key()) && let Some(r) = self.row_of(n) && r.is_expandable() && r.is_expanded() { r.set_expanded(false); } }
        }
        fn expand_all(&self) {
            let ui = some_or!(self.ui.get());
            self.st.borrow_mut().collapsed.clear();
            let mut pos = 0;
            while let Some(r) = ui.tree_model.row(pos) { if r.is_expandable() && !r.is_expanded() { r.set_expanded(true); } pos += 1; }
        }
        fn collapse_matching(&self, keep: impl Fn(&Rc<Node>) -> bool) {
            let ui = some_or!(self.ui.get());
            let all = self.all_nodes();
            {
                let mut st = self.st.borrow_mut();
                for n in &all { if n.children.as_ref().is_some_and(|s| s.n_items() > 0) { if keep(n) { st.collapsed.remove(&n.key()); } else { st.collapsed.insert(n.key()); } } }
            }
            let mut pos = ui.tree_model.n_items();
            while pos > 0 {
                pos -= 1;
                if let Some(r) = ui.tree_model.row(pos) && r.is_expandable() && r.item().as_ref().and_then(node_of).is_some_and(|n| !keep(&n)) { r.set_expanded(false); }
            }
        }
        fn collapse_all(&self) { self.collapse_matching(|_| false); }
        fn focus_active_chapter(&self) {
            let (ui, ed) = (some_or!(self.ui.get()), some_or!(self.state().and_then(|s| s.active_editor())));
            let doc = ed.document();
            let target = some_or!(self.node_at(doc.path(), doc.line_index().line_of(ed.cursor_offset())));
            if !ui.entry.text().is_empty() { ui.entry.set_text(""); }
            let mut anc = vec![target.clone()];
            while let Some(p) = anc.last().and_then(|n| n.parent.borrow().upgrade()) { anc.push(p); }
            for n in anc.iter().rev() { if let Some(r) = self.row_of(n) && r.is_expandable() { r.set_expanded(true); } }
            self.collapse_matching(|n| anc.iter().any(|a| Rc::ptr_eq(a, n)));
            if let Some(r) = self.row_of(&target) { ui.tree_selection.set_selected(r.position()); ui.tree_view.scroll_to(r.position(), gtk::ListScrollFlags::NONE, None); }
        }
        fn tree_key(&self, key: gtk::gdk::Key) -> glib::Propagation {
            let ui = some_or!(self.ui.get(), glib::Propagation::Proceed);
            let pos = ui.tree_selection.selected();
            let row = some_or!((pos != gtk::INVALID_LIST_POSITION).then(|| ui.tree_model.row(pos)).flatten(), glib::Propagation::Proceed);
            let flags = gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT;
            match key {
                gtk::gdk::Key::Left | gtk::gdk::Key::KP_Left => {
                    if row.is_expandable() && row.is_expanded() && row.children().is_some_and(|c| c.n_items() > 0) { row.set_expanded(false); } else if let Some(p) = row.parent() { ui.tree_view.scroll_to(p.position(), flags, None); } else { return glib::Propagation::Proceed; }
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::Right | gtk::gdk::Key::KP_Right => {
                    if row.is_expandable() && !row.is_expanded() { row.set_expanded(true); } else if row.is_expandable() && let Some(c) = row.child_row(0) { ui.tree_view.scroll_to(c.position(), flags, None); } else { return glib::Propagation::Proceed; }
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        }
        fn follow_soon(self: &Rc<Self>) {
            if !self.shown() { return; }
            self.st.borrow_mut().follow_pending = true;
            self.follow_coalescer.schedule(glib::Priority::DEFAULT_IDLE, weak_cb!(self, |p| { p.st.borrow_mut().follow_pending = false; p.follow(); }));
        }
        fn follow(self: &Rc<Self>) {
            let (ui, state) = (some_or!(self.ui.get()), some_or!(self.state()));
            if !self.shown() { return; }
            if !state.config.outline.follow_cursor { ui.tree_selection.set_selected(gtk::INVALID_LIST_POSITION); return; }
            if !ui.entry.text().trim().is_empty() || ui.tree_view.has_focus() { return; }
            let target = state.active_editor().and_then(|ed| {
                let doc = ed.document();
                self.node_at(doc.path(), doc.line_index().line_of(ed.cursor_offset()))
            }).and_then(|n| self.visible_row(&n).map(|(r, _)| r.position()));
            let Some(pos) = target else { ui.tree_selection.set_selected(gtk::INVALID_LIST_POSITION); return; };
            if ui.tree_selection.selected() == pos { return; }
            ui.tree_selection.set_selected(pos);
            let w = Rc::downgrade(self);
            self.scroll_debouncer.trigger(FOLLOW_SCROLL_DELAY, move || {
                if let Some(p) = w.upgrade() && let Some(u) = p.ui.get() {
                    let sel = u.tree_selection.selected();
                    if sel != gtk::INVALID_LIST_POSITION && sel < u.tree_model.n_items() && !u.tree_view.has_focus() {
                        let t0 = Instant::now();
                        u.tree_view.scroll_to(sel, gtk::ListScrollFlags::NONE, None);
                        let dt = t0.elapsed();
                        let mut st = p.st.borrow_mut();
                        st.stats.scrolls += 1;
                        st.stats.max_scroll = st.stats.max_scroll.max(dt);
                    }
                }
            });
        }
        fn node_at(&self, path: &Path, line: u32) -> Option<Rc<Node>> {
            let st = self.st.borrow();
            if let Some(nodes) = st.by_file.get(path) {
                for n in nodes[..nodes.partition_point(|n| n.line.get() <= line)].iter().rev() { if n.end_line.get().is_none_or(|e| line <= e) { return Some(n.clone()); } }
            }
            st.file_nodes.get(path).cloned()
        }
        fn activate_node(&self, node: &Rc<Node>) {
            let state = some_or!(self.state());
            let (path, find) = { let e = node.entry.borrow(); (e.path.clone(), e.find.clone()) };
            let target = GotoTarget::Line { path, line: node.line.get(), find };
            glib::spawn_future_local(async move {
                match goto::navigate(&state, target).await {
                    Ok(()) => state.sidebar.dismiss_overlay(),
                    Err(e) => state.toast(&e),
                }
            });
        }
        fn rel_path(&self, path: &Path) -> String { self.st.borrow().root.as_deref().and_then(Path::parent).and_then(|d| path.strip_prefix(d).ok()).unwrap_or(path).display().to_string() }
        fn describe_location(&self, node: &Node) -> String { let e = node.entry.borrow(); let rel = self.rel_path(&e.path); if e.kind == EntryKind::File { rel } else { format!("{rel}, line {}", node.line.get() + 1) } }
        fn describe_context(&self, node: &Node) -> String {
            let (mut parts, mut cur) = (Vec::new(), node.parent.borrow().upgrade());
            while let Some(p) = cur {
                { let e = p.entry.borrow(); if e.kind == EntryKind::Heading { let t = e.text(); if !t.is_empty() { parts.push(t); } } }
                cur = p.parent.borrow().upgrade();
            }
            parts.reverse();
            let e = node.entry.borrow();
            if e.kind != EntryKind::File && self.st.borrow().root.as_deref() != Some(e.path.as_path()) { parts.push(self.rel_path(&e.path)); }
            parts.join(" › ")
        }
        fn update_match_color(&self) {
            let c = adw::StyleManager::default().accent_color_rgba();
            self.st.borrow_mut().match_color = format!("#{:02x}{:02x}{:02x}", (c.red() * 255.0).round() as u8, (c.green() * 255.0).round() as u8, (c.blue() * 255.0).round() as u8);
        }
        fn restyle_filter_results(&self) {
            let ui = some_or!(self.ui.get());
            self.update_match_color();
            for i in 0..ui.results_store.n_items() { if let Some(n) = ui.results_store.item(i).as_ref().and_then(node_of) { n.refresh_rows(); } }
        }
        fn refilter(&self) {
            let ui = some_or!(self.ui.get());
            let q = ui.entry.text();
            let q = q.trim();
            if q.is_empty() {
                let empty = { let mut st = self.st.borrow_mut(); st.marks.clear(); st.root_nodes.is_empty() };
                ui.results_store.remove_all(); ui.stack.set_visible_child_name(if empty { "empty" } else { "tree" }); return;
            }
            self.update_match_color();
            if self.st.borrow().filter_cache.is_none() {
                let nodes = self.all_nodes();
                let hays = nodes.iter().map(|n| {
                    let (e, lbl) = (n.entry.borrow(), n.label.borrow());
                    let (num, title) = (e.number_text(), e.title_text());
                    let base = if num.is_empty() { title } else { format!("{num} {title}") };
                    match lbl.as_deref() { Some(l) if !l.is_empty() => format!("{base} {l}"), _ => base }
                }).collect();
                self.st.borrow_mut().filter_cache = Some((nodes, hays));
            }
            let cfg = frizbee::Config { max_typos: Some(0), ..frizbee::Config::default() };
            let (mut matcher, ascii) = (frizbee::Matcher::new(q, &cfg), q.is_ascii());
            let (mut marks, mut objs) = (HashMap::new(), Vec::new());
            if let Some((nodes, hays)) = &self.st.borrow().filter_cache {
                for m in matcher.match_list_indices(hays).into_iter().take(MAX_RESULTS) {
                    let Some(node) = nodes.get(m.index as usize) else { continue };
                    let mut pos: Vec<usize> = if ascii { m.indices.iter().map(|&i| i as usize).collect() } else {
                        let ch: Vec<usize> = hays[m.index as usize].char_indices().map(|(b, _)| b).collect();
                        m.indices.iter().filter_map(|&i| ch.get(i as usize).copied()).collect()
                    };
                    pos.sort_unstable();
                    marks.insert(Rc::as_ptr(node), pos);
                    objs.push(glib::BoxedAnyObject::new(node.clone()));
                }
            }
            self.st.borrow_mut().marks = marks;
            ui.results_store.splice(0, ui.results_store.n_items(), &objs);
            if !objs.is_empty() { ui.results_selection.set_selected(0); ui.results_view.scroll_to(0, gtk::ListScrollFlags::NONE, None); ui.stack.set_visible_child_name("results"); }
            else { ui.stack.set_visible_child_name("none"); }
        }
        fn move_result(&self, step: i64) {
            let ui = some_or!(self.ui.get());
            let n = i64::from(ui.results_store.n_items());
            if n == 0 { return; }
            let cur = ui.results_selection.selected();
            let next = if cur == gtk::INVALID_LIST_POSITION { if step > 0 { 0 } else { n - 1 } } else { (i64::from(cur) + step).rem_euclid(n) } as u32;
            ui.results_selection.set_selected(next); ui.results_view.scroll_to(next, gtk::ListScrollFlags::NONE, None);
        }
    }
}

// ----- Public facade -----

compact! {
    pub fn install(state: &Rc<WindowState>) {
        let panel = Panel::new(state);
        state.sidebar.outline.set_child(Some(&panel.host));
        PANELS.with_borrow_mut(|ps| { ps.retain(|p| p.state.strong_count() > 0); ps.push(panel); });
        add_action(&state.window, "show-outline", weak_cb!(state, |s| { s.sidebar.show_page(PAGE_OUTLINE); if let Some(p) = panel_of(&s) { p.ensure_ui().entry.grab_focus(); } }));
        crate::app::describe_action("win.show-outline", "Show Outline", crate::app::ShortcutGroup::Navigation, None);
    }
    pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
        use crate::testmode::wait_until;
        state.sidebar.show_page(PAGE_OUTLINE);
        completion::refresh_project(&state);
        let timeout = Duration::from_secs(15);
        wait_until(timeout, "the outline", || is_settled(&state) && !rows(&state).is_empty()).await?;
        let panel = panel_of(&state).ok_or("the outline page is not installed")?;
        let (all, root) = (panel.all_nodes(), panel.st.borrow().root.clone());
        let thm = all.iter()
            .filter(|n| { let e = n.entry.borrow(); e.kind == EntryKind::Theorem && Some(&e.path) == root.as_ref() })
            .find(|n| { let e = n.entry.borrow(); e.number.is_some() && !e.title.is_empty() })
            .or_else(|| all.iter().find(|n| n.entry.borrow().kind == EntryKind::Theorem)).cloned();
        if let Some(t) = thm {
            let path = t.entry.borrow().path.clone();
            goto::navigate(&state, GotoTarget::Line { path, line: t.line.get() + 1, find: None }).await?;
        }
        state.sidebar.show_page(PAGE_OUTLINE);
        if let Ok(f) = std::env::var("LEMMA_DEMO_FILTER") { set_filter(&state, &f); }
        wait_until(timeout, "the outline to follow the cursor", || is_settled(&state) && selected_row(&state).is_some()).await
    }
    fn find_node(state: &WindowState, text: &str) -> Option<(Rc<Panel>, Rc<Node>)> { let p = panel_of(state)?; Some((p.clone(), p.all_nodes().into_iter().find(|n| n.entry.borrow().text() == text)?)) }
    pub fn rows(state: &WindowState) -> Vec<String> {
        let p = some_or!(panel_of(state), Vec::new());
        let ui = p.ensure_ui();
        (0..ui.tree_model.n_items()).filter_map(|i| { let r = ui.tree_model.row(i)?; Some(format!("{}{}", "  ".repeat(r.depth() as usize), node_of(&r.item()?)?.entry.borrow().text())) }).collect()
    }
    pub fn tree_text(state: &WindowState) -> String {
        fn walk(ns: &[Rc<Node>], d: usize, out: &mut String) { for n in ns { out.push_str(&format!("{}{}\n", "  ".repeat(d), n.entry.borrow().text())); walk(&n.child_nodes.borrow(), d + 1, out); } }
        let mut out = String::new();
        if let Some(p) = panel_of(state) { walk(&p.st.borrow().root_nodes, 0, &mut out); }
        out
    }
    pub fn selected_row(state: &WindowState) -> Option<String> { let p = panel_of(state)?; p.tree_node_at(p.ensure_ui().tree_selection.selected()).map(|n| n.entry.borrow().text()) }
    pub fn activate_row(state: &WindowState, text: &str) -> bool { find_node(state, text).map(|(p, n)| p.activate_node(&n)).is_some() }
    pub fn activate_position(state: &WindowState, position: u32) -> bool { let p = some_or!(panel_of(state), false); p.ensure_ui().tree_view.emit_by_name::<()>("activate", &[&position]); true }
    pub fn focus_row(state: &WindowState, text: &str) -> bool { let (p, n) = some_or!(find_node(state, text), false); let r = some_or!(p.row_of(&n), false); p.ensure_ui().tree_view.scroll_to(r.position(), gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT, None); true }
    pub fn set_expanded(state: &WindowState, text: &str, expanded: bool) -> bool { let (p, n) = some_or!(find_node(state, text), false); let r = some_or!(p.row_of(&n).filter(|r| r.is_expandable()), false); r.set_expanded(expanded); p.record_expansion(&n, expanded); true }
    pub fn is_expanded(state: &WindowState, text: &str) -> Option<bool> { let (p, n) = find_node(state, text)?; p.row_of(&n).map(|r| r.is_expanded()) }
    pub fn set_filter(state: &WindowState, text: &str) { if let Some(p) = panel_of(state) { p.ensure_ui().entry.set_text(text); p.refilter(); } }
    pub fn filter_results(state: &WindowState) -> (Vec<String>, Option<usize>) {
        let p = some_or!(panel_of(state), (Vec::new(), None));
        let ui = p.ensure_ui();
        let rs = (0..ui.results_store.n_items()).filter_map(|i| node_of(&ui.results_store.item(i)?).map(|n| n.entry.borrow().text())).collect();
        let sel = ui.results_selection.selected();
        (rs, (sel != gtk::INVALID_LIST_POSITION).then_some(sel as usize))
    }
    pub fn activate_filter(state: &WindowState) { if let Some(p) = panel_of(state) { p.ensure_ui().entry.emit_by_name::<()>("activate", &[]); } }
    pub fn page_state(state: &WindowState) -> Option<String> { panel_of(state)?.ensure_ui().stack.visible_child_name().map(Into::into) }
    pub fn refresh(state: &WindowState) { if let Some(p) = panel_of(state) { p.poke(); p.sync(false); } }
    pub fn is_settled(state: &WindowState) -> bool {
        let p = some_or!(panel_of(state), false);
        let (busy_aux, cur, drifted, pending) = {
            let st = p.st.borrow();
            let (act, br) = (state.active_editor().map(|e| e.document().path().to_path_buf()), state.build.get().and_then(|b| b.root()));
            let cur = st.inputs.as_ref().is_some_and(|i| inputs_same(i, &state.workspace.index.borrow(), act.as_deref(), br.as_deref(), st.aux_gen));
            (st.aux_reading || st.aux_stale, cur, !st.drifted.is_empty(), st.follow_pending || st.expansion_pending)
        };
        if completion::index_busy(state) || busy_aux { return false; }
        if !cur || drifted { p.poke(); return false; }
        !pending && !p.scroll_debouncer.is_pending()
    }
    pub fn stats(state: &WindowState) -> OutlineStats { panel_of(state).map(|p| p.st.borrow().stats).unwrap_or_default() }
    pub fn root(state: &WindowState) -> Option<PathBuf> { panel_of(state).and_then(|p| p.st.borrow().root.clone()) }
    pub fn page(state: &WindowState) -> Option<gtk::Widget> { panel_of(state).map(|p| p.ensure_ui().page.clone().upcast()) }
    pub fn row_line(state: &WindowState, text: &str) -> Option<u32> { find_node(state, text).map(|(_, n)| n.line.get()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_syntax::index_file;
    compact! {
        fn cl(k: &str, n: Option<&str>, t: &str) -> ContentsLine { ContentsLine { kind: k.into(), number: n.map(Into::into), title: t.into() } }
        #[test]
        fn aux_titles_and_alignment() {
            let mut a = AuxData::default();
            parse_aux_text(concat!(
                r"\@writefile{toc}{\contentsline {part}{I\hspace {1em}Foo}{1}{part.1}}", "\n",
                r"\@writefile{toc}{\contentsline {section}{\tocsection {Appendix}{A}{App}}{1}{}}", "\n",
                r"\@writefile{toc}{\contentsline {section}{\nonumberline Added}{1}{}}", "\n",
                r"\@writefile{lof}{\contentsline {figure}{\numberline {1}{\ignorespaces Cap}}{1}{}}", "\n",
                r"\newlabel{sec:i}{{1.1}{3}{}{}{}}", "\n",
            ), &mut a, &mut |_| None);
            assert_eq!(a.toc, vec![cl("part", Some("I"), "Foo"), cl("section", Some("A"), "App"), cl("section", None, "Added")]);
            assert_eq!((a.lof, a.labels["sec:i"].0.as_str()), (vec![cl("figure", Some("1"), "Cap")], "1.1"));
            for (raw, want) in [
                (r"Poincar\'e duality", "Poincare\u{301} duality"),
                (r"The \emph{Yoneda} lemma", "The Yoneda lemma"),
                (r"\texorpdfstring{$\pi_1$}{pi1} ``a''~\&~b", "pi1 “a” & b"),
                (r"$\{x\}$--$y$", r"$\{x\}$–$y$"),
            ] { assert_eq!(pretty_title(raw), want); }
            let lines = [(2, "a", false), (2, "b", false), (2, "c", false)];
            assert_eq!(align(&[(2, "a", false), (2, "new", false), (2, "b", false), (2, "c", false)], &lines), [Some(0), None, Some(1), Some(2)]);
            assert_eq!(align(&[(2, "a", false), (2, "bee", false), (2, "c", false)], &lines), [Some(0), Some(1), Some(2)]);
            assert_eq!(highlight("Lemma 2.1", 0, &[0, 1], ""), "<b>Le</b>mma 2.1");
            assert_eq!(highlight("ab", 0, &[1], "#3584e4"), "a<span weight=\"bold\" foreground=\"#3584e4\">b</span>");
            assert_eq!(aux_candidates(Path::new("/p/main.tex"), ".build", None), [PathBuf::from("/p/.build/main.aux"), PathBuf::from("/p/main.aux")]);
        }
        #[test]
        fn outline_nesting_cycles_and_numbers() {
            let mut idx = ProjectIndex::default();
            for (p, t) in [
                ("/p/main.tex", "\\documentclass{book}\n\\input{pre}\n\\begin{document}\n\\chapter{One}\n\\input{a}\n\\input{a}\n\\input{main}\n\\end{document}\n"),
                ("/p/pre.tex", "\\newtheorem{lem}{Lemma}\n"),
                ("/p/a.tex", "\\section{Intro}\\label{s1}\n\\begin{lem}[Big]\\label{t}\\end{lem}\n\\input{a}\n"),
            ] { idx.update_file(PathBuf::from(p), Arc::new(index_file(t))); }
            let mut aux = AuxData::default();
            aux.labels.insert("s1".into(), ("1.1".into(), "1".into()));
            aux.labels.insert("t".into(), ("1.2".into(), "1".into()));
            aux.toc = vec![cl("chapter", Some("1"), "One")];
            assert_eq!(tree_text_of(&build_outline(&idx, Path::new("/p/main.tex"), &aux)), "1 One\n  [a.tex]\n    1.1 Intro\n      Lemma 1.2 (Big)\n");
        }
    }
}
