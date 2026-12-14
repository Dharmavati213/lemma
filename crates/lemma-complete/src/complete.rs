//! [`Completer`]: completion sources and ranking (ARCHITECTURE §5).

use crate::request::{self, ModeCtx, Target};
use crate::tables::{self, Common, FLAG_TEXT_LEANING, FLAG_UNUSUAL, GenCmd, META};
use crate::text::{detex, short_authors, truncate};
use crate::{CompletionDb, CompletionRequest, Insert, Item, ItemKind, Mode, WordList};
use frizbee::{CaseMatching, Config, Matcher, Matching, SortStrategy};
use lemma_snippets::{Chunk, SnippetSet, parse_body};
use lemma_syntax::{AuxInfo, BibEntry, FileIndex, Label, MacroDef, ProjectIndex};
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

pub const MAX_ITEMS: usize = 50;
const MAX_WORDS: usize = 12;
const RECENCY_CAP: usize = 512;

type Stamp<T> = Vec<(PathBuf, Arc<T>)>;
type RecMap = HashMap<Box<str>, (u32, u64)>;
type UniqueList = (Vec<Box<str>>, Vec<(usize, usize)>, HashSet<Box<str>>);
type HayCache<S, L> = (S, Vec<Box<str>>, Vec<Box<str>>, Vec<L>);
type LabelsCache = HayCache<(u64, Weak<AuxInfo>), Option<(usize, usize)>>;
type BibsCache = HayCache<Stamp<Vec<BibEntry>>, (usize, usize)>;

fn stamp_ok<T>(st: &[(PathBuf, Arc<T>)], m: &BTreeMap<PathBuf, Arc<T>>) -> bool {
    st.len() == m.len()
        && st
            .iter()
            .zip(m)
            .all(|(x, y)| x.0 == *y.0 && Arc::ptr_eq(&x.1, y.1))
}

fn push_uniq(u: &mut UniqueList, name: &str, loc: (usize, usize)) {
    if !u.2.contains(name) {
        let k: Box<str> = Box::from(name);
        u.2.insert(k.clone());
        u.0.push(k);
        u.1.push(loc);
    }
}

fn push_hay<S, L>(hc: &mut HayCache<S, L>, key: Box<str>, parts: &[&str], loc: L) {
    let mut h = String::from(&*key);
    for p in parts.iter().filter(|p| !p.is_empty()) {
        h.push(' ');
        h.push_str(p);
    }
    hc.1.push(key);
    hc.2.push(h.into_boxed_str());
    hc.3.push(loc);
}

/// Ranks proposals and caches project indexes, accepted-item recency, and file lists.
#[derive(Clone, Debug, Default)]
pub struct Completer {
    commands: RecMap,
    others: RecMap,
    tick: u64,
    files: Vec<String>,
    cache: ProjectCache,
}

#[derive(Debug, Default)]
struct ProjectCache {
    files_gen: u64,
    files: Option<FilesCache>,
    labels: Option<LabelsCache>,
    bibs: Option<BibsCache>,
}
impl Clone for ProjectCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Debug, Default)]
struct FilesCache {
    stamp: Stamp<FileIndex>,
    macros: UniqueList,
    envs: UniqueList,
    labels: UniqueList,
    used_envs: HashSet<Box<str>>,
    non_user_envs: Vec<Box<str>>,
    refs: HashSet<Box<str>>,
    cites: HashSet<Box<str>>,
    titles: HashMap<Box<str>, Box<str>>,
}

