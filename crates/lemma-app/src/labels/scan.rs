//! Pure label/citation scanning, incremental undefined checks, naming, and TeX detexing.

pub use lemma_build::explain::edit_distance;
use lemma_core::{LineIndex, TextEdit};
use lemma_syntax::{
    AuxInfo, BibEntry, EnvPair, FileIndex, IncludeKind, Label, LineStates, MacroDef, ProjectIndex,
    ScanConfig, StrLines, Token, TokenKind,
};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Weak};

macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($vis:vis fn $n:ident $(<$($g:tt),*>)? ($($a:tt)*) $(-> $r:ty)? { $($b:tt)* })*) => {
        $($vis fn $n $(<$($g),*>)? ($($a)*) $(-> $r)? { $($b)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NameKind {
    Label,
    Cite,
}

impl NameKind {
    pub fn matches(self, k: TokenKind) -> bool {
        match self {
            Self::Label => matches!(k, TokenKind::RefArg | TokenKind::LabelArg),
            Self::Cite => k == TokenKind::CiteArg,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Tex,
    Graphics,
    Bib,
    BibResource,
    Package,
    Class,
    Other,
}

structs! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Occurrence { pub range: Range<usize>, pub line: u32, pub definition: bool }
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub struct Finding { pub path: PathBuf, pub line: u32, pub name: String, pub kind: NameKind }
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Undefined { pub findings: Vec<Finding>, pub cites_checked: bool, pub labels_checked: bool }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct LabelInfo { pub kind: String, pub number: Option<String>, pub page: Option<String>, pub equation: bool }
    #[derive(Debug, Default)]
    pub struct UndefinedCheck { files: BTreeMap<PathBuf, Arc<FileIndex>>, bibs: Vec<(PathBuf, Weak<Vec<BibEntry>>)>, aux: Weak<AuxInfo>, labels: HashMap<String, u32>, referrers: HashMap<String, Vec<Rc<Path>>>, keys: HashSet<String>, cites_checked: bool, labels_checked: bool, findings: BTreeMap<PathBuf, (Vec<Finding>, Vec<Finding>)>, started: bool, files_checked: u64 }
}

one_liners! {
    fn mk_f(p: &Path, line: u32, name: &str, kind: NameKind) -> Finding { Finding { path: p.into(), line, name: name.into(), kind } }
    fn is_lit(s: &str) -> bool { !s.is_empty() && !s.contains(['\\', '#', '{', '}']) }
    fn bounded(t: &str, s: usize, e: usize) -> bool { t[..s].trim_ascii_end().ends_with(['{', ',', '[']) && t[e..].trim_ascii_start().starts_with(['}', ',', ']']) }
    fn weak_eq<T>(w: &Weak<T>, a: &Arc<T>) -> bool { std::ptr::eq(w.as_ptr(), Arc::as_ptr(a)) }
    fn skip_ws(b: &[u8], i: usize) -> usize { i + b[i..].iter().take_while(|c| c.is_ascii_whitespace()).count() }
    fn kv<'a>(table: &'a str, key: &str) -> Option<&'a str> { table.split(' ').filter_map(|p| p.split_once(':')).find(|(k, _)| *k == key).map(|(_, v)| v) }
    fn cap(s: &str) -> String { let mut cs = s.chars(); cs.next().map_or_else(String::new, |c| c.to_uppercase().chain(cs).collect()) }
    fn push_sp(o: &mut String) { if !o.ends_with(' ') && !o.is_empty() { o.push(' '); } }
    fn wend(cs: &[char], s: usize) -> usize { (s..cs.len()).find(|&k| !cs[k].is_ascii_alphabetic()).unwrap_or(cs.len()) }
    pub fn lexical_join(dir: &Path, rel: impl AsRef<Path>) -> PathBuf { crate::fsutil::clean_path(&dir.join(rel)) }
    pub fn is_bibtex_file(p: &Path) -> bool { p.extension().is_none_or(|e| e.eq_ignore_ascii_case("bib")) }
    pub fn cites_everything(text: &str) -> bool { text.match_indices("\\nocite").any(|(at, w)| text[at + w.len()..].trim_start().strip_prefix('{').is_some_and(|s| s.trim_start().starts_with('*'))) }
    pub fn label_info(idx: &ProjectIndex, file: &FileIndex, label: &Label) -> LabelInfo { LabelNamer::new(idx).info(file, label) }
    pub fn find_label<'a>(idx: &'a ProjectIndex, name: &str) -> Option<(&'a Path, &'a FileIndex, &'a Label)> { idx.files.iter().find_map(|(p, f)| f.labels.iter().find(|l| l.name == name).map(|l| (&**p, &**f, l))) }
    pub fn find_entry<'a>(idx: &'a ProjectIndex, key: &str) -> Option<(&'a Path, &'a BibEntry)> { idx.bibs.iter().find_map(|(p, es)| es.iter().find(|e| e.key == key).map(|e| (&**p, e))) }
    pub fn find_macro<'a>(idx: &'a ProjectIndex, name: &str) -> Option<(&'a Path, &'a MacroDef)> { idx.files.iter().find_map(|(p, f)| f.macros.iter().find(|m| !m.is_env && !m.is_theorem && m.name == name).map(|m| (&**p, m))) }
    fn enclosing_env<'a>(f: &'a FileIndex, l: &Label) -> Option<&'a EnvPair> { let nm = l.env.as_deref()?; f.envs.iter().filter(|e| e.name == nm && e.begin_line <= l.line && e.end_line.is_none_or(|x| l.line <= x)).max_by_key(|e| e.begin_line) }
    pub fn rename_edits(occs: &[Occurrence], new_name: &str) -> Vec<TextEdit> { let mut rs: Vec<_> = occs.iter().map(|o| o.range.clone()).collect(); rs.sort_by_key(|r| std::cmp::Reverse(r.start)); rs.dedup(); rs.into_iter().map(|range| TextEdit { range, text: new_name.into() }).collect() }
    pub fn scan_occurrences(text: &str, cfg: Arc<ScanConfig>, name: &str, kind: NameKind) -> Vec<Occurrence> { if name.is_empty() || !text.match_indices(name).any(|(h, _)| bounded(text, h, h + name.len())) { return vec![]; } let idx = LineIndex::new(text); let mut st = LineStates::new(cfg); st.rebuild(&StrLines { text, index: &idx }); find_occurrences(text, &idx, |l, lt, o| st.tokens(l, lt, o), name, kind) }
    fn undef_refs(p: &Path, f: &FileIndex, def: impl Fn(&str) -> bool) -> Vec<Finding> { undef_in(p, NameKind::Label, f.refs.iter().flat_map(|r| r.names.iter().map(move |n| (r.line, &**n))), def) }
    fn undef_cites(p: &Path, f: &FileIndex, known: impl Fn(&str) -> bool) -> Vec<Finding> { undef_in(p, NameKind::Cite, f.cites.iter().flat_map(|c| c.keys.iter().map(move |k| (c.line, &**k))), known) }
    fn unused_of<'a>(used: HashSet<&str>, defs: impl Iterator<Item = (&'a PathBuf, u32, &'a str)>, k: NameKind) -> Vec<Finding> { let mut out: Vec<_> = defs.filter(|(_, _, n)| !used.contains(*n)).map(|(p, l, n)| mk_f(p, l, n, k)).collect(); out.sort(); out }
    pub fn unused_labels(idx: &ProjectIndex) -> Vec<Finding> { let used = idx.files.values().flat_map(|f| &f.refs).flat_map(|r| &r.names).map(|n| n.trim()).collect(); unused_of(used, idx.files.iter().flat_map(|(p, f)| f.labels.iter().map(move |l| (p, l.line, &*l.name))), NameKind::Label) }
    pub fn unused_entries(idx: &ProjectIndex, cite_all: bool) -> Vec<Finding> { if cite_all { return vec![]; } let used = idx.files.values().flat_map(|f| &f.cites).flat_map(|c| &c.keys).map(|k| k.trim()).collect(); unused_of(used, idx.bibs.iter().flat_map(|(p, es)| es.iter().map(move |e| (p, e.line, &*e.key))), NameKind::Cite) }
}

pub fn token_items<'a>(line: &'a str, tok: &Token) -> Vec<(Range<usize>, &'a str)> {
    body! {
        let (s, e) = (tok.start as usize, (tok.end as usize).min(line.len()));
        let Some(txt) = line.get(s..e) else { return vec![] };
        let (mut out, mut at) = (vec![], s);
        for raw in txt.split(',') {
            let (nm, lead) = (raw.trim(), raw.len() - raw.trim_start().len());
            if !nm.is_empty() { out.push((at + lead..at + lead + nm.len(), nm)); }
            at += raw.len() + 1;
        }
        out
    }
}

pub fn find_occurrences(
    text: &str,
    index: &LineIndex,
    mut tokens_of: impl FnMut(u32, &str, &mut Vec<Token>),
    name: &str,
    kind: NameKind,
) -> Vec<Occurrence> {
    body! {
        let (mut out, mut toks, mut tline) = (vec![], vec![], None);
        if name.is_empty() { return out; }
        for (hit, _) in text.match_indices(name) {
            let end = hit + name.len();
            if !bounded(text, hit, end) { continue; }
            let line = index.line_of(hit);
            let rng = index.line_range(line);
            if end > rng.end { continue; }
            let lt = &text[rng.clone()];
            if tline != Some(line) { toks.clear(); tokens_of(line, lt, &mut toks); tline = Some(line); }
            let (c0, c1) = (hit - rng.start, end - rng.start);
            if let Some(t) = toks.iter().find(|t| t.start as usize <= c0 && c1 <= t.end as usize)
                && kind.matches(t.kind) && token_items(lt, t).iter().any(|(r, _)| *r == (c0..c1))
            {
                out.push(Occurrence { range: hit..end, line, definition: t.kind == TokenKind::LabelArg });
            }
        }
        out
    }
}

pub fn label_name_problem(name: &str) -> Option<&'static str> {
    body! {
        if name.is_empty() { return Some("Enter a name"); }
        if name.chars().any(char::is_whitespace) { return Some("A label cannot contain spaces"); }
        name.chars().find(|c| "{}\\%#,~$^&".contains(*c)).map(|c| match c {
            ',' => "A label cannot contain a comma",
            '{' | '}' => "A label cannot contain braces",
            '\\' => "A label cannot contain a backslash",
            _ => "A label cannot contain this character",
        })
    }
}

pub fn bibliographies(path: &Path, file: &FileIndex) -> Vec<PathBuf> {
    body! {
        let dir = path.parent().unwrap_or(Path::new("/"));
        let mut out = vec![];
        for i in &file.includes {
            let t = i.target.trim();
            if !matches!(i.kind, IncludeKind::Bibliography | IncludeKind::BibResource) || t.is_empty() { continue; }
            let mut b = lexical_join(dir, t);
            if i.kind != IncludeKind::BibResource && !b.extension().is_some_and(|e| e.eq_ignore_ascii_case("bib")) {
                let mut os = b.into_os_string(); os.push(".bib"); b = PathBuf::from(os);
            }
            out.push(b);
        }
        out
    }
}