impl ProjectCache {
    fn ensure_files(&mut self, idx: &ProjectIndex) -> &FilesCache {
        if self
            .files
            .as_ref()
            .is_some_and(|c| stamp_ok(&c.stamp, &idx.files))
        {
            return self.files.as_ref().unwrap();
        }
        self.files_gen = self.files_gen.wrapping_add(1);
        let stamp = idx
            .files
            .iter()
            .map(|(p, a)| (p.clone(), Arc::clone(a)))
            .collect();
        let mut fc = FilesCache {
            stamp,
            ..Default::default()
        };
        for (fi, (_, f)) in fc.stamp.iter().enumerate() {
            for (mi, m) in f
                .macros
                .iter()
                .enumerate()
                .filter(|(_, m)| !m.name.is_empty())
            {
                if m.is_env || m.is_theorem {
                    if m.is_theorem
                        && !fc.titles.contains_key(m.name.as_str())
                        && let Some(t) = m.body.as_deref().map(detex).filter(|t| !t.is_empty())
                    {
                        fc.titles.insert(Box::from(&*m.name), t.into_boxed_str());
                    }
                    push_uniq(&mut fc.envs, &m.name, (fi, mi));
                } else if !m.name.contains('@') {
                    push_uniq(&mut fc.macros, &m.name, (fi, mi));
                }
            }
            fc.used_envs
                .extend(f.envs.iter().map(|e| Box::from(&*e.name)));
            f.refs
                .iter()
                .for_each(|r| fc.refs.extend(r.names.iter().map(|n| Box::from(&**n))));
            f.cites
                .iter()
                .for_each(|c| fc.cites.extend(c.keys.iter().map(|k| Box::from(&**k))));
            f.labels
                .iter()
                .enumerate()
                .for_each(|(li, l)| push_uniq(&mut fc.labels, &l.name, (fi, li)));
        }
        let mut neu: Vec<_> = fc
            .used_envs
            .iter()
            .filter(|n| !fc.envs.2.contains(&**n))
            .cloned()
            .collect();
        neu.sort_unstable();
        fc.non_user_envs = neu;
        self.files.insert(fc)
    }

    fn ensure_labels(&mut self, idx: &ProjectIndex) -> (&FilesCache, &LabelsCache) {
        self.ensure_files(idx);
        let g = self.files_gen;
        let same =
            |c: &LabelsCache| c.0.0 == g && std::ptr::eq(c.0.1.as_ptr(), Arc::as_ptr(&idx.aux));
        if !self.labels.as_ref().is_some_and(same) {
            let fc = self.files.as_ref().unwrap();
            let mut hc = (
                (g, Arc::downgrade(&idx.aux)),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            );
            for (name, &(fi, li)) in fc.labels.0.iter().zip(&fc.labels.1) {
                let num = idx.aux.labels.get(&**name).map_or("", |x| &x.0);
                let t = fc.stamp[fi].1.labels[li]
                    .title
                    .as_deref()
                    .map(detex)
                    .unwrap_or_default();
                push_hay(&mut hc, name.clone(), &[num, &t], Some((fi, li)));
            }
            for (name, (num, _)) in &idx.aux.labels {
                if !fc.labels.2.contains(name.as_str()) {
                    push_hay(&mut hc, Box::from(&**name), &[num], None);
                }
            }
            self.labels = Some(hc);
        }
        (self.files.as_ref().unwrap(), self.labels.as_ref().unwrap())
    }

    fn ensure_bibs(&mut self, idx: &ProjectIndex) -> (&FilesCache, &BibsCache) {
        self.ensure_files(idx);
        if !self
            .bibs
            .as_ref()
            .is_some_and(|c| stamp_ok(&c.0, &idx.bibs))
        {
            let stamp: Stamp<_> = idx
                .bibs
                .iter()
                .map(|(p, a)| (p.clone(), Arc::clone(a)))
                .collect();
            let (mut hc, mut seen) = (((), Vec::new(), Vec::new(), Vec::new()), HashSet::new());
            for (bi, (_, bib)) in stamp.iter().enumerate() {
                for (ei, e) in bib
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| seen.insert(e.key.as_str()))
                {
                    let a = e.author.as_deref().map(detex).unwrap_or_default();
                    let t = e.title.as_deref().map(detex).unwrap_or_default();
                    let y = e.year.as_deref().unwrap_or("");
                    push_hay(&mut hc, Box::from(&*e.key), &[&a, y, &t], (bi, ei));
                }
            }
            self.bibs = Some((stamp, hc.1, hc.2, hc.3));
        }
        (self.files.as_ref().unwrap(), self.bibs.as_ref().unwrap())
    }
}

struct Cand<'a>(i32, u32, &'a str, u32, Src<'a>);