pub fn cites_checkable(idx: &ProjectIndex) -> bool {
    body! {
        let mut any = false;
        for (p, f) in &idx.files {
            for b in bibliographies(p, f) {
                any = true;
                if !idx.bibs.contains_key(&b) { return false; }
            }
        }
        any
    }
}

fn undef_in<'a>(
    p: &Path,
    k: NameKind,
    it: impl Iterator<Item = (u32, &'a str)>,
    known: impl Fn(&str) -> bool,
) -> Vec<Finding> {
    body! {
        let mut out = vec![];
        for (l, raw) in it {
            let n = raw.trim();
            if is_lit(n) && (k == NameKind::Label || n != "*") && !known(n) { out.push(mk_f(p, l, n, k)); }
        }
        out.sort(); out.dedup(); out
    }
}

pub fn undefined(idx: &ProjectIndex, complete: bool) -> Undefined {
    body! {
        let mut labels: HashSet<&str> = idx.aux.labels.keys().map(String::as_str).collect();
        for f in idx.files.values() { labels.extend(f.labels.iter().map(|l| &*l.name)); }
        let cc = cites_checkable(idx);
        let mut keys = HashSet::new();
        if cc { for es in idx.bibs.values() { keys.extend(es.iter().map(|e| &*e.key)); } }
        let mut findings = vec![];
        for (p, f) in &idx.files {
            if complete { findings.extend(undef_refs(p, f, |n| labels.contains(n))); }
            if cc { findings.extend(undef_cites(p, f, |k| keys.contains(k))); }
        }
        findings.sort(); findings.dedup();
        Undefined { findings, cites_checked: cc, labels_checked: complete }
    }
}

impl UndefinedCheck {
    fn adj(&mut self, p: &Path, f: &FileIndex, add: bool) {
        body! {
            let fp = add.then(|| Rc::<Path>::from(p));
            for l in &f.labels {
                if add {
                    *self.labels.entry(l.name.clone()).or_insert(0) += 1;
                } else if let Some(c) = self.labels.get_mut(&l.name) {
                    *c -= 1;
                    if *c == 0 { self.labels.remove(&l.name); }
                }
            }
            let mut seen = BTreeSet::new();
            for n in f.refs.iter().flat_map(|r| &r.names).map(|n| n.trim()).filter(|n| is_lit(n)) {
                if !seen.insert(n) { continue; }
                if let Some(fp) = &fp {
                    self.referrers.entry(n.into()).or_default().push(fp.clone());
                } else if let Some(fs) = self.referrers.get_mut(n) {
                    fs.retain(|x| **x != *p);
                    if fs.is_empty() { self.referrers.remove(n); }
                }
            }
        }
    }

    pub fn update(&mut self, idx: &ProjectIndex, complete: bool) -> bool {
        body! {
            let aux_c = !weak_eq(&self.aux, &idx.aux);
            let bib_c = self.bibs.len() != idx.bibs.len()
                || self.bibs.iter().zip(&idx.bibs).any(|((p, a), (q, b))| p != q || !weak_eq(a, b));
            let mut chg = vec![];
            for (p, a) in &self.files {
                if !idx.files.get(p).is_some_and(|b| Arc::ptr_eq(a, b)) {
                    chg.push((p.clone(), Some(a.clone()), idx.files.get(p).cloned()));
                }
            }
            for (p, b) in &idx.files {
                if !self.files.contains_key(p) { chg.push((p.clone(), None, Some(b.clone()))); }
            }
            if self.started && !aux_c && !bib_c && complete == self.labels_checked && chg.is_empty() { return false; }
            let is_def = |ls: &HashMap<String, u32>, n: &str| ls.contains_key(n) || idx.aux.labels.contains_key(n);
            let mut before = HashMap::new();
            for (_, o, nw) in &chg {
                for l in o.iter().chain(nw).flat_map(|f| &f.labels) {
                    before.entry(l.name.as_str()).or_insert_with(|| is_def(&self.labels, &l.name));
                }
            }
            for (p, o, nw) in &chg {
                if let Some(o) = o { self.adj(p, o, false); }
                if let Some(n) = nw { self.adj(p, n, true); } else { self.findings.remove(p); }
            }
            let mut rchg = BTreeSet::new();
            for (n, w) in before {
                if w != is_def(&self.labels, n) { rchg.extend(self.referrers.get(n).into_iter().flatten().cloned()); }
            }
            let cc = cites_checkable(idx);
            let (all_r, all_c) = (!self.started || aux_c || complete != self.labels_checked, !self.started || bib_c || cc != self.cites_checked);
            if all_c {
                self.keys.clear();
                if cc { for es in idx.bibs.values() { self.keys.extend(es.iter().map(|e| e.key.clone())); } }
            }
            let fresh: BTreeSet<&Path> = chg.iter().filter(|x| x.2.is_some()).map(|x| &*x.0).collect();
            let mut look: Vec<&Path> = if all_r || all_c { idx.files.keys().map(PathBuf::as_path).collect() }
                else { fresh.iter().copied().chain(rchg.iter().map(|p| &**p)).collect() };
            look.sort(); look.dedup();
            for p in look {
                let Some((path, f)) = idx.files.get_key_value(p) else { continue };
                let fr = fresh.contains(p);
                let (dr, dc) = (fr || all_r || rchg.contains(p), fr || all_c);
                if !dr && !dc { continue; }
                self.files_checked += 1;
                let (mut rf, mut cf) = self.findings.remove(path).unwrap_or_default();
                if dr { rf = if complete { undef_refs(path, f, |n| is_def(&self.labels, n)) } else { vec![] }; }
                if dc { cf = if cc { undef_cites(path, f, |k| self.keys.contains(k)) } else { vec![] }; }
                if !rf.is_empty() || !cf.is_empty() { self.findings.insert(path.clone(), (rf, cf)); }
            }
            for (p, _, nw) in chg {
                if let Some(n) = nw { self.files.insert(p, n); } else { self.files.remove(&p); }
            }
            self.bibs = idx.bibs.iter().map(|(p, e)| (p.clone(), Arc::downgrade(e))).collect();
            self.aux = Arc::downgrade(&idx.aux);
            (self.cites_checked, self.labels_checked, self.started) = (cc, complete, true);
            true
        }
    }

    pub fn by_path(&self) -> BTreeMap<PathBuf, Vec<Finding>> {
        body! {
            self.findings.iter().map(|(p, (r, c))| {
                let mut a: Vec<_> = r.iter().chain(c).cloned().collect();
                a.sort(); (p.clone(), a)
            }).collect()
        }
    }
    pub fn cites_checked(&self) -> bool {
        self.cites_checked
    }
    pub fn labels_checked(&self) -> bool {
        self.labels_checked
    }
    pub fn files_checked(&self) -> u64 {
        self.files_checked
    }
}

impl LabelInfo {
    pub fn title(&self) -> String {
        match &self.number {
            Some(n) if self.equation => format!("{} ({n})", self.kind),
            Some(n) => format!("{} {n}", self.kind),
            None => self.kind.clone(),
        }
    }
    pub fn annotation(&self) -> Option<String> {
        let n = self.number.as_deref().filter(|s| !s.is_empty())?;
        Some(if self.equation {
            format!("({n})")
        } else if matches!(&*self.kind, "Section" | "Paragraph") {
            format!("§{n}")
        } else {
            n.into()
        })
    }
}

const EQ_ENVS: &str = "equation align alignat flalign gather multline eqnarray xalignat xxalignat dmath dgroup subequations IEEEeqnarray";
const MULTI_EQ: &str = "align align* gather gather* flalign flalign* alignat alignat* xalignat xalignat* xxalignat eqnarray eqnarray* IEEEeqnarray IEEEeqnarray* numcases subnumcases";
const NAMED_ENVS: &str = "figure:Figure subfigure:Figure wrapfigure:Figure SCfigure:Figure table:Table subtable:Table wraptable:Table longtable:Table enumerate:Item algorithm:Algorithm lstlisting:Listing listing:Listing footnote:Footnote";
const THMS: &str = "thm:Theorem lem:Lemma prop:Proposition cor:Corollary defn:Definition def:Definition rem:Remark ex:Example conj:Conjecture";

pub struct LabelNamer<'a> {
    index: &'a ProjectIndex,
    theorems: OnceCell<BTreeMap<&'a str, &'a MacroDef>>,
}

impl<'a> LabelNamer<'a> {
    pub fn new(index: &'a ProjectIndex) -> Self {
        Self {
            index,
            theorems: OnceCell::new(),
        }
    }

    pub fn kind(&self, file: &FileIndex, label: &Label) -> (String, bool) {
        body! {
            let Some(env) = label.env.as_deref() else {
                let n = file.outline.partition_point(|o| o.line <= label.line);
                let k = match file.outline[..n].iter().rfind(|o| o.level < 7).map(|o| o.level) {
                    Some(0) => "Part", Some(1) => "Chapter", Some(2..=4) => "Section", Some(_) => "Paragraph", None => "Label",
                };
                return (k.into(), false);
            };
            let base = env.strip_suffix('*').unwrap_or(env);
            if EQ_ENVS.split(' ').any(|e| e == base) { return ("Equation".into(), true); }
            if let Some(n) = kv(NAMED_ENVS, base) { return (n.into(), false); }
            let btitle = |m: &MacroDef| Some(detex(m.body.as_deref()?)).filter(|t| !t.trim().is_empty()).map(|t| t.trim().to_owned());
            let thms = self.theorems.get_or_init(|| {
                self.index.files.values().flat_map(|f| f.macros.iter().filter(|d| d.is_theorem)).map(|d| (d.name.as_str(), d)).collect()
            });
            let local = file.macros.iter().find(|m| m.is_theorem && m.name == base).and_then(btitle);
            let kind = local
                .or_else(|| thms.get(base).map(|m| btitle(m).unwrap_or_else(|| cap(base))))
                .or_else(|| kv(THMS, base).map(str::to_owned))
                .unwrap_or_else(|| cap(base));
            (kind, false)
        }
    }

    pub fn info(&self, file: &FileIndex, label: &Label) -> LabelInfo {
        body! {
            let (kind, equation) = self.kind(file, label);
            let (number, page) = match self.index.aux.labels.get(&label.name) {
                Some((n, p)) => (Some(detex(n)).filter(|s| !s.is_empty()), Some(p.clone()).filter(|s| !s.is_empty())),
                None => (None, None),
            };
            LabelInfo { kind, number, page, equation }
        }
    }
}

pub fn labels_by_name(idx: &ProjectIndex) -> HashMap<&str, (&Path, &FileIndex, &Label)> {
    body! {
        let mut out = HashMap::new();
        for (p, f) in &idx.files {
            for l in &f.labels { out.entry(l.name.as_str()).or_insert((&**p, &**f, l)); }
        }
        out
    }
}