enum Src<'a> {
    Cmd(&'static GenCmd),
    UserMacro(&'a MacroDef),
    UserEnv(&'a MacroDef),
    Snippet(&'a str, &'a [Chunk], Option<&'a str>),
    Label(&'a str, Option<&'a Label>),
    Cite(&'a BibEntry),
    Plain(&'a str, ItemKind, Option<&'static str>),
}

fn match_items<S: AsRef<str>>(
    needle: &str,
    keys: &[S],
    hays: Option<&[S]>,
    cfg: &Config,
    mut f: impl FnMut(usize, i32),
) {
    if needle.is_empty() {
        return (0..keys.len()).for_each(|i| f(i, 0));
    }
    let list = hays.unwrap_or(keys);
    if list.is_empty() {
        return;
    }
    let mut mt = Matcher::new(needle, cfg);
    for m in mt.match_list(list) {
        let i = m.index as usize;
        let sc = i32::from(m.score);
        let sc = match hays {
            None => sc,
            Some(_) if list[i].as_ref().len() == keys[i].as_ref().len() => sc + 32,
            Some(_) => mt
                .match_one(keys[i].as_ref(), m.index)
                .map_or(sc, |k| i32::from(k.score) + 32),
        };
        f(i, sc);
    }
}

fn db_score(mode: Mode, ctx: ModeCtx, bi: bool, fl: u8, c: Common, empty: bool) -> Option<i32> {
    let bad = matches!(
        (mode, ctx),
        (Mode::MathOnly, ModeCtx::Text) | (Mode::TextOnly, ModeCtx::Math)
    );
    if bad || (fl & FLAG_UNUSUAL != 0 && empty) {
        return None;
    }
    let p = i32::from(fl & FLAG_UNUSUAL != 0) * -10
        + i32::from(fl & FLAG_TEXT_LEANING != 0 && ctx == ModeCtx::Math) * -40;
    Some(c.0 + i32::from(bi) * 4 + p)
}

impl Completer {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_files(&mut self, files: Vec<String>) {
        self.files = files;
    }
    pub fn files(&self) -> &[String] {
        &self.files
    }

    pub fn complete(
        &mut self,
        db: &CompletionDb,
        snippets: &SnippetSet,
        idx: &ProjectIndex,
        words: &WordList,
        req: &CompletionRequest,
        out: &mut Vec<Item>,
    ) {
        out.clear();
        let target = request::target(db, req);
        let ndl = req.prefix;
        let cfg = Config {
            max_typos: Some((ndl.chars().count() / 4) as u16),
            sort: SortStrategy::IndexAsc,
            ..Config::default()
        };
        let (mut cands, mut titles) = (Vec::new(), None);
        let (derived, flist);
        let rec = |m: &RecMap, k: &str| {
            let Some(&(c, l)) = (!m.is_empty()).then(|| m.get(k)).flatten() else {
                return 0;
            };
            let age = self.tick.saturating_sub(l);
            c.min(5) as i32 * 2 + i32::from(age < 32) * 2 + i32::from(age < 8) * 2
        };
        let mut add = |s, r, k, src| cands.push(Cand(s, r, k, cands.len() as u32, src));
        let ro = |k: &str| rec(&self.others, k);
        match target {
            Target::None => return,
            Target::Command(m) => {
                let fc = self.cache.ensure_files(idx);
                let ex = |n: &str| rec(&self.commands, n) + i32::from(words.uses_command(n)) * 8;
                match_items(ndl, &fc.macros.0, None, &cfg, |i, sc| {
                    let (fi, mi) = fc.macros.1[i];
                    let mc = &fc.stamp[fi].1.macros[mi];
                    if !(mc.is_math_operator && m == ModeCtx::Text) {
                        let c = tables::common(false, &mc.name);
                        let s = sc + 12 + c.0 + ex(&mc.name);
                        add(s, c.1, &mc.name, Src::UserMacro(mc));
                    }
                });
                let hu = !fc.macros.2.is_empty();
                match_items(ndl, &db.cmds.1, None, &cfg, |i, sc| {
                    let (c, bi) = db.cmds.0[i];
                    let n = c.0.name;
                    if !(hu && fc.macros.2.contains(n))
                        && let Some(b) = db_score(c.0.mode, m, bi, c.2, c.3, ndl.is_empty())
                    {
                        add(sc + ex(n) + b, c.3.1, n, Src::Cmd(c));
                    }
                });
            }
            Target::Environment(m) => {
                let fc = self.cache.ensure_files(idx);
                let ex = |n: &str| {
                    ro(n) + i32::from(!fc.used_envs.is_empty() && fc.used_envs.contains(n)) * 8
                };
                match_items(ndl, &fc.envs.0, None, &cfg, |i, sc| {
                    let (fi, mi) = fc.envs.1[i];
                    let mc = &fc.stamp[fi].1.macros[mi];
                    if !(mc.is_theorem && m == ModeCtx::Math) {
                        let c = tables::common(true, &mc.name);
                        let s = sc + 12 + c.0 + ex(&mc.name);
                        add(s, c.1, &mc.name, Src::UserEnv(mc));
                    }
                });
                let hu = !fc.envs.2.is_empty();
                match_items(ndl, &db.envs.1, None, &cfg, |i, sc| {
                    let (e, bi) = db.envs.0[i];
                    let n = e.0.name;
                    if !(hu && fc.envs.2.contains(n))
                        && let Some(b) = db_score(e.1, m, bi, e.2, e.3, ndl.is_empty())
                    {
                        let src = Src::Plain(
                            n,
                            ItemKind::Environment,
                            Some(tables::package_label(e.0.package)),
                        );
                        add(sc + ex(n) + b, e.3.1, n, src);
                    }
                });
                match_items(ndl, &fc.non_user_envs, None, &cfg, |i, sc| {
                    let n: &str = &fc.non_user_envs[i];
                    if db.environment(n).is_none() {
                        let c = tables::common(true, n);
                        let src = Src::Plain(n, ItemKind::Environment, Some("used in the project"));
                        add(sc + c.0 + ex(n), c.1, n, src);
                    }
                });
            }
            Target::Ref(cmd) => {
                let (fc, lc) = self.cache.ensure_labels(idx);
                titles = Some(&fc.titles);
                let eq = cmd.trim_end_matches('*').eq_ignore_ascii_case("eqref");
                match_items(ndl, &lc.1, Some(&lc.2), &cfg, |i, sc| {
                    let name: &str = &lc.1[i];
                    let def = lc.3[i].map(|(fi, li)| &fc.stamp[fi].1.labels[li]);
                    let e = eq && is_eq_label(name, def.and_then(|d| d.env.as_deref()));
                    let s =
                        sc + ro(name) + i32::from(fc.refs.contains(name)) * 8 + i32::from(e) * 20;
                    add(s, u32::MAX, "", Src::Label(name, def));
                });
            }
            Target::Cite => {
                let (fc, bc) = self.cache.ensure_bibs(idx);
                match_items(ndl, &bc.1, Some(&bc.2), &cfg, |i, sc| {
                    let (key, (bi, ei)) = (&bc.1[i], bc.3[i]);
                    let s = sc + ro(key) + i32::from(fc.cites.contains(&**key)) * 8;
                    add(s, u32::MAX, "", Src::Cite(&bc.0[bi].1[ei]));
                });
            }
            Target::File(cmd) => {
                let files = if self.files.is_empty() {
                    derived = index_files(idx);
                    &derived
                } else {
                    &self.files
                };
                let mut seen = HashSet::new();
                flist = files
                    .iter()
                    .filter_map(|f| file_insert(cmd, f))
                    .filter(|&f| seen.insert(f))
                    .collect::<Vec<_>>();
                match_items(ndl, &flist, None, &cfg, |i, sc| {
                    let (f, src) = (flist[i], Src::Plain(flist[i], ItemKind::File, None));
                    add(sc + ro(f), u32::MAX, "", src);
                });
            }
            Target::Package(cmd) => {
                let (list, det): (&[&str], Option<&'static str>) = match cmd {
                    "documentclass" | "LoadClass" => (&META.4[1], Some("class")),
                    "usetikzlibrary" => (&META.4[2], Some("TikZ library")),
                    "usepgfplotslibrary" | "tcbuselibrary" => (&[], None),
                    _ => (&META.4[0], Some("package")),
                };
                match_items(ndl, list, None, &cfg, |i, sc| {
                    let (n, src) = (list[i], Src::Plain(list[i], ItemKind::Package, det));
                    add(sc + ro(n), u32::MAX, n, src);
                });
            }
            Target::Word(m) => {
                let fc = self.cache.ensure_files(idx);
                let manual = snippets.manual(ndl, req.line_before, req.ctx);
                let exact = snippets.is_exact_line_begin_trigger(ndl, req.line_before)
                    && manual
                        .iter()
                        .any(|m| m.def.line_begin && m.def.trigger == ndl);
                let pcfg = Config {
                    max_typos: Some(0),
                    casing: CaseMatching::Ignore,
                    matching: Matching::Prefix,
                    ..cfg
                };
                let mut mt = (!ndl.is_empty() && !exact).then(|| Matcher::new(ndl, &pcfg));
                for sn in &manual {
                    let tr = &sn.def.trigger;
                    if exact && !(sn.def.line_begin && tr == ndl) {
                        continue;
                    }
                    let sc = match mt.as_mut() {
                        None => 0,
                        Some(x) => match x.match_one(tr, 0) {
                            Some(h) => i32::from(h.score),
                            None => continue,
                        },
                    };
                    let has = |n: &str| {
                        fc.macros.2.contains(n)
                            || (n.contains('@')
                                && idx.files.values().any(|f| {
                                    f.macros
                                        .iter()
                                        .any(|m| !m.is_env && !m.is_theorem && m.name == n)
                                }))
                    };
                    let ch = match (sn.def.required_macro(), sn.alt_chunks) {
                        (Some(n), Some(alt)) if !has(n) => alt,
                        _ => sn.chunks,
                    };
                    add(
                        sc + 20 + ro(tr),
                        u32::MAX,
                        tr,
                        Src::Snippet(tr, ch, sn.def.description.as_deref()),
                    );
                }
                if !exact
                    && m == ModeCtx::Text
                    && ndl.chars().count() >= 2
                    && let Some(matcher) = mt.as_mut()
                {
                    let mut found = Vec::with_capacity(MAX_WORDS * 4);
                    words.for_each_prefix_match(ndl, |w| {
                        if w != ndl
                            && let Some(h) = matcher.match_one(w, 0)
                        {
                            let (s, src) = (
                                i32::from(h.score) - 8 + ro(w),
                                Src::Plain(w, ItemKind::Word, None),
                            );
                            found.push(Cand(s, u32::MAX, w, found.len() as u32, src));
                            if found.len() >= MAX_WORDS * 4 {
                                found.select_nth_unstable_by(MAX_WORDS - 1, rank);
                                found.truncate(MAX_WORDS);
                            }
                        }
                    });
                    select_best(&mut found, MAX_WORDS);
                    found.into_iter().for_each(|c| add(c.0, c.1, c.2, c.4));
                }
            }
        }
        select_best(&mut cands, MAX_ITEMS);
        out.extend(cands.into_iter().map(|c| c.into_item(idx, titles)));
    }

    pub fn record_accepted(&mut self, label: &str) {
        self.tick += 1;
        let t = self.tick;
        let (map, key) = label
            .strip_prefix('\\')
            .map_or((&mut self.others, label), |n| (&mut self.commands, n));
        let e = map.entry(Box::from(key)).or_insert((0, t));
        (e.0, e.1) = (e.0.saturating_add(1), t);
        if map.len() > RECENCY_CAP
            && let Some(old) = map.iter().min_by_key(|(_, r)| r.1).map(|(k, _)| k.clone())
        {
            map.remove(&old);
        }
    }
}

fn rank(a: &Cand, b: &Cand) -> Ordering {
    (Reverse(a.0), a.1, a.2.len(), a.2, a.3).cmp(&(Reverse(b.0), b.1, b.2.len(), b.2, b.3))
}

fn select_best(cands: &mut Vec<Cand>, n: usize) {
    if cands.len() > n {
        cands.select_nth_unstable_by(n - 1, rank);
        cands.truncate(n);
    }
    cands.sort_unstable_by(rank);
}

fn is_eq_label(name: &str, env: Option<&str>) -> bool {
    const EQ: &str = "equation align gather multline flalign alignat xalignat xxalignat eqnarray subequations dmath dgroup IEEEeqnarray empheq numcases";
    let pfx = |s: &str| {
        name.get(..s.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(s))
    };
    env.is_some_and(|e| EQ.split(' ').any(|x| x == e.trim_end_matches('*')))
        || pfx("eq:")
        || pfx("eqn:")
}

fn index_files(idx: &ProjectIndex) -> Vec<String> {
    let mut ps = idx
        .files
        .keys()
        .chain(idx.bibs.keys())
        .map(PathBuf::as_path);
    let Some(first) = ps.next() else {
        return Vec::new();
    };
    let mut base = first.parent().unwrap_or(Path::new("")).to_path_buf();
    let all: Vec<_> = std::iter::once(first).chain(ps).collect();
    for p in &all[1..] {
        while !p.starts_with(&base) && base.pop() {}
    }
    let rel = |p: &&Path| Some(p.strip_prefix(&base).ok()?.to_str()?.replace('\\', "/"));
    let mut out: Vec<String> = all.iter().filter_map(rel).collect();
    out.sort();
    out.dedup();
    out
}

fn file_insert<'a>(cmd: &str, file: &'a str) -> Option<&'a str> {
    const TEX: &str = "input include includeonly subfile subfileinclude includefrom inputfrom subincludefrom subinputfrom externaldocument includestandalone";
    let (stem, ext) = file
        .rsplit_once('.')
        .filter(|(s, e)| !e.contains('/') && !s.is_empty())
        .unwrap_or((file, ""));
    let eq = |e| ext.eq_ignore_ascii_case(e);
    let img = "pdf png jpg jpeg eps svg";
    match cmd.trim_end_matches('*') {
        c if TEX.split(' ').any(|x| x == c) => eq("tex").then_some(stem),
        "includegraphics" => img.split(' ').any(eq).then_some(file),
        "includepdf" => eq("pdf").then_some(file),
        "includesvg" => eq("svg").then_some(stem),
        "bibliography" => eq("bib").then_some(stem),
        "addbibresource" | "addglobalbib" => eq("bib").then_some(file),
        _ => Some(file),
    }
}

fn join_opt<const N: usize>(ps: [Option<String>; N], sep: &str) -> Option<String> {
    let v: Vec<_> = ps.into_iter().flatten().filter(|s| !s.is_empty()).collect();
    (!v.is_empty()).then(|| v.join(sep))
}

impl Cand<'_> {
    fn into_item(self, idx: &ProjectIndex, titles: Option<&HashMap<Box<str>, Box<str>>>) -> Item {
        let score = self.0;
        let mk = |label, insert, kind, detail, glyph| Item {
            label,
            insert,
            kind,
            detail,
            glyph,
            score,
        };
        let plain = |s: &str, k, d| mk(s.into(), Insert::Text(s.into()), k, d, None);
        let ins = |b: &str| {
            let p = b.contains('$').then(|| parse_body(b).ok()).flatten();
            p.map_or_else(|| Insert::Text(b.to_owned()), Insert::Snippet)
        };
        match self.4 {
            Src::Cmd(c) => {
                let (e, p) = (&c.0, tables::package_label(c.0.package));
                let d = if c.1.is_empty() {
                    p.into()
                } else {
                    format!("{} · {p}", c.1)
                };
                mk(
                    format!("\\{}", e.name),
                    ins(e.snippet),
                    ItemKind::Command,
                    Some(d),
                    e.glyph,
                )
            }
            Src::UserMacro(m) => {
                let mut b = format!("\\{}", m.name);
                for n in 1..=m.nargs.saturating_sub(m.optional_args).min(9) {
                    b.push_str(&format!("{{${n}}}"));
                }
                let mb = m.body.as_deref();
                let g = (m.nargs == 0)
                    .then(|| mb.and_then(crate::glyph_for))
                    .flatten();
                let d = mb
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| "user macro".into(), |s| truncate(s, 40));
                mk(
                    format!("\\{}", m.name),
                    ins(&b),
                    ItemKind::UserMacro,
                    Some(d),
                    g,
                )
            }
            Src::Snippet(t, ch, d) => mk(
                t.into(),
                Insert::Snippet(ch.to_vec()),
                ItemKind::Snippet,
                d.map(Into::into),
                None,
            ),
            Src::UserEnv(m) => {
                let d = if !m.is_theorem {
                    "user environment".into()
                } else {
                    match m.body.as_deref().map(detex).filter(|t| !t.is_empty()) {
                        Some(t) => format!("theorem: {t}"),
                        None => "theorem".into(),
                    }
                };
                plain(&m.name, ItemKind::Environment, Some(d))
            }
            Src::Label(n, def) => {
                let env = def.and_then(|d| d.env.as_deref());
                let p1 = idx.aux.labels.get(n).filter(|x| !x.0.is_empty()).map(|x| {
                    if is_eq_label(n, env) {
                        format!("({})", x.0)
                    } else {
                        x.0.clone()
                    }
                });
                let p2 = env.map(|e| {
                    let t = titles.and_then(|m| m.get(e).or_else(|| m.get(e.strip_suffix('*')?)));
                    t.filter(|t| !t.eq_ignore_ascii_case(e))
                        .map_or(e, Box::as_ref)
                        .into()
                });
                let p3 = def
                    .and_then(|d| d.title.as_deref())
                    .map(|t| truncate(&detex(t), 40));
                plain(n, ItemKind::Label, join_opt([p1, p2, p3], " · "))
            }
            Src::Cite(e) => {
                let ay = join_opt(
                    [e.author.as_deref().map(short_authors), e.year.clone()],
                    " ",
                );
                let t = e.title.as_deref().map(|t| truncate(&detex(t), 60));
                plain(&e.key, ItemKind::Citation, join_opt([ay, t], " · "))
            }
            Src::Plain(s, k, d) => plain(s, k, d.map(Into::into)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_syntax::{ArgKind, Context};

    #[test]
    fn file_inserts_recency_and_cache() {
        fn assert_traits<T: Send + Sync + Clone>() {}
        assert_traits::<Completer>();
        for (c, f, w) in [
            ("input", "chapters/a.tex", Some("chapters/a")),
            ("include", "refs.bib", None),
            ("includegraphics", "fig/plot.PDF", Some("fig/plot.PDF")),
            ("includegraphics", "main.tex", None),
            ("bibliography", "refs.bib", Some("refs")),
            ("addbibresource", "refs.bib", Some("refs.bib")),
            ("lstinputlisting", "src/a.rs", Some("src/a.rs")),
            ("input", "Makefile", None),
            ("input", ".hidden.tex", Some(".hidden")),
        ] {
            assert_eq!(file_insert(c, f), w, "{c} {f}");
        }
        let mut c = Completer::new();
        (0..2).for_each(|_| c.record_accepted(r"\frac"));
        (0..40).for_each(|_| c.record_accepted("other"));
        assert_eq!((c.commands["frac"].0, c.others["other"].0), (2, 40));
        (0..RECENCY_CAP + 10).for_each(|i| c.record_accepted(&format!("label{i}")));
        assert!(c.others.len() == RECENCY_CAP && !c.others.contains_key("label0"));

        let (db, sn, wd) = (
            CompletionDb::builtin(),
            SnippetSet::defaults(),
            WordList::default(),
        );
        let (mut cmp, mut idx, mut out) = (Completer::new(), ProjectIndex::default(), Vec::new());
        let mut has = |idx: &ProjectIndex, ctx: &Context, l: &str, lbl: &str| {
            cmp.complete(
                &db,
                &sn,
                idx,
                &wd,
                &CompletionRequest::new(ctx, l),
                &mut out,
            );
            out.iter().any(|i| i.label == lbl)
        };
        let math = Context::Math {
            display: false,
            env: None,
        };
        let f = |s| Arc::new(lemma_syntax::index_file(s));
        idx.update_file(
            "/p/a.tex".into(),
            f("\\newcommand{\\foo}{x}\n\\label{lab:a}\n"),
        );
        assert!(has(&idx, &math, r"$\fo", "\\foo"));
        idx.update_file(
            "/p/a.tex".into(),
            f("\\newcommand{\\bar}{y}\n\\label{lab:b}\n"),
        );
        assert!(!has(&idx, &math, r"$\fo", "\\foo") && has(&idx, &math, r"$\ba", "\\bar"));
        let cref = Context::Arg {
            cmd: "ref".into(),
            idx: 0,
            kind: ArgKind::Ref,
            start: 5,
        };
        assert!(
            has(&idx, &cref, r"\ref{lab:", "lab:b") && !has(&idx, &cref, r"\ref{lab:", "lab:aux")
        );
        idx.aux = Arc::new(lemma_syntax::parse_aux("\\newlabel{lab:aux}{{1}{1}}\n"));
        assert!(has(&idx, &cref, r"\ref{lab:", "lab:aux"));
        let ccite = Context::Arg {
            cmd: "cite".into(),
            idx: 0,
            kind: ArgKind::Cite,
            start: 6,
        };
        assert!(!has(&idx, &ccite, r"\cite{k", "knuth"));
        idx.bibs.insert(
            "/p/r.bib".into(),
            Arc::new(lemma_syntax::scan_bib("@book{knuth, title={TeX}}")),
        );
        assert!(has(&idx, &ccite, r"\cite{k", "knuth"));
    }
}