fn window(b: Range<u32>, env: &str, target: u32, max: u32) -> Range<u32> {
    body! {
        if !MULTI_EQ.split(' ').any(|e| e == env) { return b.start..b.end.min(b.start.saturating_add(max)); }
        if max == 0 || b.is_empty() { return b.start..b.start; }
        if b.end - b.start <= max || target < b.start + max { return b.start..b.end.min(b.start + max); }
        let end = (target.saturating_sub(1).max(b.start) + max).min(b.end);
        end.saturating_sub(max).max(b.start)..end
    }
}

pub fn label_lines(file: &FileIndex, label: &Label, max: u32) -> Range<u32> {
    body! {
        match enclosing_env(file, label) {
            Some(e) => window(e.begin_line..e.end_line.map_or(e.begin_line.saturating_add(max), |x| x + 1), &e.name, label.line, max),
            None => label.line..label.line.saturating_add(max),
        }
    }
}

pub fn typeset_lines(file: &FileIndex, label: &Label, eq: bool, max: u32) -> Range<u32> {
    body! {
        if !eq { return label_lines(file, label, if label.env.is_some() { 10 } else { 3 }.min(max)); }
        match enclosing_env(file, label).and_then(|e| Some((e, e.begin_line, e.end_line?))) {
            Some((e, b, end)) if end > b + 1 => window(b + 1..end, &e.name, label.line, max),
            _ => label_lines(file, label, max),
        }
    }
}

pub fn file_kind(cmd: &str) -> Option<FileKind> {
    Some(match cmd {
        "input" | "include" | "subfile" | "subfileinclude" | "includeonly" | "import"
        | "subimport" | "inputfrom" | "includefrom" | "subinputfrom" | "subincludefrom"
        | "includestandalone" | "InputIfFileExists" | "externaldocument" => FileKind::Tex,
        "includegraphics" | "includesvg" | "includepdf" => FileKind::Graphics,
        "bibliography" => FileKind::Bib,
        "addbibresource" | "addglobalbib" => FileKind::BibResource,
        "usepackage" | "RequirePackage" => FileKind::Package,
        "documentclass" | "LoadClass" => FileKind::Class,
        "verbatiminput" | "lstinputlisting" | "inputminted" => FileKind::Other,
        _ => return None,
    })
}

pub fn file_names(kind: FileKind, target: &str) -> Vec<String> {
    body! {
        let t = target.trim();
        if t.is_empty() { return vec![]; }
        let ext = Path::new(t).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
        match (kind, ext.as_deref()) {
            (FileKind::Tex, Some("tex")) | (FileKind::Graphics, Some(_))
            | (FileKind::Bib | FileKind::BibResource, Some("bib")) | (FileKind::Other, _) => vec![t.into()],
            (FileKind::Tex, Some(_)) => vec![t.into(), format!("{t}.tex")],
            (FileKind::Tex, None) => vec![format!("{t}.tex"), t.into()],
            (FileKind::Graphics, None) => "pdf png jpg jpeg eps svg PDF PNG".split(' ').map(|e| format!("{t}.{e}")).collect(),
            (FileKind::Bib, _) => vec![format!("{t}.bib"), t.into()],
            (FileKind::BibResource, _) => vec![t.into(), format!("{t}.bib")],
            (FileKind::Package, _) => vec![format!("{t}.sty")],
            (FileKind::Class, _) => vec![format!("{t}.cls")],
        }
    }
}

pub fn graphics_paths(text: &str) -> Vec<String> {
    body! {
        let Some(rest) = text.find("\\graphicspath").and_then(|i| text[i + 13..].trim_start().strip_prefix('{')) else { return vec![] };
        let (mut out, mut d, mut cur) = (vec![], 1, String::new());
        for c in rest.chars() {
            match c {
                '{' => { d += 1; cur.clear(); }
                '}' => {
                    d -= 1;
                    if d == 0 { break; }
                    if !cur.trim().is_empty() { out.push(cur.trim().into()); }
                    cur.clear();
                }
                c if d == 2 => cur.push(c),
                _ => {}
            }
        }
        out
    }
}

pub fn bib_entry_offset(text: &str, key: &str) -> Option<usize> {
    body! {
        let b = text.as_bytes();
        text.match_indices('@').find_map(|(at, _)| {
            let k = b[at + 1..].iter().take_while(|c| c.is_ascii_alphabetic()).count();
            let open = (k > 0).then(|| skip_ws(b, at + 1 + k))?;
            matches!(b.get(open), Some(b'{' | b'(')).then_some(())?;
            let s = skip_ws(b, open + 1);
            let a = skip_ws(b, s + key.len());
            (text.get(s..)?.starts_with(key) && matches!(b.get(a), Some(b',' | b'}' | b')') | None)).then_some(s)
        })
    }
}

const DEF_CMDS: &str = "\\newcommand \\renewcommand \\providecommand \\DeclareRobustCommand \
    \\DeclareMathOperator \\NewDocumentCommand \\RenewDocumentCommand \\ProvideDocumentCommand \
    \\DeclareDocumentCommand \\DeclarePairedDelimiter \\newrobustcmd \\def \\gdef \\edef \\xdef \\let";

pub fn definition_offset(text: &str, name: &str, line: u32) -> Option<usize> {
    body! {
        let (cmd, mut first, mut lno, mut cnt) = (format!("\\{name}"), None, 0u32, 0usize);
        for (at, _) in text.match_indices(&cmd) {
            if text[at + cmd.len()..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '@') { continue; }
            lno += text[cnt..at].bytes().filter(|&b| b == b'\n').count() as u32;
            cnt = at;
            let bef = &text[text[..at].rfind('\n').map_or(0, |i| i + 1)..at];
            let def = DEF_CMDS.split(' ').any(|d| bef.match_indices(d).any(|(i, _)| !bef[i + d.len()..].starts_with(|c: char| c.is_ascii_alphabetic())));
            if def {
                if lno == line { return Some(at); }
                first.get_or_insert(at);
            }
        }
        first
    }
}

const ACCENTS: &str = "'\u{301}`\u{300}^\u{302}\"\u{308}~\u{303}=\u{304}.\u{307}u\u{306}v\u{30C}H\u{30B}c\u{327}k\u{328}r\u{30A}d\u{323}b\u{331}";
const WORDS: &str = "ss:ß o:ø O:Ø aa:å AA:Å ae:æ AE:Æ oe:œ OE:Œ l:ł L:Ł i:ı j:ȷ \
    dh:ð DH:Ð th:þ TH:Þ LaTeX:LaTeX TeX:TeX textendash:– textemdash:— ldots:… dots:… textellipsis:…";

fn detex_esc(cs: &[char], i: &mut usize, out: &mut String) {
    body! {
        let Some(&nx) = cs.get(*i) else { return };
        let ok_acc = !nx.is_ascii_alphabetic() || cs.get(*i + 1).is_none_or(|c| !c.is_ascii_alphabetic());
        let mark = ok_acc.then(|| {
            let mut it = ACCENTS.chars();
            while let (Some(k), Some(v)) = (it.next(), it.next()) {
                if k == nx { return Some(v); }
            }
            None
        }).flatten();
        if let Some(mark) = mark {
            let mut j = *i + 1;
            while cs.get(j) == Some(&' ') && nx.is_ascii_alphabetic() { j += 1; }
            let br = cs.get(j) == Some(&'{');
            j += usize::from(br);
            let base = if cs.get(j) == Some(&'\\') {
                let k = wend(cs, j + 1);
                let w: String = cs[j + 1..k].iter().collect();
                j = k; kv(WORDS, &w).unwrap_or("").to_owned()
            } else if let Some(&ch) = cs.get(j) && ch != '}' {
                j += 1; ch.to_string()
            } else { String::new() };
            j += usize::from(br && cs.get(j) == Some(&'}'));
            if !base.is_empty() { out.push_str(&base); out.push(mark); *i = j; return; }
        }
        if nx.is_ascii_alphabetic() {
            let k = wend(cs, *i);
            let w: String = cs[*i..k].iter().collect();
            let found = kv(WORDS, &w);
            if let Some(l) = found { out.push_str(l); }
            *i = k;
            while cs.get(*i) == Some(&' ') && found.is_some() { *i += 1; }
        } else {
            if nx == '\\' || nx.is_whitespace() { push_sp(out) } else { out.push(nx) }
            *i += 1;
        }
    }
}

pub fn detex(text: &str) -> String {
    body! {
        let cs: Vec<char> = text.chars().collect();
        let (mut out, mut i, mut math) = (String::with_capacity(text.len()), 0, false);
        while i < cs.len() {
            let c = cs[i]; i += 1;
            if math { out.push(c); math = c != '$'; continue; }
            match c {
                '$' => { math = true; out.push(c); }
                '{' | '}' => {}
                '~' => out.push('\u{a0}'),
                '-' if cs.get(i) == Some(&'-') => { let em = cs.get(i + 1) == Some(&'-'); out.push(if em { '—' } else { '–' }); i += 1 + usize::from(em); }
                '\\' => detex_esc(&cs, &mut i, &mut out),
                c if c.is_whitespace() => push_sp(&mut out),
                c => out.push(c),
            }
        }
        out.trim().into()
    }
}

pub fn authors(list: &str) -> String {
    body! {
        let b = list.as_bytes();
        let (mut parts, mut d, mut st, mut i) = (vec![], 0usize, 0, 0);
        while i < b.len() {
            match b[i] {
                b'\\' => i += 2,
                b'{' => { d += 1; i += 1; }
                b'}' => { d = d.saturating_sub(1); i += 1; }
                c if d == 0 && c.is_ascii_whitespace() => {
                    let j = skip_ws(b, i);
                    let is_and = list.get(j..j + 3).is_some_and(|w| w.eq_ignore_ascii_case("and")) && b.get(j + 3).is_some_and(u8::is_ascii_whitespace);
                    if is_and { parts.push(&list[st..i]); (st, i) = (skip_ws(b, j + 3), skip_ws(b, j + 3)); } else { i = j; }
                }
                _ => i += 1,
            }
        }
        if st <= list.len() { parts.push(&list[st..]); }
        let all: Vec<_> = parts.into_iter().map(|n| detex(n.trim())).filter(|n| !n.is_empty()).collect();
        let oth = all.iter().any(|n| n.eq_ignore_ascii_case("others"));
        let ns: Vec<_> = all.iter().filter(|n| !n.eq_ignore_ascii_case("others")).map(String::as_str).collect();
        let mut out = ns[..ns.len().min(if ns.len() > 4 { 3 } else { 4 })].join("; ");
        if ns.len() > 4 || oth { out.push_str(" et al."); }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_syntax::index_file;

    one_liners! {
        fn proj(fs: &[(&str, &str)], bs: &[(&str, &str)], aux: &str) -> ProjectIndex { let mut ix = ProjectIndex::default(); for (p, t) in fs { ix.update_file(p.into(), Arc::new(index_file(t))); } for (p, t) in bs { ix.bibs.insert(p.into(), Arc::new(lemma_syntax::scan_bib(t))); } ix.aux = Arc::new(lemma_syntax::parse_aux(aux)); ix }
        fn set_f(ix: &mut ProjectIndex, p: &str, t: &str) { ix.update_file(p.into(), Arc::new(index_file(t))); }
        fn flat(ck: &UndefinedCheck) -> Vec<Finding> { ck.by_path().into_values().flatten().collect() }
    }

    #[test]
    fn occurrences_undefined_and_incremental() {
        body! {
            let tok = Token { start: 6, end: 14, kind: TokenKind::RefArg };
            assert_eq!(token_items(r"\cref{a, b ,,c}", &tok), [(6..7, "a"), (9..10, "b"), (13..14, "c")]);
            let cfg = Arc::new(ScanConfig::default());
            let txt = "\\section{A}\\label{sec:a}\n\\ref{sec:a} \\cref{x, sec:a}\n% \\ref{sec:a}\n\\verb|\\ref{sec:a}|\n\\crefrange{sec:a}{sec:ab} \\hyperref[sec:a]{t}\n\\begin{verbatim}\n\\ref{sec:a}\n\\end{verbatim}\n\\eqref{ sec:a } \\ref{sec:a,b}\n";
            let o = scan_occurrences(txt, cfg.clone(), "sec:a", NameKind::Label);
            assert_eq!(o.iter().map(|x| x.line).collect::<Vec<_>>(), [0, 1, 1, 4, 4, 8, 8]);
            assert!(o[0].definition && o[1..].iter().all(|x| !x.definition));
            let ct = "\\cite{S} \\cite[p]{S, G}\n\\parencites[1]{G}{S} \\label{S}\n\\nocite{Sx}\n";
            assert_eq!(scan_occurrences(ct, cfg.clone(), "S", NameKind::Cite).len(), 3);
            let mut s = "\\label{a} \\ref{a} \\cref{b,a}".to_owned();
            for e in rename_edits(&scan_occurrences(&s, cfg, "a", NameKind::Label), "eq:n") { e.apply(&mut s); }
            assert_eq!(s, "\\label{eq:n} \\ref{eq:n} \\cref{b,eq:n}");
            assert!(label_name_problem("eq:a-1_b").is_none());
            assert!(["", "a b", "a,b", "a}", "a\\b", "a%"].iter().all(|b| label_name_problem(b).is_some()));

            let m = "\\addbibresource{r.bib}\n\\label{a}\\ref{a}\\ref{miss}\\eqref{aux}\n\\cite{k,u}\\ref{\\x}";
            let ix = proj(&[("/p/m.tex", m), ("/p/c.tex", "\\cref{a,cm}")], &[("/p/r.bib", "@book{k,t={T}}\n@book{sp,t={S}}")], "\\newlabel{aux}{{1}{2}}\n");
            let u = undefined(&ix, true);
            assert!(u.cites_checked && u.labels_checked && u.findings.len() == 3);
            assert!(!undefined(&ix, false).labels_checked && unused_labels(&ix).is_empty());
            assert_eq!((unused_entries(&ix, false).len(), unused_entries(&ix, true).len()), (1, 0));

            let (a, b, c) = ("\\label{ca}\\ref{cb}\\ref{late}", "\\label{cb}\\cite{k}\\cite{u}", "\\label{cc}\\ref{ca}");
            let mut ix = proj(&[("/p/m.tex", "\\addbibresource{r.bib}\n\\input{a}\\input{b}\\input{c}"), ("/p/a.tex", a), ("/p/b.tex", b), ("/p/c.tex", c)], &[("/p/r.bib", "@book{k,t={T}}")], "");
            let mut ck = UndefinedCheck::default();
            assert!(ck.update(&ix, true) && ck.files_checked() == 4 && !ck.update(&ix, true));
            set_f(&mut ix, "/p/c.tex", c);
            assert!(ck.update(&ix, true) && ck.files_checked() == 5);
            set_f(&mut ix, "/p/c.tex", &format!("{c}\\label{{late}}"));
            assert!(ck.update(&ix, true) && ck.files_checked() == 7 && flat(&ck) == undefined(&ix, true).findings);
            set_f(&mut ix, "/p/a.tex", &format!("\n{a}"));
            assert!(ck.update(&ix, true) && ck.files_checked() == 8);
            ix.files.remove(Path::new("/p/b.tex"));
            assert!(ck.update(&ix, true) && ck.files_checked() == 9);
            ix.aux = Arc::new(lemma_syntax::parse_aux("\\newlabel{cb}{{2}{1}}\n"));
            assert!(ck.update(&ix, true) && ck.files_checked() == 12 && flat(&ck).is_empty());
            assert!(ck.update(&ix, false) && !ck.labels_checked() && ck.cites_checked());
        }
    }

    #[test]
    fn undefined_check_matches_full_scan_randomly() {
        body! {
            let mut rng = 0x2545_f491_4f6c_dd1du64;
            let mut nxt = move |n: usize| { rng ^= rng >> 12; rng ^= rng << 25; rng ^= rng >> 27; (rng.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize % n };
            let (mut wr, mut wc) = (0, 0);
            for _ in 0..40 {
                let mut idx = proj(&[("/p/main.tex", "\\addbibresource{refs.bib}\n\\ref{l1}\n")], &[], "");
                let (mut ck, mut comp, mut ts) = (UndefinedCheck::default(), true, BTreeMap::new());
                for step in 0..60 {
                    let chg = match nxt(10) {
                        0..=3 => {
                            let (f, mut t) = (nxt(6), String::new());
                            for _ in 0..nxt(6) {
                                t += &match nxt(5) {
                                    0 | 1 => format!("\\label{{l{}}}\n", nxt(10)),
                                    2 => format!("\\ref{{l{}}}\\eqref{{x{}}}\n", nxt(12), nxt(3)),
                                    3 => format!("\\cref{{l{},l{}}}\n", nxt(12), nxt(12)),
                                    _ => format!("\\cite{{k{},k{}}}\n", nxt(8), nxt(8)),
                                };
                            }
                            if nxt(8) == 0 { t += "\\addbibresource{other.bib}\n"; }
                            set_f(&mut idx, &format!("/p/f{f}.tex"), &t);
                            ts.insert(f, t); true
                        }
                        4 => ts.keys().nth(nxt(ts.len().max(1))).copied().is_some_and(|f| { set_f(&mut idx, &format!("/p/f{f}.tex"), &ts[&f]); true }),
                        5 => ts.keys().nth(nxt(ts.len().max(1))).copied().is_some_and(|f| { ts.remove(&f); idx.files.remove(Path::new(&format!("/p/f{f}.tex"))); true }),
                        6 => { let a: String = (0..nxt(5)).map(|_| format!("\\newlabel{{l{}}}{{{{1}}{{1}}}}\n", nxt(12))).collect(); idx.aux = Arc::new(lemma_syntax::parse_aux(&a)); true }
                        7 => {
                            let p = PathBuf::from(if nxt(2) == 0 { "/p/refs.bib" } else { "/p/other.bib" });
                            if nxt(4) == 0 { idx.bibs.remove(&p).is_some() } else {
                                let bt: String = (0..nxt(6)).map(|_| format!("@book{{k{},t={{T}}}}\n", nxt(8))).collect();
                                idx.bibs.insert(p, Arc::new(lemma_syntax::scan_bib(&bt))); true
                            }
                        }
                        8 => { comp = !comp; true }
                        _ => false,
                    };
                    let exp = undefined(&idx, comp);
                    assert_eq!(ck.update(&idx, comp), chg || step == 0);
                    assert_eq!(flat(&ck), exp.findings);
                    assert_eq!((ck.cites_checked(), ck.labels_checked()), (exp.cites_checked, exp.labels_checked));
                    assert!(!ck.update(&idx, comp));
                    wr += usize::from(exp.findings.iter().any(|f| f.kind == NameKind::Label));
                    wc += usize::from(exp.findings.iter().any(|f| f.kind == NameKind::Cite));
                }
            }
            assert!(wr > 400 && wc > 200);
        }
    }

    #[test]
    fn naming_files_offsets_and_detex() {
        body! {
            let txt = "\\newtheorem{thm}{Theorem}\n\\section{I}\\label{s}\n\\begin{thm}\\label{t}\nX\n\\end{thm}\n\\begin{equation}\\label{e}a\\end{equation}\n\\begin{figure}\\label{f}\\end{figure}\n";
            let ix = proj(&[("/p/m.tex", txt)], &[], "\\newlabel{t}{{1.1}{1}}\n\\newlabel{e}{{1}{2}}\n\\newlabel{s}{{2}{1}}\n");
            let f = ix.files.values().next().unwrap().clone();
            let lb = |n| f.labels.iter().find(|l| l.name == n).unwrap();
            let inf = |n| label_info(&ix, &f, lb(n));
            assert_eq!((inf("t").title().as_str(), inf("f").kind.as_str()), ("Theorem 1.1", "Figure"));
            assert_eq!((inf("e").annotation().as_deref(), inf("s").annotation().as_deref()), (Some("(1)"), Some("§2")));
            assert_eq!((label_lines(&f, lb("t"), 3), typeset_lines(&f, lb("e"), true, 12)), (2..5, 5..6));
            let d = index_file("\\begin{align}\\label{a}\nx\\\\\ny\n\\end{align}\n");
            assert_eq!(typeset_lines(&d, &d.labels[0], true, 12), 1..3);
            assert_eq!((file_kind("input"), file_names(FileKind::BibResource, "r")), (Some(FileKind::Tex), vec!["r".into(), "r.bib".into()]));
            assert_eq!(graphics_paths("x\\graphicspath{{figs/}{../img/}}"), ["figs/", "../img/"]);
            assert!(cites_everything("\\nocite { * }") && !cites_everything("\\nocite{a}"));
            let bf = index_file("\\bibliography{r,m.BIB}\\addbibresource{lit}");
            assert_eq!(bibliographies(Path::new("/p/m.tex"), &bf).len(), 3);
            assert!(is_bibtex_file(Path::new("lit")) && !is_bibtex_file(Path::new("a.xml")));
            let bib = "@book{S1x,}\n@Book { S1 , t={T}}";
            let at = bib_entry_offset(bib, "S1").unwrap();
            assert_eq!((&bib[at..at + 2], bib_entry_offset(bib, "S")), ("S1", None));
            let tex = "\\cF\n\\newcommand{\\cF}{x}\n\\default\\cF\n";
            assert_eq!(definition_offset(tex, "cF", 1).map(|i| tex[..i].matches('\n').count()), Some(1));
            assert_eq!(detex("Rev{\\^e}tements {\\'e}tales"), "Reve\u{302}tements e\u{301}tales");
            assert_eq!(detex("G{\\\"o}del \\c{C} \\v s ~--\\&--- {\\'\\i} \\ss{}e"), "Go\u{308}del C\u{327} s\u{30c} \u{a0}–&— ı\u{301} ße");
            assert_eq!((authors("A and B and others").as_str(), authors("{A and B} AND C, D\n And\tE").as_str()), ("A; B et al.", "A and B; C, D; E"));
            assert_eq!((authors("A and B and C and D and E").as_str(), edit_distance("sec:itnro", "sec:intro")), ("A; B; C et al.", 1));
        }
    }
}
